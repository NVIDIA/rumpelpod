// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::task::AbortOnDropHandle;

use super::{connect_pod_codex, proxy_connection};

#[tokio::test]
async fn codex_proxy_stalled_handshake_closes_with_recovery_hint() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Accept TCP but never answer the HTTP upgrade, just like an exec
    // transport that is still alive locally but no longer carries traffic.
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        socket.read_to_end(&mut request).await.unwrap();
        assert!(request.starts_with(b"GET /codex?bypass=false HTTP/1.1"));
    });
    let (client, proxy) = UnixStream::pair().unwrap();
    let started = Instant::now();
    let task =
        tokio::spawn(async move { proxy_connection(proxy, &url, "test-token", false).await });
    let (mut client, _) = tokio_tungstenite::client_async("ws://localhost/", client)
        .await
        .unwrap();
    client
        .send(Message::Text(r#"{"id":1,"method":"initialize"}"#.into()))
        .await
        .unwrap();
    let message = tokio::time::timeout(Duration::from_secs(8), client.next())
        .await
        .expect("proxy must fail before the frontend's initialize timeout")
        .unwrap()
        .unwrap();
    let Message::Close(Some(frame)) = message else {
        panic!("expected a diagnostic close frame, got {message:?}");
    };
    assert_eq!(
        frame.code,
        tungstenite::protocol::frame::coding::CloseCode::Error
    );
    assert!(frame.reason.contains("pod's Codex endpoint"));
    assert!(frame.reason.contains("rumpel connect"));
    let error = task.await.unwrap().unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("within 5 seconds"), "{error}");
    assert!(error.contains("WebSocket handshake timed out"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(8));
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .expect("timed-out upstream must be closed")
        .unwrap();
}

#[tokio::test]
// Tungstenite's callback trait fixes the handshake response's error size.
#[allow(clippy::result_large_err)]
async fn codex_proxy_retries_failed_handshake_and_allows_slow_success() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (release, released) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut interrupted, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(interrupted.read_u8().await.unwrap());
        }
        assert!(request.starts_with(b"GET /codex?bypass=true HTTP/1.1"));
        drop(interrupted);

        let (socket, _) = listener.accept().await.unwrap();
        // Retrying must not repeatedly cancel a healthy, slower SSH exec.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let mut upstream =
            tokio_tungstenite::accept_hdr_async(socket, |request: &Request, response: Response| {
                assert_eq!(request.uri(), "/codex?bypass=true");
                assert_eq!(request.headers()["Authorization"], "Bearer test-token");
                Ok(response)
            })
            .await
            .unwrap();
        let initialize = upstream.next().await.unwrap().unwrap();
        assert_eq!(initialize, Message::Text("initialize once".into()));
        upstream
            .send(Message::Text("initialized".into()))
            .await
            .unwrap();
        let prompt = upstream.next().await.unwrap().unwrap();
        assert_eq!(prompt, Message::Text("prompt once".into()));
        upstream
            .send(Message::Text("completed".into()))
            .await
            .unwrap();
        released.await.unwrap();
    });
    let (client, proxy) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move { proxy_connection(proxy, &url, "test-token", true).await });
    let (mut client, _) = tokio_tungstenite::client_async("ws://localhost/", client)
        .await
        .unwrap();
    client
        .send(Message::Text("initialize once".into()))
        .await
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response, Message::Text("initialized".into()));
    client
        .send(Message::Text("prompt once".into()))
        .await
        .unwrap();
    assert_eq!(
        client.next().await.unwrap().unwrap(),
        Message::Text("completed".into())
    );
    // Closing-handshake forwarding is outside this regression. Keep the
    // upstream open until the proxy's owner cancels it after the exchange.
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn codex_proxy_preserves_upstream_handshake_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        }
    }));
    let error = tokio::time::timeout(
        Duration::from_secs(8),
        connect_pod_codex(&url, "test-token", false),
    )
    .await
    .unwrap()
    .unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("503 Service Unavailable"), "{error}");
    assert!(error.contains("pod /codex WebSocket handshake"), "{error}");
    drop(server);
}

#[tokio::test]
async fn codex_auth_bootstrap_protocol_diagnostics() {
    for (operation, message, authentication) in [
        ("account/read", "failed to load workspace requirements: cloud config: authentication failed (HTTP 401)", true),
        ("account/read", "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.", true),
        ("account/read", "refresh failed: token_revoked", true),
        ("account/read", "MCP service authentication failed (HTTP 401)", false),
        ("account/read", "cloud config: internal server error (HTTP 500)", false),
        ("initialize", "plugin service authentication failed (HTTP 401)", false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let request: serde_json::Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "initialize");
            if operation == "account/read" {
                ws.send(Message::Text(r#"{"id":1,"result":{}}"#.into())).await.unwrap();
                let initialized = ws.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(serde_json::from_str::<serde_json::Value>(&initialized).unwrap()["method"], "initialized");
                let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let request: serde_json::Value = serde_json::from_str(&request).unwrap();
                assert_eq!(request["method"], "account/read");
                assert_eq!(request["params"]["refreshToken"], false);
            }
            let id = if operation == "initialize" { 1 } else { 2 };
            ws.send(Message::Text(serde_json::json!({
                "id":id,"error":{"code":-32603,"message":message}
            }).to_string().into())).await.unwrap();
        });
        let error = super::probe_app_server(&url, "fixture-token", false).await.unwrap_err();
        let error = format!("{:#}", super::bootstrap_error("actual-pod", error));
        assert!(error.contains(message), "original detail lost: {error}");
        assert!(error.contains("-32603"));
        assert_eq!(error.contains("rumpel codex actual-pod reauth"), authentication, "{error}");
        assert_eq!(error.contains("codex login"), authentication, "{error}");
        server.await.unwrap();
    }
}

#[test]
fn codex_auth_credentials_are_validated_without_disclosing_secrets() {
    for credentials in [
        serde_json::json!({"auth_mode":"apikey", "OPENAI_API_KEY":"fixture-secret"}),
        serde_json::json!({"tokens":{"access_token":"fixture-access", "refresh_token":"fixture-refresh", "id_token":"fixture-id"}}),
    ] {
        super::validate_codex_credentials(&credentials).unwrap();
    }
    for credentials in [
        serde_json::json!({}),
        serde_json::json!({"auth_mode":"unknown", "OPENAI_API_KEY":"fixture-secret"}),
        serde_json::json!({"tokens":{"access_token":"fixture-secret"}}),
    ] {
        let error = super::validate_codex_credentials(&credentials)
            .unwrap_err()
            .to_string();
        assert!(error.contains("codex login"));
        assert!(!error.contains("fixture-secret"));
    }
}
