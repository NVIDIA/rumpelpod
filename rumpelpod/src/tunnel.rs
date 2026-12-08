// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

/// Multiplexed TCP tunnel over exec stdin/stdout.
///
/// Containers (both K8s and Docker) cannot always reach the host's git
/// HTTP server directly.  This module implements a framing protocol that
/// carries multiple TCP streams over a single stdin/stdout pipe
/// established by exec-ing into the container.
///
/// Framing:
///   [stream_id: u32 LE] [frame_type: u8] [payload_len: u32 LE] [payload]
///
/// Frame types:
///   OPEN  (0x01) -- pod -> host, empty payload.  Host opens TCP to target.
///   DATA  (0x02) -- bidirectional.  Max payload 64 KiB.
///   CLOSE (0x03) -- bidirectional, empty payload.  Graceful stream close.
///
/// Pod side (`run_tunnel_server`): binds a loopback TCP listener, assigns
/// stream IDs, and multiplexes accepted connections over stdout.
///
/// Host side (`start_tunnel`): runs `rumpel tunnel-server` inside the
/// container via `Executor::exec_streaming`, demultiplexes frames
/// from stdout, and opens local TCP connections to the target
/// address for each stream.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};

use crate::daemon::db::PodProtocol;
use crate::executor::{ExecStreams, Executor};
use crate::jitter;
use crate::pod::compatibility::{negotiated_url, Discovery};
use crate::pod::types::{RefreshGatewayRequest, RegisterClientRequest};

pub(crate) enum TunnelConfiguration {
    Legacy,
    MultiClient(crate::pod_metadata::ClientRoute),
}

const FRAME_OPEN: u8 = 0x01;
const FRAME_DATA: u8 = 0x02;
const FRAME_CLOSE: u8 = 0x03;

/// Hard cap on a single DATA payload.
const MAX_PAYLOAD: usize = 64 * 1024;

/// Header is stream_id(4) + frame_type(1) + payload_len(4) = 9 bytes.
const HEADER_LEN: usize = 9;

// ── Framing helpers ────────────────────────────────────────────────────

struct Frame {
    stream_id: u32,
    frame_type: u8,
    payload: Vec<u8>,
}

async fn read_frame<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<Frame> {
    let mut hdr = [0u8; HEADER_LEN];
    reader
        .read_exact(&mut hdr)
        .await
        .context("reading frame header")?;
    let stream_id = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let frame_type = hdr[4];
    let payload_len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    if payload_len > MAX_PAYLOAD {
        return Err(anyhow::anyhow!(
            "frame payload too large: {payload_len} > {MAX_PAYLOAD} (stream {stream_id})"
        ));
    }
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .context("reading frame payload")?;
    }
    Ok(Frame {
        stream_id,
        frame_type,
        payload,
    })
}

async fn write_frame<W: AsyncWriteExt + Unpin>(writer: &mut W, frame: &Frame) -> Result<()> {
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0..4].copy_from_slice(&frame.stream_id.to_le_bytes());
    hdr[4] = frame.frame_type;
    hdr[5..9].copy_from_slice(&(frame.payload.len() as u32).to_le_bytes());
    writer
        .write_all(&hdr)
        .await
        .context("writing frame header")?;
    if !frame.payload.is_empty() {
        writer
            .write_all(&frame.payload)
            .await
            .context("writing frame payload")?;
    }
    writer.flush().await.context("flushing frame")?;
    Ok(())
}

// ── Pod side ───────────────────────────────────────────────────────────

const MULTI_CLIENT_PROTOCOL: &str = "multi-client-v1";

const SETUP_REJECTED: &str = "tunnel setup rejected: ";

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct SetupRejected(String);

fn reject_setup(error: anyhow::Error) -> ! {
    eprintln!("{SETUP_REJECTED}{error:#}");
    std::process::exit(1);
}

/// Run the in-pod tunnel server.  Binds a TCP listener on loopback,
/// multiplexes accepted connections over stdout, and demultiplexes
/// host replies from stdin.  Never returns under normal operation.
pub fn run_tunnel_server(client: Option<crate::pod_metadata::ClientRoute>) -> ! {
    if let Err(error) = crate::switch_user::switch_user() {
        reject_setup(error);
    }
    let rt = tokio::runtime::Runtime::new().expect("creating tokio runtime");
    rt.block_on(async { run_tunnel_server_async(client).await });
    std::process::exit(0);
}

async fn run_tunnel_server_async(client: Option<crate::pod_metadata::ClientRoute>) {
    let (progress, progress_rx) = tokio::sync::watch::channel(());
    tokio::spawn(async move {
        wait_for_stalled_host(progress_rx, std::time::Duration::from_secs(60)).await;
        eprintln!("tunnel-server: no host input progress; releasing tunnel port");
        std::process::exit(0);
    });
    let (protocol, client_path) = match &client {
        Some(client) => (
            PodProtocol::MultiClient,
            format!("/opt/rumpelpod/tunnel-{}", client.id),
        ),
        None => (
            PodProtocol::Legacy,
            crate::port_file::TUNNEL_PORT_FILE.to_owned(),
        ),
    };
    crate::pod_clients::bind_tunnel_protocol(protocol).unwrap_or_else(|error| reject_setup(error));
    let path = std::path::Path::new(&client_path);

    // Reuse the recorded port so existing gateway URLs survive recovery.
    // An older transport can still own it until its progress lease expires;
    // binding must fail until that owner has actually exited.
    let preferred = match crate::port_file::read_preferred(path) {
        Ok(p) => p,
        Err(e) => panic!("reading tunnel port file: {e:#}"),
    };

    // A previous transport may still own this port. Leave its discovery
    // file intact until its lease expires and we successfully bind.
    let addr = match preferred {
        Some(p) => format!("127.0.0.1:{p}"),
        None => "127.0.0.1:0".to_string(),
    };
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => panic!("binding tunnel listener on {addr}: {e}"),
    };

    let actual_port = listener
        .local_addr()
        .expect("getting listener address")
        .port();
    if let Err(e) = crate::port_file::write_atomic(path, actual_port) {
        panic!("writing tunnel port file: {e:#}");
    }
    let base_url = format!("http://127.0.0.1:{actual_port}");
    if let Some(client) = client {
        let registration = RegisterClientRequest { client, base_url };
        let server_available = notify_container_server(protocol, "/clients", &registration)
            .await
            .unwrap_or_else(|error| reject_setup(error.context("registering pod client")));
        if !server_available {
            crate::pod_clients::store_bootstrap_route(&registration)
                .unwrap_or_else(|error| reject_setup(error));
        }
        eprintln!("tunnel listening on port {actual_port} server_available={server_available} protocol={MULTI_CLIENT_PROTOCOL}");
    } else {
        notify_container_server(
            protocol,
            "/gateway/refresh",
            &RefreshGatewayRequest { base_url },
        )
        .await
        .unwrap_or_else(|error| reject_setup(error.context("refreshing pod gateway")));
        eprintln!("tunnel listening on port {actual_port}");
    }

    let stdout = Arc::new(Mutex::new(tokio::io::stdout()));

    // Map of stream_id -> sender that feeds data to the TCP write task.
    let streams: Arc<Mutex<HashMap<u32, mpsc::Sender<Vec<u8>>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let next_id = Arc::new(AtomicU32::new(1));

    // Stdin reader task: dispatch incoming frames to the right stream.
    // When stdin closes the exec session is gone, so exit immediately
    // to free the TCP listener port.
    let streams_for_stdin = streams.clone();
    tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        loop {
            let frame = match read_frame(&mut stdin).await {
                Ok(frame) => frame,
                Err(error) => {
                    eprintln!("tunnel-server: exec session closed: {error:#}");
                    std::process::exit(0);
                }
            };
            progress.send_replace(());
            match frame.frame_type {
                FRAME_DATA => {
                    let map = streams_for_stdin.lock().await;
                    if let Some(tx) = map.get(&frame.stream_id) {
                        // If the receiver is gone the stream was already torn down.
                        let _ = tx.send(frame.payload).await;
                    }
                }
                FRAME_CLOSE => {
                    // Drop the sender so the TCP write task sees channel close.
                    streams_for_stdin.lock().await.remove(&frame.stream_id);
                }
                _ => {}
            }
        }
    });

    // Accept loop
    loop {
        let (tcp_stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => continue,
        };

        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let (data_tx, data_rx) = mpsc::channel::<Vec<u8>>(64);
        streams.lock().await.insert(id, data_tx);

        let stdout_clone = stdout.clone();
        let streams_clone = streams.clone();

        // Send OPEN
        {
            let mut out = stdout_clone.lock().await;
            if write_frame(
                &mut *out,
                &Frame {
                    stream_id: id,
                    frame_type: FRAME_OPEN,
                    payload: Vec::new(),
                },
            )
            .await
            .is_err()
            {
                break;
            }
        }

        let (read_half, write_half) = tokio::io::split(tcp_stream);

        // TCP read -> DATA frames to stdout; CLOSE on EOF
        let stdout_for_read = stdout_clone.clone();
        let streams_for_read = streams_clone.clone();
        tokio::spawn(async move {
            let mut reader = read_half;
            let mut buf = vec![0u8; MAX_PAYLOAD];
            loop {
                let n = match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let mut out = stdout_for_read.lock().await;
                if write_frame(
                    &mut *out,
                    &Frame {
                        stream_id: id,
                        frame_type: FRAME_DATA,
                        payload: buf[..n].to_vec(),
                    },
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            // Send CLOSE
            let mut out = stdout_for_read.lock().await;
            let _ = write_frame(
                &mut *out,
                &Frame {
                    stream_id: id,
                    frame_type: FRAME_CLOSE,
                    payload: Vec::new(),
                },
            )
            .await;
            streams_for_read.lock().await.remove(&id);
        });

        // mpsc receiver -> TCP write; shutdown on channel close
        tokio::spawn(async move {
            let mut writer = write_half;
            let mut rx = data_rx;
            while let Some(data) = rx.recv().await {
                if writer.write_all(&data).await.is_err() {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });
    }
}

// The watchdog is independent of startup and frame dispatch. A dead SSH
// transport or a wedged stream consumer must not retain the listener forever.
// Host heartbeats renew the lease even when a healthy tunnel carries no data.
async fn wait_for_stalled_host(
    mut progress: tokio::sync::watch::Receiver<()>,
    idle_timeout: std::time::Duration,
) {
    while let Ok(Ok(())) = tokio::time::timeout(idle_timeout, progress.changed()).await {}
}

async fn notify_container_server(
    protocol: PodProtocol,
    route: &str,
    request: &impl serde::Serialize,
) -> Result<bool> {
    let server_port_path = std::path::Path::new(crate::port_file::SERVER_PORT_FILE);
    let Some(server_port) = crate::port_file::read_preferred(server_port_path)? else {
        return Ok(false);
    };
    let token_path = std::path::Path::new(crate::pod::server::TOKEN_FILE);
    let token = match std::fs::read_to_string(token_path) {
        Ok(token) => token,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            let path = token_path.display();
            return Err(anyhow::Error::new(e).context(format!("reading token file {path}")));
        }
    };
    let token = token.trim();
    if token.is_empty() {
        let path = token_path.display();
        return Err(anyhow::anyhow!("token file {path} is empty"));
    }

    let origin = format!("http://127.0.0.1:{server_port}");
    let base = match negotiated_url(&origin, token, Discovery::ProbeOnce, protocol).await {
        Ok(base) => base,
        Err(error)
            if error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_connect) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error),
    };
    let server_url = format!("{base}{route}");
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_millis(500))
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .context("building gateway refresh client")?;
    let response = match client
        .post(&server_url)
        .bearer_auth(token)
        .json(request)
        .send()
        .await
    {
        Ok(response) => response,
        Err(e) if e.is_connect() => return Ok(false),
        Err(e) => {
            return Err(anyhow::anyhow!(
                "notifying container server at {server_url}: {e}"
            ));
        }
    };

    if response.status().is_success() {
        return Ok(true);
    }

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    Err(anyhow::anyhow!(
        "container server gateway refresh returned {status}: {body}"
    ))
}

// ── Host side ──────────────────────────────────────────────────────────

/// Handle for an active tunnel.  Dropping this cancels the tunnel.
pub struct TunnelHandle {
    alive: Arc<AtomicBool>,
    target_container: String,
    server_available: bool,
    _cancel_tx: tokio::sync::watch::Sender<bool>,
}

impl TunnelHandle {
    pub fn server_was_available(&self) -> bool {
        self.server_available
    }

    /// Whether the mux task is still running.  Returns false once the
    /// WebSocket/pipe to the pod breaks or the task is cancelled.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn target_container(&self) -> &str {
        &self.target_container
    }
}

/// Shared mux loop for the host side of the tunnel.  Reads frames from
/// the container's stdout, dispatches them to local TCP connections to
/// `target_addr`, and writes response frames back via the container's
/// stdin.
///
/// `_keepalive` is held for the lifetime of the task (e.g. to prevent
/// the kube `AttachedProcess` from being dropped, which would close the
/// WebSocket).
fn spawn_host_mux(
    mut pod_stdout: impl AsyncRead + Unpin + Send + 'static,
    pod_stdin: impl AsyncWriteExt + Unpin + Send + 'static,
    target_addr: String,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    alive: Arc<AtomicBool>,
    _keepalive: impl Send + 'static,
) {
    let pod_stdin_mu = Arc::new(Mutex::new(pod_stdin));

    type WriteMap = Arc<Mutex<HashMap<u32, tokio::io::WriteHalf<TcpStream>>>>;
    let writes: WriteMap = Arc::new(Mutex::new(HashMap::new()));

    let stdin_mu = pod_stdin_mu.clone();
    let writes_clone = writes.clone();

    tokio::spawn(async move {
        let _keepalive = _keepalive;

        // Periodic keepalive prevents exec session idle timeouts
        // (k3s/k3d tear down inactive SPDY streams after ~5-10s).
        let mut keepalive_interval = tokio::time::interval(tokio::time::Duration::from_secs(5));
        keepalive_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut readers = tokio::task::JoinSet::new();
        let mux = async {
            let mut frame_read = Box::pin(read_frame(&mut pod_stdout));
            loop {
                tokio::select! {
                    Some(result) = readers.join_next() => {
                        if let Err(error) = result { log::error!("tunnel reader task failed: {error}"); }
                    }
                    frame_res = &mut frame_read => {
                        // Keep partial frames across timer and reader completions.
                        drop(frame_read);
                        frame_read = Box::pin(read_frame(&mut pod_stdout));
                        let frame = match frame_res {
                            Ok(f) => f,
                            Err(e) => {
                                log::debug!("tunnel mux: read error: {e}");
                                break;
                            }
                        };
                        match frame.frame_type {
                            FRAME_OPEN => {
                                let sid = frame.stream_id;
                                // Connect synchronously so the write half is in the
                                // map before we read the next frame (which is likely
                                // a DATA for this same stream).
                                let tcp = match TcpStream::connect(&target_addr).await {
                                    Ok(s) => s,
                                    Err(e) => {
                                        log::debug!(
                                            "tunnel: failed to connect to {target_addr}: {e}"
                                        );
                                        let mut w = stdin_mu.lock().await;
                                        let _ = write_frame(
                                            &mut *w,
                                            &Frame {
                                                stream_id: sid,
                                                frame_type: FRAME_CLOSE,
                                                payload: Vec::new(),
                                            },
                                        )
                                        .await;
                                        continue;
                                    }
                                };
                                let (read_half, write_half) = tokio::io::split(tcp);
                                writes_clone.lock().await.insert(sid, write_half);

                                // Spawn reader: local TCP read -> DATA frames back
                                // to pod, CLOSE on EOF.
                                let stdin_for_reader = stdin_mu.clone();
                                let writes_for_reader = writes_clone.clone();
                                readers.spawn(async move {
                                    let mut reader = read_half;
                                    let mut buf = vec![0u8; MAX_PAYLOAD];
                                    loop {
                                        let n = match reader.read(&mut buf).await {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => n,
                                        };
                                        let mut w = stdin_for_reader.lock().await;
                                        if write_frame(
                                            &mut *w,
                                            &Frame {
                                                stream_id: sid,
                                                frame_type: FRAME_DATA,
                                                payload: buf[..n].to_vec(),
                                            },
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    let mut w = stdin_for_reader.lock().await;
                                    let _ = write_frame(
                                        &mut *w,
                                        &Frame {
                                            stream_id: sid,
                                            frame_type: FRAME_CLOSE,
                                            payload: Vec::new(),
                                        },
                                    )
                                    .await;
                                    writes_for_reader.lock().await.remove(&sid);
                                });
                            }
                            FRAME_DATA => {
                                let mut map = writes_clone.lock().await;
                                if let Some(writer) = map.get_mut(&frame.stream_id) {
                                    if writer.write_all(&frame.payload).await.is_err() {
                                        map.remove(&frame.stream_id);
                                    }
                                }
                            }
                            FRAME_CLOSE => {
                                // Dropping the WriteHalf from tokio::io::split
                                // does not close the TcpStream -- both halves
                                // share a BiLock and the ReadHalf is still
                                // pinned in the reader task below.  Shutdown
                                // sends FIN so the server observes EOF and
                                // closes, which lets the reader task exit
                                // and release the fd.
                                let sid = frame.stream_id;
                                let writer = writes_clone.lock().await.remove(&sid);
                                if let Some(mut writer) = writer {
                                    if let Err(e) = writer.shutdown().await {
                                        log::error!(
                                            "tunnel mux: shutdown on stream {sid} failed: {e}"
                                        );
                                    }
                                }
                            }
                            _ => {
                                let frame_type = frame.frame_type;
                                log::debug!(
                                    "tunnel mux: unknown frame type {frame_type}"
                                );
                            }
                        }
                    }

                }
            }
        };
        // Heartbeats and cancellation must run even while one forwarded
        // stream is waiting on a slow local service.
        let heartbeat = async {
            loop {
                keepalive_interval.tick().await;
                let mut writer = pod_stdin_mu.lock().await;
                if let Err(error) = write_frame(
                    &mut *writer,
                    &Frame {
                        stream_id: 0,
                        frame_type: FRAME_DATA,
                        payload: Vec::new(),
                    },
                )
                .await
                {
                    break error;
                }
            }
        };
        tokio::select! {
            () = mux => {}
            error = heartbeat => log::debug!("tunnel heartbeat failed: {error:#}"),
            _ = cancel_rx.changed() => {}
        }
        alive.store(false, Ordering::Relaxed);
    });
}

/// Start a tunnel into a pod on either backend.
///
/// Runs `rumpel tunnel-server` inside the pod via `Executor::exec_streaming`,
/// waits for the readiness line on stderr, and spawns a mux task that
/// bridges frames to local TCP connections to `target_addr`.
///
/// Retries transient failures within the control deadline. The returned
/// tunnel has no overall lifetime limit.
pub(crate) async fn start_tunnel(
    executor: &Executor,
    container: &str,
    target_addr: &str,
    client: &TunnelConfiguration,
) -> Result<TunnelHandle> {
    let mut last_error = None;
    let result = crate::control::bounded("git tunnel setup", async {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match start_tunnel_inner(executor, container, target_addr, client).await {
            Ok(handle) => return Ok(handle),
            Err(e) if e.downcast_ref::<SetupRejected>().is_some() => return Err(e),
            Err(e) => {
                last_error = Some(format!("{e:#}"));
                log::warn!(
                    "tunnel to container '{container}' failed (attempt {attempt}): {e:#}. Retrying..."
                );
                tokio::time::sleep(jitter(std::time::Duration::from_secs(1))).await;
            }
        }
    }
    }).await;
    result.map_err(|error| match last_error {
        Some(last) => error.context(format!("last tunnel startup error: {last}")),
        None => error,
    })
}

/// Attempt to start a tunnel once.
///
/// Background repair uses a single attempt so an unavailable or removed
/// pod cannot pin a worker forever.  The supervisor owns retry timing.
pub(crate) async fn try_start_tunnel(
    executor: &Executor,
    container: &str,
    target_addr: &str,
    client: &TunnelConfiguration,
) -> Result<TunnelHandle> {
    crate::control::bounded(
        "git tunnel setup",
        start_tunnel_inner(executor, container, target_addr, client),
    )
    .await
}

async fn start_tunnel_inner(
    executor: &Executor,
    container: &str,
    target_addr: &str,
    client: &TunnelConfiguration,
) -> Result<TunnelHandle> {
    let mut command = vec![
        "/opt/rumpelpod/bin/rumpel".to_string(),
        "tunnel-server".to_string(),
    ];
    match client {
        TunnelConfiguration::Legacy => {}
        TunnelConfiguration::MultiClient(registration) => {
            command.push("--client".to_string());
            command.push(serde_json::to_string(registration)?);
        }
    }
    let ExecStreams {
        stdin,
        stdout,
        mut stderr,
        keepalive,
    } = executor
        .exec_streaming(container, command)
        .await
        .context("exec-streaming tunnel-server in pod")?;

    // Wait for the "tunnel listening on port N" readiness line on stderr.
    let mut stderr_buf = Vec::new();
    let mut server_available = None;
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::anyhow!(
                "timeout waiting for tunnel-server readiness"
            ));
        }
        let mut tmp = [0u8; 256];
        let n = tokio::time::timeout(remaining, stderr.read(&mut tmp))
            .await
            .context("timeout reading tunnel stderr")?
            .context("reading tunnel stderr")?;
        if n == 0 {
            return Err(anyhow::anyhow!(
                "tunnel-server exited before readiness: {}",
                String::from_utf8_lossy(&stderr_buf).trim()
            ));
        }
        stderr_buf.extend_from_slice(&tmp[..n]);
        if let Ok(s) = std::str::from_utf8(&stderr_buf) {
            // Only consider newline-terminated lines so we don't parse
            // a partial chunk that happens to start with the prefix.
            for line in s.split_inclusive('\n').filter(|line| line.ends_with('\n')) {
                if let Some(message) = line.strip_prefix(SETUP_REJECTED) {
                    return Err(SetupRejected(message.trim().to_string()).into());
                }
                if line.starts_with("tunnel listening on port ") {
                    server_available = Some(match client {
                        TunnelConfiguration::Legacy => {
                            let port = line
                                .trim_end()
                                .strip_prefix("tunnel listening on port ")
                                .context("invalid tunnel greeting")?;
                            port.parse::<u16>().map_err(|_| {
                                SetupRejected(
                                    "The pod runtime does not match its recorded tunnel protocol."
                                        .into(),
                                )
                            })?;
                            // Legacy runtimes do not report server liveness. The
                            // existing stopped-pod and route-repair paths handle it.
                            true
                        }
                        TunnelConfiguration::MultiClient(_) => {
                            let (greeting, protocol) =
                                line.trim_end().rsplit_once(" protocol=").ok_or_else(|| {
                                    SetupRejected(
                                        "This pod runs an unsupported preview version.".into(),
                                    )
                                })?;
                            if protocol != MULTI_CLIENT_PROTOCOL {
                                return Err(SetupRejected(format!(
                                    "Unsupported pod tunnel protocol '{protocol}'."
                                ))
                                .into());
                            }
                            let (_, available) = greeting.rsplit_once(" server_available=")
                                .ok_or_else(|| SetupRejected("The pod runtime does not support the current tunnel protocol.".into()))?;
                            match available {
                                "true" => true,
                                "false" => false,
                                _ => {
                                    return Err(anyhow::anyhow!(
                                        "invalid pod server status in tunnel readiness"
                                    ))
                                }
                            }
                        }
                    });
                    break;
                }
            }
            if server_available.is_some() {
                break;
            }
        }
    }

    // Drain remaining stderr to debug log in the background.
    let stderr_task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(s) = std::str::from_utf8(&buf[..n]) {
                        for line in s.lines() {
                            log::debug!("tunnel-server stderr: {line}");
                        }
                    }
                }
            }
        }
    }));

    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let alive = Arc::new(AtomicBool::new(true));

    spawn_host_mux(
        stdout,
        stdin,
        target_addr.to_string(),
        cancel_rx,
        alive.clone(),
        (keepalive, stderr_task),
    );

    Ok(TunnelHandle {
        alive,
        target_container: container.to_string(),
        server_available: server_available.context("tunnel did not report pod server status")?,
        _cancel_tx: cancel_tx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn tunnel_lease_expires_even_when_dispatch_is_blocked() {
        let (progress, progress_rx) = tokio::sync::watch::channel(());
        let (sender, _blocked_consumer) = mpsc::channel(1);
        sender.send(vec![0]).await.unwrap();
        let dispatch = tokio::spawn(async move {
            progress.send_replace(());
            // Simulate a full per-stream queue. Its blocked send must not
            // prevent the independent watchdog from expiring the listener.
            sender.send(vec![1]).await.unwrap();
            drop(progress);
        });
        tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_stalled_host(progress_rx, Duration::from_millis(100)),
        )
        .await
        .expect("blocked dispatch suppressed the tunnel lease");
        assert!(!dispatch.is_finished());
        dispatch.abort();
        assert!(dispatch.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn tunnel_lease_is_renewed_by_ongoing_progress() {
        let (progress, progress_rx) = tokio::sync::watch::channel(());
        let watchdog = tokio::spawn(wait_for_stalled_host(
            progress_rx,
            Duration::from_millis(500),
        ));
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            progress.send_replace(());
            assert!(!watchdog.is_finished(), "healthy tunnel lease expired");
        }
        // Keep the sender open: absence of progress, not EOF, must expire it.
        tokio::time::timeout(Duration::from_secs(2), watchdog)
            .await
            .unwrap()
            .unwrap();
        drop(progress);
    }

    /// FRAME_CLOSE from the pod must half-close the host's outbound TCP
    /// so the server observes EOF and releases the fd.  Without
    /// shutdown() the WriteHalf from tokio::io::split keeps the socket
    /// open; the symptom was 360+ leaked loopback pairs on port 39631
    /// pinned in the daemon process.
    #[tokio::test]
    async fn frame_close_shuts_down_target_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = listener.local_addr().unwrap().to_string();

        // One duplex pair per direction.  host_mux reads `from_pod`
        // (pod's simulated stdout) and writes to `to_pod` (pod's
        // simulated stdin).  We hold the opposite ends.
        let (from_pod_host, mut from_pod_test) = tokio::io::duplex(8192);
        let (to_pod_host, _to_pod_test) = tokio::io::duplex(8192);

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let alive = Arc::new(AtomicBool::new(true));
        spawn_host_mux(
            from_pod_host,
            to_pod_host,
            target_addr,
            cancel_rx,
            alive,
            (),
        );

        write_frame(
            &mut from_pod_test,
            &Frame {
                stream_id: 1,
                frame_type: FRAME_OPEN,
                payload: Vec::new(),
            },
        )
        .await
        .unwrap();

        let (mut accepted, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("target server did not receive a connection")
            .unwrap();

        write_frame(
            &mut from_pod_test,
            &Frame {
                stream_id: 1,
                frame_type: FRAME_CLOSE,
                payload: Vec::new(),
            },
        )
        .await
        .unwrap();

        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(2), accepted.read(&mut buf))
            .await
            .expect("read on target socket hung: FRAME_CLOSE did not half-close")
            .expect("read failed");
        assert_eq!(n, 0, "expected EOF after FRAME_CLOSE");

        drop(cancel_tx);
    }

    #[tokio::test]
    async fn tunnel_partial_frame_survives_keepalive_tick() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap().to_string();
        let (from_pod_host, mut from_pod_test) = tokio::io::duplex(8192);
        let (to_pod_host, mut to_pod_test) = tokio::io::duplex(8192);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        spawn_host_mux(
            from_pod_host,
            to_pod_host,
            target,
            cancel_rx,
            Arc::new(AtomicBool::new(true)),
            (),
        );
        write_frame(
            &mut from_pod_test,
            &Frame {
                stream_id: 1,
                frame_type: FRAME_OPEN,
                payload: Vec::new(),
            },
        )
        .await
        .unwrap();
        let (mut target, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        // Consume the immediate tick before deliberately splitting a frame
        // across the following tick. Its bytes must stay in the same reader.
        read_frame(&mut to_pod_test).await.unwrap();
        from_pod_test
            .write_all(&[1, 0, 0, 0, FRAME_DATA, 3, 0, 0, 0, b'a'])
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(6), read_frame(&mut to_pod_test))
            .await
            .unwrap()
            .unwrap();
        from_pod_test.write_all(b"bc").await.unwrap();
        let mut received = [0; 3];
        tokio::time::timeout(Duration::from_secs(2), target.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received, b"abc");
        drop(cancel_tx);
    }
}
