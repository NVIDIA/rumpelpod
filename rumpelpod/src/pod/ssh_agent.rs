// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::server::{GatewayRoute, SSH_AGENT_SOCK_PATH};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_AGENT_MESSAGE: usize = 256 * 1024;
type AgentSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) async fn run_listener(primary: Arc<Mutex<Option<GatewayRoute>>>) -> Result<()> {
    let listener = UnixListener::bind(SSH_AGENT_SOCK_PATH).context("binding SSH agent socket")?;
    fs::set_permissions(SSH_AGENT_SOCK_PATH, fs::Permissions::from_mode(0o666))?;
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .context("accepting SSH agent connection")?;
        let primary = primary.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_connection(stream, primary).await {
                eprintln!("SSH agent connection failed: {error:#}");
            }
        });
    }
}

async fn select_agent(primary: Arc<Mutex<Option<GatewayRoute>>>) -> Result<AgentSocket> {
    let routes = tokio::task::spawn_blocking(|| -> Result<_> {
        let mut routes = crate::pod_clients::registrations()?
            .into_iter()
            .map(|request| {
                let primary = crate::pod_clients::is_primary(&request.client)?;
                Ok((
                    !primary,
                    request.client.id,
                    GatewayRoute {
                        url: request.base_url,
                        token: request.client.token,
                    },
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        routes.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        Ok(routes
            .into_iter()
            .map(|(_, _, route)| route)
            .collect::<Vec<_>>())
    })
    .await
    .context("reading SSH agent routes")??;
    let routes = if routes.is_empty() {
        vec![primary
            .lock()
            .await
            .clone()
            .context("SSH agent is not configured")?]
    } else {
        routes
    };
    let mut empty: Option<AgentSocket> = None;
    for route in routes {
        match tokio::time::timeout(PROBE_TIMEOUT, probe(&route)).await {
            Ok(Ok((socket, count))) if count > 0 => {
                if let Some(mut previous) = empty {
                    if let Err(error) = AgentSocket::close(&mut previous, None).await {
                        log::debug!("Closing unused SSH agent: {error}");
                    }
                }
                return Ok(socket);
            }
            Ok(Ok((socket, _))) => {
                if empty.is_none() {
                    empty = Some(socket);
                }
            }
            Ok(Err(error)) => log::debug!("SSH agent unavailable: {error:#}"),
            Err(_) => log::debug!("SSH agent probe timed out"),
        }
    }
    // Keeping an empty agent usable preserves ssh-add, including adding keys
    // through the pod socket. It must not hide another client's usable keys.
    empty.context("No forwarded SSH agent is available.")
}

async fn probe(config: &GatewayRoute) -> Result<(AgentSocket, u32)> {
    let url = format!(
        "{}/ssh-agent",
        config
            .url
            .replace("http://", "ws://")
            .replace("https://", "wss://")
    );
    let request = tungstenite::http::Request::builder()
        .uri(url)
        .header("Authorization", format!("Bearer {}", config.token))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .header("Host", "localhost")
        .body(())?;
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
    socket
        .send(Message::Binary(vec![0, 0, 0, 1, 11].into()))
        .await?;
    let mut packet = Vec::new();
    loop {
        match socket
            .next()
            .await
            .context("SSH agent closed during probe")??
        {
            Message::Binary(bytes) => packet.extend_from_slice(&bytes),
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => return Err(anyhow::anyhow!("SSH agent closed during probe")),
            Message::Text(_) | Message::Frame(_) => {
                return Err(anyhow::anyhow!("Invalid SSH agent response"))
            }
        }
        if packet.len() < 4 {
            continue;
        }
        let length = u32::from_be_bytes(packet[..4].try_into()?) as usize;
        if length == 0 || length > MAX_AGENT_MESSAGE || packet.len() > length + 4 {
            return Err(anyhow::anyhow!("Invalid SSH agent message length"));
        }
        if packet.len() == length + 4 {
            break;
        }
    }
    if packet.len() < 9 || packet[4] != 12 {
        return Err(anyhow::anyhow!("SSH agent did not return identities"));
    }
    let count = u32::from_be_bytes(packet[5..9].try_into()?);
    let mut remaining = &packet[9..];
    for _ in 0..count {
        for _ in 0..2 {
            let size = remaining.get(..4).context("Invalid SSH identity length")?;
            let size = u32::from_be_bytes(size.try_into()?) as usize;
            remaining = remaining
                .get(4..)
                .and_then(|bytes| bytes.get(size..))
                .context("Truncated SSH identity")?;
        }
    }
    if !remaining.is_empty() {
        return Err(anyhow::anyhow!("Unexpected data after SSH identities"));
    }
    Ok((socket, count))
}

async fn handle_connection(
    stream: UnixStream,
    primary: Arc<Mutex<Option<GatewayRoute>>>,
) -> Result<()> {
    // Selection happens before forwarding any client bytes. A signing request
    // must stay with the agent that advertised its keys, even after reconnect.
    let socket = select_agent(primary).await?;
    let (mut ws_write, mut ws_read) = socket.split();
    let (mut unix_read, mut unix_write) = tokio::io::split(stream);
    let to_agent = async {
        let mut buffer = vec![0u8; 16384];
        loop {
            let count = unix_read.read(&mut buffer).await?;
            if count == 0 {
                return Ok::<(), anyhow::Error>(());
            }
            ws_write
                .send(Message::Binary(buffer[..count].to_vec().into()))
                .await?;
        }
    };
    let from_agent = async {
        while let Some(message) = ws_read.next().await {
            match message? {
                Message::Binary(bytes) => unix_write.write_all(&bytes).await?,
                Message::Close(_) => return Ok::<(), anyhow::Error>(()),
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Text(_) | Message::Frame(_) => {
                    return Err(anyhow::anyhow!("Invalid SSH agent response"))
                }
            }
        }
        Ok(())
    };
    tokio::select! {
        result = to_agent => result,
        result = from_agent => result,
    }
}
