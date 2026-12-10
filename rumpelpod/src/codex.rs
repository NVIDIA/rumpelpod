// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `rumpel codex`: host-side CLI plus the daemon-side WebSocket
//! handler that owns the per-pod codex screen session.
//!
//! Flow:
//!   - Host runs `rumpel codex foo` and immediately opens one WebSocket
//!     against the daemon's `/pod/codex/foo` route via its Unix socket.
//!   - The daemon attaches to an existing frontend without consulting pod
//!     state. If no frontend exists, it builds the spawn parameters from its
//!     live cached pod connection and starts the frontend.
//!   - Pod launch or reconnect happens only when neither path is available.
//!     The TUI survives Ctrl-a d, so subsequent invocations
//!     reattach and replay the previous conversation instead of
//!     landing on the welcome screen. A replacement frontend resumes the last
//!     remote thread, while the first frontend starts a new one.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use indoc::formatdoc;
use log::{info, trace};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::cli::CodexCommand;
use crate::config::load_json_config;
use crate::daemon::protocol::ClientContext;
use crate::daemon::{self, DaemonServer};
use crate::enter::{confirm_pod_creation, find_local_codex_cli, launch_pod};
use crate::git::get_repo_root;
use crate::pty_attach;
use crate::pty_session::{serve_ws_session_with_params, SessionSpec, SessionWatch};

pub(crate) const CODEX_MAX_MESSAGE_SIZE: usize = 128 * 1024 * 1024;

pub fn codex(cmd: &CodexCommand) -> Result<()> {
    let repo_root = get_repo_root()?;
    let socket_path = daemon::socket_path()?;
    let codex_bin = find_local_codex_cli();

    // form_urlencoded escapes the repo path so absolute paths with
    // slashes survive the URL.  Pod names are ASCII-only per the
    // PodName validator, so the path segment does not need escaping.
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("repo_path", &repo_root.to_string_lossy());
    if let Some(host) = cmd.container_config.resolve_host()? {
        query.append_pair("host", &serde_json::to_string(&host)?);
    }
    if let Some(codex_bin) = &codex_bin {
        query.append_pair("codex_cli_path", &codex_bin.to_string_lossy());
    }
    query.append_pair(
        "no_dangerously_bypass_approvals_and_sandbox",
        if cmd.no_dangerously_bypass_approvals_and_sandbox {
            "true"
        } else {
            "false"
        },
    );
    query.append_pair(
        "reauth",
        if cmd.action.is_some() {
            "true"
        } else {
            "false"
        },
    );
    let query = query.finish();
    let path = format!("/pod/codex/{}?{query}", cmd.name);

    match attach_codex(&socket_path, &path, cmd.args.clone()) {
        Ok(outcome) => return finish_codex_attachment(outcome),
        Err(error)
            if error
                .downcast_ref::<pty_attach::SessionUnavailable>()
                .is_some() =>
        {
            trace!("Codex frontend needs pod preparation");
        }
        Err(error) => return Err(error),
    }

    if codex_bin.is_none() {
        return Err(anyhow::anyhow!(
            "codex CLI not found in PATH. Install it from https://github.com/openai/codex"
        ));
    }

    let host_override = cmd.container_config.resolve_host()?;
    confirm_pod_creation(&cmd.name, &repo_root, cmd.create)?;
    launch_pod(
        &cmd.name,
        host_override,
        cmd.container_config.devcontainer.clone(),
    )?;

    let outcome = attach_codex(&socket_path, &path, cmd.args.clone()).map_err(|error| {
        if error
            .downcast_ref::<pty_attach::SessionUnavailable>()
            .is_some()
        {
            anyhow::anyhow!("pod connection remained unavailable after launch")
        } else {
            error
        }
    })?;
    finish_codex_attachment(outcome)
}

fn attach_codex(
    socket_path: &std::path::Path,
    path: &str,
    extra_args: Vec<String>,
) -> Result<pty_attach::AttachOutcome> {
    pty_attach::attach(
        pty_attach::PtyTransport::Unix {
            socket: socket_path.to_path_buf(),
        },
        path,
        // Daemon's Unix socket does not validate Authorization.
        "",
        pty_attach::WireParams::Attach {
            extra_args,
            client_context: ClientContext::current(),
        },
        None,
    )
}

fn finish_codex_attachment(outcome: pty_attach::AttachOutcome) -> Result<()> {
    match outcome {
        pty_attach::AttachOutcome::Detached => {
            eprintln!("[detached from session]");
        }
        pty_attach::AttachOutcome::SessionEnded => {}
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Daemon-side WebSocket handler for /pod/codex/{name}
// ---------------------------------------------------------------------------

/// Build a stateless router that mounts the codex WebSocket route on
/// the daemon's main listener.  The caller (run_daemon) merges this
/// into the protocol router via `serve_daemon`'s `extra` arg.
pub fn daemon_routes(daemon: Arc<DaemonServer>) -> Router<()> {
    Router::new()
        .route("/pod/codex/{name}", any(codex_ws_handler))
        .with_state(daemon)
}

#[derive(Debug, Deserialize)]
struct CodexQuery {
    host: Option<String>,
    repo_path: PathBuf,
    #[serde(default)]
    reauth: bool,
    /// Absolute path to the local codex binary, resolved by the
    /// client.  Forwarded so the daemon does not have to find codex
    /// on its own (typically narrower) PATH.
    codex_cli_path: Option<PathBuf>,
    no_dangerously_bypass_approvals_and_sandbox: bool,
}

async fn codex_ws_handler(
    ws: WebSocketUpgrade,
    State(daemon): State<Arc<DaemonServer>>,
    Path(name): Path<String>,
    Query(q): Query<CodexQuery>,
) -> Response {
    let scope = (|| -> Result<()> {
        let host = q.host.as_deref().map(serde_json::from_str).transpose()?;
        daemon.validate_named_scope(&q.repo_path, &name, host)?;
        Ok(())
    })();
    if let Err(error) = scope {
        return axum::response::IntoResponse::into_response((
            axum::http::StatusCode::CONFLICT,
            format!("{error:#}"),
        ));
    }
    ws.on_upgrade(move |mut socket| async move {
        let session_name = codex_session_name(&q.repo_path, &name);
        let sessions = daemon.pty_sessions();
        let preparation = if q.reauth {
            read_host_credentials().map(Some)
        } else {
            Ok(None)
        };
        let preparation = match preparation {
            Ok(preparation) => preparation,
            Err(error) => {
                // The client sends Attach before reading responses. Closing
                // before consuming it can hide this error behind Broken pipe.
                match socket.recv().await {
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        eprintln!("codex: reading failed reauth attachment: {error}");
                        return;
                    }
                    None => return,
                }
                let message = json!({"type":"session_error", "error":format!("{error:#}")});
                if let Err(error) = socket
                    .send(axum::extract::ws::Message::Text(message.to_string().into()))
                    .await
                {
                    eprintln!("codex: reporting reauth failure: {error}");
                }
                return;
            }
        };
        let context_daemon = daemon.clone();
        let context_repo_path = q.repo_path.clone();
        serve_ws_session_with_params(
            socket,
            sessions,
            session_name,
            q.reauth,
            move |client_context| {
                context_daemon.remember_client_context(&context_repo_path, client_context)
            },
            move |extra_args| {
                tokio::task::block_in_place(|| {
                    let credentials = preparation;
                    if let Some(credentials) = credentials {
                        let Some((url, token, _)) = daemon.connected_codex_pod(&q.repo_path, &name)
                        else {
                            return Ok(None);
                        };
                        daemon.remove_codex_proxy(&q.repo_path, &name);
                        let pod = crate::pod::PodClient::new_with_timeout(
                            &url,
                            &token,
                            Duration::from_secs(250),
                        )?;
                        pod.reauth_codex(&credentials)?;
                    }
                    build_codex_spec(
                        &daemon,
                        &q.repo_path,
                        &name,
                        q.codex_cli_path.as_deref(),
                        q.no_dangerously_bypass_approvals_and_sandbox,
                        extra_args,
                    )
                })
            },
        )
        .await
    })
}

fn build_codex_spec(
    daemon: &Arc<DaemonServer>,
    repo_path: &std::path::Path,
    pod_name: &str,
    codex_bin: Option<&std::path::Path>,
    no_dangerously_bypass_approvals_and_sandbox: bool,
    extra_args: Vec<String>,
) -> Result<Option<SessionSpec>> {
    let Some((container_url, container_token, codex_state)) =
        daemon.connected_codex_pod(repo_path, pod_name)
    else {
        return Ok(None);
    };
    let codex_bin = codex_bin.ok_or_else(|| {
        anyhow::anyhow!(
            "codex CLI not found in PATH. Install it from https://github.com/openai/codex"
        )
    })?;

    let json_config = load_json_config(repo_path)?;
    let bypass = !no_dangerously_bypass_approvals_and_sandbox
        && json_config.codex.dangerously_bypass_approvals_and_sandbox;

    // Live state means Codex is already initialized. Without it, offer local
    // credentials so the pod can initialize or retain its native login. A live
    // local frontend bypasses this builder entirely, even when its pod
    // connection is temporarily unavailable.
    if codex_state.is_none() {
        let pod = crate::pod::PodClient::new_with_timeout(
            &container_url,
            &container_token,
            Duration::from_secs(30),
        )?;
        write_codex_credentials(&pod)?;
    }

    crate::async_runtime::block_on(probe_app_server(&container_url, &container_token, bypass))
        .map_err(|error| bootstrap_error(pod_name, error))?;

    // Codex 0.131.0+ can use a Unix socket restricted to the current user.
    let proxy =
        daemon.ensure_codex_proxy(repo_path, pod_name, container_url, container_token, bypass)?;

    let remote_url = format!("unix://{}", proxy.socket_path.display());
    let mut cmd = vec![
        codex_bin.to_string_lossy().into_owned(),
        "--remote".to_string(),
        remote_url,
    ];
    // Let Codex choose the latest remote thread, or start one when history is
    // empty, without interpreting the frontend's protocol traffic.
    cmd.push("resume".to_string());
    cmd.push("--last".to_string());
    cmd.extend(extra_args);

    let recovery = FrontendRecovery {
        daemon: Arc::downgrade(daemon),
        repo_path: repo_path.to_path_buf(),
        pod_name: pod_name.to_string(),
        codex_bin: codex_bin.to_path_buf(),
        no_dangerously_bypass_approvals_and_sandbox,
    };
    Ok(Some(SessionSpec {
        name: codex_session_name(repo_path, pod_name),
        cmd,
        workdir: None,
        env: Vec::new(),
        on_spawn: Some(Box::new(move |watch| {
            tokio::spawn(async move {
                if let Err(error) = recovery.monitor(watch).await {
                    eprintln!("codex: recovering frontend: {error:#}");
                }
            });
        })),
    }))
}

struct FrontendRecovery {
    daemon: Weak<DaemonServer>,
    repo_path: PathBuf,
    pod_name: String,
    codex_bin: PathBuf,
    no_dangerously_bypass_approvals_and_sandbox: bool,
}

impl FrontendRecovery {
    async fn monitor(self, mut watch: SessionWatch) -> Result<()> {
        match self.recover(&mut watch).await {
            Err(error) if error.downcast_ref::<CodexAuthenticationError>().is_some() => {
                let error = bootstrap_error(&self.pod_name, error);
                watch.fail(format!("{error:#}")).await
            }
            result => result,
        }
    }

    async fn recover(&self, watch: &mut SessionWatch) -> Result<()> {
        // A live frontend is explicit demand even while idle or while its
        // upstream WebSocket is down. Drop that demand when this session ends.
        let _demand = self
            .daemon
            .upgrade()
            .and_then(|daemon| daemon.frontend_reconnect_demand(&self.repo_path, &self.pod_name));
        loop {
            if reconnect_failed(watch.screen.lock().await.screen()) {
                break;
            }
            if !watch.changed().await {
                return Ok(());
            }
        }
        info!(
            "codex: frontend for '{}' exhausted reconnects",
            self.pod_name
        );
        loop {
            if !watch.is_current().await {
                return Ok(());
            }
            let Some(daemon) = self.daemon.upgrade() else {
                return Ok(());
            };
            if let Some((url, token, _)) =
                daemon.connected_codex_pod(&self.repo_path, &self.pod_name)
            {
                // Pod connectivity alone does not prove that its Codex daemon
                // can initialize a frontend. Probe without starting a thread.
                match probe_app_server(&url, &token, false).await {
                    Ok(()) => {
                        if watch
                            .replace(|| {
                                tokio::task::block_in_place(|| {
                                    // Launch arguments can contain an initial
                                    // prompt. Resume state without replaying it.
                                    build_codex_spec(
                                        &daemon,
                                        &self.repo_path,
                                        &self.pod_name,
                                        Some(&self.codex_bin),
                                        self.no_dangerously_bypass_approvals_and_sandbox,
                                        Vec::new(),
                                    )
                                })
                            })
                            .await?
                        {
                            info!("codex: replaced exhausted frontend for '{}'", self.pod_name);
                            return Ok(());
                        }
                    }
                    Err(error) if error.downcast_ref::<CodexAuthenticationError>().is_some() => {
                        return Err(error);
                    }
                    Err(error) => trace!("codex: waiting for app-server recovery: {error:#}"),
                }
            }
            drop(daemon);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// Codex 0.163.0 renders this status immediately above its composer. Inspect
/// that area after terminal parsing so ANSI updates and read boundaries cannot
/// turn conversation text or a typed draft into a restart request.
fn reconnect_failed(screen: &vt100::Screen) -> bool {
    let (_, cols) = screen.size();
    let rows: Vec<String> = screen.rows(0, cols).collect();
    let cursor_row = usize::from(screen.cursor_position().0);
    if rows
        .iter()
        .any(|row| row.trim_start().starts_with("Agent command center"))
        && rows
            .iter()
            .rev()
            .find(|row| !row.trim().is_empty())
            .is_some_and(|row| {
                row.trim_start()
                    .starts_with("Reconnect failed \u{2014} agent list")
            })
    {
        return true;
    }
    let Some(composer) = rows[..=cursor_row]
        .iter()
        .rposition(|row| row.trim_start().starts_with('\u{203a}'))
    else {
        return false;
    };
    let Some(status) = rows[..composer].iter().rposition(|row| {
        row.trim_start()
            .trim_start_matches('\u{2022}')
            .trim_start()
            .starts_with("Reconnect failed")
    }) else {
        return false;
    };
    // Only Codex's queued-input preview may sit between the status and the
    // composer. The quit footer distinguishes offline UI from normal history.
    let between = &rows[status + 1..composer];
    (between.iter().all(|row| row.trim().is_empty())
        || between
            .iter()
            .find(|row| !row.trim().is_empty())
            .is_some_and(|row| {
                row.trim_start().trim_start_matches('\u{2022}').trim_start()
                    == "Queued follow-up inputs"
            }))
        && rows[cursor_row + 1..]
            .iter()
            .any(|row| row.trim_end().ends_with(" quit"))
}

async fn probe_app_server(url: &str, token: &str, bypass: bool) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let request = build_pod_ws_request(url, token, bypass)?;
        let (mut ws, _) = tokio_tungstenite::connect_async_with_config(
            request,
            Some(codex_websocket_config()),
            false,
        )
        .await
        .context("connecting to Codex app-server for bootstrap")?;
        ws.send(tungstenite::Message::Text(
            json!({
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientInfo": {"name": "rumpelpod-bootstrap", "version": env!("CARGO_PKG_VERSION")},
                },
            })
            .to_string()
            .into(),
        ))
        .await?;
        for (id, operation) in [(1, "initialize"), (2, "account/read")] {
            loop {
                let message = ws.next().await.context("Codex closed during bootstrap")??;
                let tungstenite::Message::Text(text) = message else {
                    continue;
                };
                let response: Value = serde_json::from_str(&text)?;
                if response["id"] != id {
                    continue;
                }
                check_bootstrap_response(operation, &response)?;
                break;
            }
            if id == 1 {
                ws.send(tungstenite::Message::Text(
                    json!({"method":"initialized"}).to_string().into(),
                )).await?;
                ws.send(tungstenite::Message::Text(json!({
                    "id":2,"method":"account/read","params":{"refreshToken":false}
                }).to_string().into())).await?;
            }
        }
        ws.close(None).await?;
        Ok(())
    })
    .await
    .context("timed out probing Codex app-server bootstrap")?
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct CodexAuthenticationError(String);

fn check_bootstrap_response(operation: &str, response: &Value) -> Result<()> {
    if let Some(error) = response.get("error") {
        let message = error["message"].as_str().unwrap_or("unknown Codex error");
        let code = &error["code"];
        let detail = format!("{operation} failed: {message} (code {code})");
        let lower = message.to_ascii_lowercase();
        // -32603 is also used for unrelated configuration and service errors.
        let auth_failure = operation == "account/read"
            && ((lower.contains("cloud config")
                && lower.contains("authentication failed")
                && lower.contains("401"))
                || lower.contains("token_revoked")
                || (lower.contains("refresh token")
                    && (lower.contains("revoked")
                        || lower.contains("expired")
                        || lower.contains("already been used"))));
        if auth_failure {
            return Err(CodexAuthenticationError(detail).into());
        }
        return Err(anyhow::anyhow!("{detail}"));
    }
    let result = response
        .get("result")
        .context("Codex bootstrap response has no result")?;
    if operation == "account/read"
        && result["requiresOpenaiAuth"] == true
        && result["account"].is_null()
    {
        return Err(CodexAuthenticationError("Codex has no account; sign in again".into()).into());
    }
    Ok(())
}

fn bootstrap_error(pod: &str, error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<CodexAuthenticationError>().is_some() {
        error.context(formatdoc! {"
            Codex authentication failed inside pod '{pod}'.
            To replace the pod's credentials with your current host login, run:
              rumpel codex {pod} reauth
            If your host login is also invalid, run 'codex login' first, then retry reauth.
        "})
    } else {
        error
    }
}

/// Validate the credential shape without echoing values or treating login
/// status as proof that an OAuth session has not been revoked.
pub(crate) fn validate_codex_credentials(credentials: &Value) -> Result<()> {
    let nonempty = |value: &Value| value.as_str().is_some_and(|s| !s.trim().is_empty());
    let valid = match credentials["auth_mode"].as_str() {
        Some("apikey") => nonempty(&credentials["OPENAI_API_KEY"]),
        Some("chatgpt") | None => {
            let tokens = &credentials["tokens"];
            nonempty(&tokens["access_token"])
                && nonempty(&tokens["refresh_token"])
                && nonempty(&tokens["id_token"])
        }
        Some(_) => false,
    };
    if !valid {
        return Err(anyhow::anyhow!(
            "Host Codex credentials are missing or unsupported. Run `codex login` first."
        ));
    }
    Ok(())
}

fn read_host_credentials() -> Result<Value> {
    let home = dirs::home_dir().context("could not determine home directory")?;
    let data = std::fs::read(home.join(".codex/auth.json"))
        .context("Cannot read host Codex credentials. Run `codex login` first.")?;
    let credentials = serde_json::from_slice(&data)
        .map_err(|_| anyhow::anyhow!("Invalid host Codex auth.json. Run `codex login` first."))?;
    validate_codex_credentials(&credentials)?;
    Ok(credentials)
}

pub(crate) fn codex_session_name(repo_path: &std::path::Path, pod_name: &str) -> String {
    let repo_path = repo_path.display();
    format!("codex:{repo_path}:{pod_name}")
}

/// Copy the local machine's codex credentials into the pod.
///
/// Offer local auth and config when present. The pod decides whether it
/// needs them: native login and refreshes can outlive the host's credentials.
fn write_codex_credentials(pod: &crate::pod::PodClient) -> Result<()> {
    let local_home = dirs::home_dir().context("could not determine home directory")?;
    let codex_dir = local_home.join(".codex");
    let mut entries = Vec::new();
    for name in ["auth.json", "config.toml"] {
        let path = codex_dir.join(name);
        if path
            .try_exists()
            .with_context(|| format!("checking local Codex {name}"))?
        {
            entries.push((format!(".codex/{name}"), path));
        }
    }

    let (read_end, write_end) = std::io::pipe().context("creating pipe for codex tar")?;
    let handle = std::thread::spawn(move || -> Result<()> {
        let mut archive = tar::Builder::new(write_end);
        for (rel, src) in &entries {
            archive
                .append_path_with_name(src, rel)
                .with_context(|| format!("archiving {rel}"))?;
        }
        archive.into_inner().context("finalizing codex tar")?;
        Ok(())
    });

    pod.put_agent_files("codex", read_end, None)
        .context("uploading codex credentials")?;
    handle
        .join()
        .map_err(|_| anyhow::anyhow!("codex tar thread panicked"))??;
    Ok(())
}

// ---------------------------------------------------------------------------
// WebSocket proxy (runs inside the daemon process)
// ---------------------------------------------------------------------------

pub(crate) fn codex_websocket_config() -> tungstenite::protocol::WebSocketConfig {
    // Codex's remote client accepts 128 MiB frames and messages. Plugin
    // catalogs arrive as single frames, so either proxy imposing a smaller
    // limit can trigger a reconnect loop.
    tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(CODEX_MAX_MESSAGE_SIZE))
        .max_frame_size(Some(CODEX_MAX_MESSAGE_SIZE))
}

/// Accept loop for the daemon-managed codex WebSocket proxy.
///
/// Each incoming connection from the local codex TUI is forwarded to
/// the pod server's `/codex` endpoint.
///
/// `ready_tx` fires once the accept loop is running so callers know
/// the proxy is actually processing connections (not just bound).
pub(crate) async fn run_codex_proxy(
    listener: tokio::net::UnixListener,
    directory: crate::daemon::socket_dir::ProxySocketDir,
    container_url: String,
    container_token: String,
    bypass: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<()>,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    let _ = ready_tx.send(());
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let stream = tokio::select! {
            biased;
            _ = cancel_rx.changed() => break,
            Some(result) = connections.join_next() => {
                if let Err(error) = result {
                    if !error.is_cancelled() {
                        log::error!("Codex proxy connection task failed: {error}");
                    }
                }
                continue;
            }
            result = listener.accept() => {
                match result {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        eprintln!("codex proxy: accept error: {e}");
                        continue;
                    }
                }
            }
        };
        let url = container_url.clone();
        let container_token = container_token.clone();
        let bypass = bypass.load(Ordering::Relaxed);
        connections.spawn(async move {
            if let Err(e) = proxy_connection(stream, &url, &container_token, bypass).await {
                eprintln!("codex proxy: connection error: {e:#}");
            }
        });
    }
    // Dropping a pod or replacing its endpoint must also release upstream
    // exec sessions, including handshakes that never produced a response.
    connections.abort_all();
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            if !error.is_cancelled() {
                log::error!("Codex proxy connection task failed: {error}");
            }
        }
    }
    drop(listener);
    if let Err(error) = directory.close() {
        eprintln!("Codex proxy socket cleanup: {error}");
    }
}

async fn proxy_connection(
    stream: tokio::net::UnixStream,
    container_url: &str,
    container_token: &str,
    bypass: bool,
) -> Result<()> {
    let mut client_ws =
        tokio_tungstenite::accept_async_with_config(stream, Some(codex_websocket_config()))
            .await
            .context("accepting WebSocket from codex TUI")?;

    let server_ws = match connect_pod_codex(container_url, container_token, bypass).await {
        Ok(ws) => ws,
        Err(error) => {
            let frame = tungstenite::protocol::CloseFrame {
                code: tungstenite::protocol::frame::coding::CloseCode::Error,
                reason: "Rumpelpod cannot reach the pod's Codex endpoint; run `rumpel connect <pod>` and retry."
                    .into(),
            };
            // A disconnected frontend must not hold up upstream cleanup.
            match tokio::time::timeout(Duration::from_secs(1), client_ws.close(Some(frame))).await {
                Ok(Ok(())) => {}
                Ok(Err(close_error)) => {
                    log::debug!("Codex proxy failure notification: {close_error}")
                }
                Err(_) => log::debug!("Codex proxy failure notification timed out"),
            }
            return Err(error);
        }
    };

    let (mut client_write, mut client_read) = client_ws.split();
    let (mut server_write, mut server_read) = server_ws.split();

    loop {
        tokio::select! {
            msg = client_read.next() => {
                match msg {
                    Some(msg) => {
                        let msg = msg.context("reading WebSocket from codex TUI")?;
                        server_write.send(msg).await.context("forwarding WebSocket to pod /codex")?;
                    }
                    None => break,
                }
            }
            msg = server_read.next() => {
                match msg {
                    Some(msg) => {
                        let msg = msg.context("reading WebSocket from pod /codex")?;
                        client_write.send(msg).await.context("forwarding WebSocket to codex TUI")?;
                    }
                    None => break,
                }
            }
        }
    }

    Ok(())
}

async fn connect_pod_codex(
    container_url: &str,
    container_token: &str,
    bypass: bool,
) -> Result<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>> {
    // A live local listener does not prove that its SSH/Docker exec is
    // responsive. Bound the entire retry loop so a stalled exec cannot
    // outlive the frontend's wait for initialize. An individual handshake
    // can use the remaining budget, including a slow but healthy SSH hop.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let request = build_pod_ws_request(container_url, container_token, bypass)?;
        let error = match tokio::time::timeout_at(
            deadline,
            tokio_tungstenite::connect_async_with_config(
                request,
                Some(codex_websocket_config()),
                false,
            ),
        )
        .await
        {
            Ok(Ok((ws, _))) => return Ok(ws),
            Ok(Err(error)) => anyhow::Error::new(error).context("pod /codex WebSocket handshake"),
            Err(error) => {
                anyhow::Error::new(error).context("pod /codex WebSocket handshake timed out")
            }
        };
        let retry_at = tokio::time::Instant::now() + Duration::from_millis(100);
        if retry_at >= deadline {
            return Err(error.context(format!(
                "could not connect to pod Codex endpoint {container_url} within 5 seconds"
            )));
        }
        trace!("Codex proxy retrying pod connection: {error:#}");
        tokio::time::sleep_until(retry_at).await;
    }
}

fn build_pod_ws_request(
    container_url: &str,
    token: &str,
    bypass: bool,
) -> Result<tungstenite::http::Request<()>> {
    let mut ws_url = Url::parse(container_url).context("parsing container URL")?;
    let scheme = match ws_url.scheme() {
        "http" => "ws",
        "https" => "wss",
        other => return Err(anyhow::anyhow!("unexpected scheme: {other}")),
    };
    ws_url
        .set_scheme(scheme)
        .expect("ws/wss are always valid schemes");
    ws_url.set_path(&format!("{}/codex", ws_url.path().trim_end_matches('/')));
    ws_url
        .query_pairs_mut()
        .append_pair("bypass", if bypass { "true" } else { "false" });

    let host = match ws_url.port() {
        Some(port) => format!("{}:{port}", ws_url.host_str().unwrap_or("localhost")),
        None => ws_url.host_str().unwrap_or("localhost").to_string(),
    };
    tungstenite::http::Request::builder()
        .uri(ws_url.as_str())
        .header("Host", &host)
        .header("Authorization", format!("Bearer {token}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .body(())
        .context("building WebSocket request for pod server")
}

#[cfg(test)]
mod proxy_tests;

#[cfg(test)]
mod tests {
    use super::reconnect_failed;

    #[test]
    fn codex_failure_banner_survives_split_terminal_updates() {
        let mut parser = vt100::Parser::new(24, 80, 0);
        let terminal = concat!(
            "\x1b[2;1H\u{2022} \x1b[1mReconnect failed\x1b[0m",
            " \u{2014} check the endpoint, then relaunch (2m 0s)",
            "\x1b[4;1H\u{203a} unsent draft",
            "\x1b[6;3H\u{2303}c quit",
            "\x1b[4;15H",
        );
        for byte in terminal.as_bytes() {
            parser.process(&[*byte]);
        }
        assert!(reconnect_failed(parser.screen()));
    }

    #[test]
    fn codex_failure_text_in_draft_or_history_does_not_request_restart() {
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(
            concat!(
                "\x1b[2;1H\u{2022} Reconnect failed in quoted output",
                "\x1b[4;1H\u{203a} Reconnect failed in a draft",
                "\x1b[6;3H? for shortcuts",
                "\x1b[4;20H",
            )
            .as_bytes(),
        );
        assert!(!reconnect_failed(parser.screen()));
        parser.process(
            concat!(
                "\x1b[3;1H\u{2022} Reconnecting to server (1s)",
                "\x1b[6;1H\x1b[2K  \u{2303}c quit",
                "\x1b[4;20H",
            )
            .as_bytes(),
        );
        assert!(!reconnect_failed(parser.screen()));
        parser.process(
            concat!(
                "\x1b[4;1H\x1b[2K\u{2022} Queued follow-up inputs",
                "\x1b[5;1H  \u{21b3} queued message",
                "\x1b[6;1H\x1b[2K\u{203a} draft",
                "\x1b[8;3H\u{2303}c quit",
                "\x1b[6;8H",
            )
            .as_bytes(),
        );
        assert!(!reconnect_failed(parser.screen()));
    }

    #[test]
    fn codex_failure_banner_with_queued_input_requests_restart() {
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(
            concat!(
                "\x1b[2;1H\u{2022} Reconnect failed \u{2014} check the endpoint, then relaunch",
                "\x1b[4;1H\u{2022} Queued follow-up inputs",
                "\x1b[5;1H  \u{21b3} queued message",
                "\x1b[7;1H\u{203a} draft",
                "\x1b[9;3H\u{2303}c quit",
                "\x1b[7;8H",
            )
            .as_bytes(),
        );
        assert!(reconnect_failed(parser.screen()));
    }

    #[test]
    fn codex_failure_banner_in_agent_center_requests_restart() {
        let mut parser = vt100::Parser::new(24, 100, 0);
        parser.process(
            concat!(
                "\x1b[2;3HAgent command center  Group: Project  g",
                "\x1b[5;3H\u{203a} Selected task",
                "\x1b[24;3HReconnect failed \u{2014} agent list is stale; relaunch to retry",
            )
            .as_bytes(),
        );
        assert!(reconnect_failed(parser.screen()));
    }
}
