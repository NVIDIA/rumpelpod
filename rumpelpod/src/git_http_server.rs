// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Git HTTP server for exposing host repositories to pods.
//!
//! Runs a single axum server that serves git repositories via
//! git-http-backend CGI, allowing containers to fetch from and push to the host.
//!
//! Authentication uses bearer tokens: each pod is assigned a unique token
//! when registered. The server maintains a mapping from tokens to pod info
//! (git directory and pod name). When a request arrives, the server looks up
//! the token to determine which repo to serve and which pod name to set.
//!
//! The server sets the `POD_NAME` environment variable when invoking git-http-backend,
//! which is then available to git hooks for access control.
//!
//! The server can listen on TCP sockets (for local containers) or Unix sockets
//! (for SSH remote port forwarding to remote containers).
//!
//! Additionally, the server implements a minimal Git LFS Batch API so that
//! pods can download LFS objects from the host repo's `.git/lfs/` and
//! upload new LFS objects.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rusqlite::Connection;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use cgi_service::{CgiConfig, CgiService};
use log::{debug, error, warn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tower_service::Service;

use crate::async_runtime::RUNTIME;
use crate::config::load_json_config;

/// Locate git-http-backend by querying `git --exec-path`.
fn git_http_backend_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        if let Ok(output) = std::process::Command::new("git")
            .arg("--exec-path")
            .output()
        {
            if output.status.success() {
                let exec_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let path = format!("{exec_path}/git-http-backend");
                if Path::new(&path).exists() {
                    return path;
                }
            }
        }
        "/usr/lib/git-core/git-http-backend".to_string()
    })
}

/// Environment variable set by the HTTP server to identify the pod.
/// This is used by the pre-receive hook for access control.
pub const POD_NAME_ENV: &str = "POD_NAME";

/// Information about a registered pod.
#[derive(Clone)]
struct PodInfo {
    /// Repository root used for configuration that applies to the pod.
    repo_path: PathBuf,
    /// Path to the host repository's `.git` directory.
    git_dir: PathBuf,
    /// Resolved git directories for submodules, keyed by displaypath.
    submodule_git_dirs: Vec<(String, PathBuf)>,
    /// Name of the pod (used for access control in hooks).
    pod_name: String,
    instance: Option<String>,
    source_access: bool,
}

enum SshAgentBackend {
    Managed(PathBuf),
    Ambient,
}

const MAX_AMBIENT_SSH_AGENTS: usize = 32;
const SSH_AGENT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SSH_AGENT_MESSAGE_SIZE: usize = 256 * 1024;

#[derive(Clone)]
struct AmbientSshAgentCandidate {
    generation: u64,
    socket_path: PathBuf,
}

#[derive(Default)]
struct AmbientSshAgentState {
    next_generation: u64,
    candidates: Vec<AmbientSshAgentCandidate>,
}

/// Daemon-lifetime candidates scoped to the checkout that supplied them.
///
/// Registration does not touch the socket. The first agent request from a pod
/// probes candidates from newest to oldest and discards ones that no longer
/// answer the SSH agent protocol.
#[derive(Clone, Default)]
pub struct AmbientSshAgents {
    state: Arc<Mutex<HashMap<PathBuf, AmbientSshAgentState>>>,
}

impl AmbientSshAgents {
    pub fn remember(&self, repo_path: &Path, socket_path: PathBuf) {
        let mut states = self.state.lock().unwrap();
        let state = states.entry(repo_path.to_path_buf()).or_default();
        state
            .candidates
            .retain(|candidate| candidate.socket_path != socket_path);
        state.next_generation = state
            .next_generation
            .checked_add(1)
            .expect("ambient SSH agent generation overflowed");
        let generation = state.next_generation;
        state.candidates.push(AmbientSshAgentCandidate {
            generation,
            socket_path,
        });
        if state.candidates.len() > MAX_AMBIENT_SSH_AGENTS {
            let excess = state.candidates.len() - MAX_AMBIENT_SSH_AGENTS;
            state.candidates.drain(..excess);
        }
    }

    async fn connect_latest_live(&self, repo_path: &Path) -> Option<tokio::net::UnixStream> {
        loop {
            let candidate = self
                .state
                .lock()
                .unwrap()
                .get(repo_path)?
                .candidates
                .last()
                .cloned()?;
            match connect_and_probe_ssh_agent(&candidate.socket_path).await {
                Ok(agent) => return Some(agent),
                Err(error) => {
                    let path = candidate.socket_path.display();
                    debug!("ambient ssh-agent candidate {path} is unavailable: {error:#}");
                    let mut states = self.state.lock().unwrap();
                    let state = states.get_mut(repo_path)?;
                    if state
                        .candidates
                        .last()
                        .is_some_and(|latest| latest.generation == candidate.generation)
                    {
                        state.candidates.pop();
                    }
                }
            }
        }
    }
}

async fn connect_and_probe_ssh_agent(socket_path: &Path) -> Result<tokio::net::UnixStream> {
    timeout(SSH_AGENT_PROBE_TIMEOUT, async {
        let mut agent = tokio::net::UnixStream::connect(socket_path).await?;
        agent.write_all(&[0, 0, 0, 1, 11]).await?;

        let mut length = [0u8; 4];
        agent.read_exact(&mut length).await?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > MAX_SSH_AGENT_MESSAGE_SIZE {
            return Err(anyhow::anyhow!(
                "invalid SSH agent response length {length}"
            ));
        }
        let mut response = vec![0u8; length];
        agent.read_exact(&mut response).await?;
        match response[0] {
            5 | 12 => Ok(agent),
            message_type => Err(anyhow::anyhow!(
                "unexpected SSH agent response type {message_type}"
            )),
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("SSH agent probe timed out"))?
}

/// Shared state for the git HTTP server.
///
/// Validates bearer tokens by querying the SQLite database on each
/// request. Pod metadata (repository and submodule directories)
/// is derived from the database record rather than cached in memory,
/// so no registration/unregistration is needed.
#[derive(Clone)]
pub struct SharedGitServerState {
    db: Arc<Mutex<Connection>>,
    ambient_ssh_agents: AmbientSshAgents,
}

impl SharedGitServerState {
    pub fn new(db: Arc<Mutex<Connection>>, ambient_ssh_agents: AmbientSshAgents) -> Self {
        Self {
            db,
            ambient_ssh_agents,
        }
    }

    /// Look up pod info by token.  Queries the database and derives
    /// the repository and submodule paths from the stored record.
    fn get_pod_info(&self, token: &str) -> Result<Option<PodInfo>> {
        let conn = self.db.lock().unwrap();
        let Some(record) = crate::daemon::db::get_pod_by_token(&conn, token)? else {
            return Ok(None);
        };
        drop(conn);

        let repo_path = PathBuf::from(&record.repo_path);
        let mut instance = None;
        if !record.manifest.is_empty() {
            let manifest: crate::pod_metadata::Manifest = serde_json::from_str(&record.manifest)?;
            instance = Some(manifest.instance.clone());
            if !crate::pod_metadata::owns_refs(&repo_path, &record.name, &manifest.instance)? {
                return Ok(None);
            }
        }
        let git_dir = std::fs::canonicalize(crate::gateway::resolve_git_dir(&repo_path)?)
            .with_context(|| {
                let repo_path = repo_path.display();
                format!("resolving Git directory for {repo_path}")
            })?;
        let submodule_git_dirs = crate::gateway::resolve_submodule_git_dirs(&repo_path);

        let source_access = token
            == if record.git_token.is_empty() {
                &record.token
            } else {
                &record.git_token
            };
        Ok(Some(PodInfo {
            instance,
            source_access,
            repo_path,
            git_dir,
            submodule_git_dirs,
            pod_name: record.name,
        }))
    }

    /// Generate a new random token for a pod.
    pub fn generate_token() -> String {
        use rand::distr::Alphanumeric;
        use rand::RngExt;
        rand::rng()
            .sample_iter(&Alphanumeric)
            .take(64)
            .map(char::from)
            .collect()
    }
}

/// A running git HTTP server instance.
/// Stops the server when dropped.
pub struct GitHttpServer {
    /// Handle to the spawned tokio task running the server.
    task_handle: JoinHandle<()>,
    /// The port the server is bound to.
    pub port: u16,
}

impl GitHttpServer {
    /// Start a new git HTTP server with shared state for handling multiple pods.
    ///
    /// The server binds to the specified address. If port is 0, a random port is assigned.
    /// Returns the server instance.
    pub fn start(
        bind_address: &str,
        port: u16,
        state: SharedGitServerState,
        llm_cache_proxy: Option<crate::llm::cache_proxy::LlmCacheProxyState>,
    ) -> Result<Self> {
        let addr: SocketAddr = format!("{bind_address}:{port}")
            .parse()
            .context("parsing bind address")?;

        debug!(
            "Starting git HTTP server on {} (requested port: {})",
            addr, port
        );

        // Bind manually using socket2 to ensure SO_REUSEADDR is set.
        let domain = if addr.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };

        let socket =
            Socket::new(domain, Type::STREAM, Some(Protocol::TCP)).context("creating socket")?;

        socket
            .set_reuse_address(true)
            .context("setting SO_REUSEADDR")?;

        socket
            .bind(&addr.into())
            .context("binding git HTTP server")?;
        socket.listen(128).context("listening on socket")?;

        let std_listener: TcpListener = socket.into();
        std_listener
            .set_nonblocking(true)
            .context("setting nonblocking mode")?;

        let bound_addr = std_listener.local_addr().context("getting local address")?;
        let actual_port = bound_addr.port();

        // Convert to tokio listener
        let listener = tokio::net::TcpListener::from_std(std_listener)
            .context("converting to tokio listener")?;

        // Build router with explicit LFS routes before the CGI fallback
        let app = build_router(state, llm_cache_proxy);

        // Spawn the server in the background
        let task_handle = RUNTIME.spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                error!("Git HTTP server error: {e}");
            }
        });

        Ok(GitHttpServer {
            task_handle,
            port: actual_port,
        })
    }

    /// Stop the server.
    pub fn stop(&mut self) {
        self.task_handle.abort();
    }
}

impl Drop for GitHttpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Build the axum router with LFS routes and the git-http-backend fallback.
fn build_router(
    state: SharedGitServerState,
    llm_cache_proxy: Option<crate::llm::cache_proxy::LlmCacheProxyState>,
) -> Router {
    let mut router = Router::new()
        .route(
            "/delivery/rumpelpod.git/info/lfs/objects/batch",
            post(lfs_batch_handler),
        )
        .route(
            "/delivery/rumpelpod.git/lfs/objects/{oid}",
            get(lfs_download_handler).put(lfs_upload_handler),
        )
        .route(
            "/rumpelpod.git/info/lfs/objects/batch",
            post(lfs_batch_handler),
        )
        .route(
            "/rumpelpod.git/lfs/objects/{oid}",
            get(lfs_download_handler).put(lfs_upload_handler),
        )
        .route("/ssh-agent", get(ssh_agent_handler))
        .fallback(handle_request)
        .with_state(state);

    if let Some(proxy_state) = llm_cache_proxy {
        use axum::routing::any;
        // Merge the cache proxy routes before the git fallback so they
        // take priority over the CGI catch-all.
        let proxy_router = Router::new()
            .route(
                "/llm-cache-proxy/{provider}/{*rest}",
                any(crate::llm::cache_proxy::handle_llm_cache_proxy),
            )
            .with_state(proxy_state);
        router = proxy_router.merge(router);
    }

    router
}

// -- LFS JSON types -----------------------------------------------------------

#[derive(Deserialize)]
struct LfsBatchRequest {
    operation: String,
    #[serde(default)]
    objects: Vec<LfsObject>,
}

#[derive(Deserialize)]
struct LfsObject {
    oid: String,
    size: u64,
}

#[derive(Serialize)]
struct LfsBatchResponse {
    transfer: String,
    objects: Vec<LfsObjectResponse>,
}

#[derive(Serialize)]
struct LfsObjectResponse {
    oid: String,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    actions: Option<HashMap<String, LfsAction>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<LfsError>,
}

#[derive(Serialize)]
struct LfsAction {
    href: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    header: Option<HashMap<String, String>>,
}

#[derive(Serialize)]
struct LfsError {
    code: u16,
    message: String,
}

// -- LFS helpers --------------------------------------------------------------

const LFS_OID_LEN: usize = 64;

/// Authenticate a request and return the pod info and bearer token.
fn authenticate(
    state: &SharedGitServerState,
    req: &Request<Body>,
) -> Result<(PodInfo, String), Box<Response>> {
    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());

    let token = match auth_header {
        Some(h) if h.starts_with("Bearer ") => &h[7..],
        _ => return Err(Box::new(StatusCode::UNAUTHORIZED.into_response())),
    };

    match state.get_pod_info(token) {
        Ok(Some(mut info)) => {
            let path = req.uri().path().replace("/delivery/", "/");
            let Some(directory) = resolve_git_dir_for_request(&path, &info) else {
                return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
            };
            // LFS uses the common object store even when HEAD belongs to a
            // linked worktree. Git HTTP itself still serves the private gitdir.
            info.git_dir = match git2::Repository::open(&directory) {
                Ok(repository) => repository.commondir().to_path_buf(),
                Err(error) => {
                    warn!("Cannot resolve LFS object store: {error}");
                    return Err(Box::new(StatusCode::INTERNAL_SERVER_ERROR.into_response()));
                }
            };
            Ok((info, token.to_string()))
        }
        Ok(None) => Err(Box::new(StatusCode::UNAUTHORIZED.into_response())),
        Err(error) => {
            warn!("Failed to load pod information: {error:#}");
            Err(Box::new(StatusCode::INTERNAL_SERVER_ERROR.into_response()))
        }
    }
}

fn is_valid_lfs_oid(oid: &str) -> bool {
    oid.len() == LFS_OID_LEN && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Return the path where an LFS object is stored under a given base directory.
/// Layout: `<base>/lfs/objects/XX/YY/<oid>` (XX = oid[0..2], YY = oid[2..4]).
fn lfs_object_path(base: &Path, oid: &str) -> Option<PathBuf> {
    if !is_valid_lfs_oid(oid) {
        return None;
    }

    Some(
        base.join("lfs")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(oid),
    )
}

/// Construct an LFS response with the correct content type.
fn lfs_json_response(status: StatusCode, body: &impl Serialize) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/vnd.git-lfs+json")],
        serde_json::to_string(body).unwrap(),
    )
        .into_response()
}

// -- LFS handlers -------------------------------------------------------------

/// Handle `POST /rumpelpod.git/info/lfs/objects/batch`.
///
/// For downloads, checks whether the object exists in the host's LFS
/// storage and returns a download URL.  For uploads, returns an upload URL
/// (or omits `actions` if the object already exists).
async fn lfs_batch_handler(
    State(state): State<SharedGitServerState>,
    req: Request<Body>,
) -> Response {
    let (info, token) = match authenticate(&state, &req) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };

    let host_header = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost")
        .to_string();

    let auth_value = format!("Bearer {token}");
    let lfs_base = req
        .uri()
        .path()
        .strip_suffix("/info/lfs/objects/batch")
        .expect("LFS batch route")
        .to_string();

    let body_bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let batch_req: LfsBatchRequest = match serde_json::from_slice(&body_bytes) {
        Ok(r) => r,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    if !info.source_access && batch_req.operation != "upload" {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response_objects = Vec::new();

    for obj in &batch_req.objects {
        let host_obj = match lfs_object_path(&info.git_dir, &obj.oid) {
            Some(path) => path,
            None => return StatusCode::BAD_REQUEST.into_response(),
        };

        match batch_req.operation.as_str() {
            "download" => {
                if host_obj.exists() {
                    let mut headers = HashMap::new();
                    headers.insert("Authorization".to_string(), auth_value.clone());
                    let mut actions = HashMap::new();
                    actions.insert(
                        "download".to_string(),
                        LfsAction {
                            href: format!(
                                "http://{}{lfs_base}/lfs/objects/{}",
                                host_header, obj.oid
                            ),
                            header: Some(headers),
                        },
                    );
                    response_objects.push(LfsObjectResponse {
                        oid: obj.oid.clone(),
                        size: obj.size,
                        actions: Some(actions),
                        error: None,
                    });
                } else {
                    response_objects.push(LfsObjectResponse {
                        oid: obj.oid.clone(),
                        size: obj.size,
                        actions: None,
                        error: Some(LfsError {
                            code: 404,
                            message: "Object not found".to_string(),
                        }),
                    });
                }
            }
            "upload" => {
                // Omit actions when the object already exists to signal
                // "already have it" per the LFS batch API spec.
                if host_obj.exists() {
                    response_objects.push(LfsObjectResponse {
                        oid: obj.oid.clone(),
                        size: obj.size,
                        actions: None,
                        error: None,
                    });
                } else {
                    let mut headers = HashMap::new();
                    headers.insert("Authorization".to_string(), auth_value.clone());
                    let mut actions = HashMap::new();
                    actions.insert(
                        "upload".to_string(),
                        LfsAction {
                            href: format!(
                                "http://{}{lfs_base}/lfs/objects/{}",
                                host_header, obj.oid
                            ),
                            header: Some(headers),
                        },
                    );
                    response_objects.push(LfsObjectResponse {
                        oid: obj.oid.clone(),
                        size: obj.size,
                        actions: Some(actions),
                        error: None,
                    });
                }
            }
            _ => {
                response_objects.push(LfsObjectResponse {
                    oid: obj.oid.clone(),
                    size: obj.size,
                    actions: None,
                    error: Some(LfsError {
                        code: 400,
                        message: {
                            let operation = &batch_req.operation;
                            format!("Unknown operation: {operation}")
                        },
                    }),
                });
            }
        }
    }

    let response = LfsBatchResponse {
        transfer: "basic".to_string(),
        objects: response_objects,
    };

    lfs_json_response(StatusCode::OK, &response)
}

/// Handle `GET /rumpelpod.git/lfs/objects/:oid`.
///
/// Serves the LFS object from the host repo's `.git/lfs/` storage.
async fn lfs_download_handler(
    State(state): State<SharedGitServerState>,
    AxumPath(oid): AxumPath<String>,
    req: Request<Body>,
) -> Response {
    let (info, _) = match authenticate(&state, &req) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };

    if !info.source_access {
        return StatusCode::FORBIDDEN.into_response();
    }
    let file_path = match lfs_object_path(&info.git_dir, &oid) {
        Some(path) => path,
        None => return StatusCode::BAD_REQUEST.into_response(),
    };
    if !file_path.exists() {
        return StatusCode::NOT_FOUND.into_response();
    }

    match tokio::fs::read(&file_path).await {
        Ok(data) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/octet-stream")],
            data,
        )
            .into_response(),
        Err(e) => {
            warn!("Failed to read LFS object {oid}: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Handle `PUT /rumpelpod.git/lfs/objects/:oid`.
///
/// Reads the request body, verifies the SHA-256 digest matches the OID, and
/// writes the object into the host repo's `.git/lfs/` storage.
async fn lfs_upload_handler(
    State(state): State<SharedGitServerState>,
    AxumPath(oid): AxumPath<String>,
    req: Request<Body>,
) -> Response {
    let (info, _) = match authenticate(&state, &req) {
        Ok(r) => r,
        Err(resp) => return *resp,
    };

    let obj_path = match lfs_object_path(&info.git_dir, &oid) {
        Some(path) => path,
        None => return StatusCode::BAD_REQUEST.into_response(),
    };

    // 500 MB upper bound -- LFS objects can be large
    let body_bytes = match axum::body::to_bytes(req.into_body(), 500 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let mut hasher = Sha256::new();
    hasher.update(&body_bytes);
    let computed = hex::encode(hasher.finalize());
    if computed != oid {
        return (StatusCode::BAD_REQUEST, "SHA-256 mismatch").into_response();
    }

    if let Some(parent) = obj_path.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            warn!("Failed to create LFS object directory: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    let write = tokio::task::spawn_blocking(move || -> Result<()> {
        let parent = obj_path.parent().context("LFS object has no directory")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&body_bytes)?;
        file.persist(&obj_path)?;
        Ok(())
    })
    .await;
    match write {
        Ok(Ok(())) => StatusCode::OK.into_response(),
        Ok(Err(e)) => {
            warn!("Failed to store LFS object {oid}: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(e) => {
            warn!("Failed to write LFS object {oid}: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Handle an incoming request by validating the bearer token and dispatching to git-http-backend.
async fn handle_request(State(state): State<SharedGitServerState>, req: Request<Body>) -> Response {
    if req.uri().path().ends_with("/info/lfs/objects/batch") {
        if req.method() != axum::http::Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return lfs_batch_handler(State(state), req).await;
    }
    if let Some((_, oid)) = req.uri().path().rsplit_once("/lfs/objects/") {
        let oid = oid.to_string();
        return match *req.method() {
            axum::http::Method::GET => lfs_download_handler(State(state), AxumPath(oid), req).await,
            axum::http::Method::PUT => lfs_upload_handler(State(state), AxumPath(oid), req).await,
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
    }
    // Extract bearer token from Authorization header
    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());

    let token = match auth_header {
        Some(h) if h.starts_with("Bearer ") => &h[7..],
        _ => return StatusCode::UNAUTHORIZED.into_response(),
    };

    // Look up pod info
    let info = match state.get_pod_info(token) {
        Ok(Some(info)) => info,
        Ok(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(error) => {
            warn!("Failed to load pod information: {error:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let daemon_socket = match crate::daemon::socket_path() {
        Ok(path) => path,
        Err(error) => {
            warn!("Failed to resolve daemon socket for Git hooks: {error:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // Resolve the git directory for this request.  The URL path
    // determines whether this targets the main repo or a submodule:
    //   /rumpelpod.git/...                          -> main repo
    //   /submodules/<displaypath>/rumpelpod.git/... -> submodule
    let delivery = !info.source_access;
    if delivery
        && !(req.uri().path().ends_with("/git-receive-pack")
            || (req.uri().path().ends_with("/info/refs")
                && req.uri().query() == Some("service=git-receive-pack")))
    {
        return (
            StatusCode::FORBIDDEN,
            "This checkout only receives pod branches.",
        )
            .into_response();
    }
    let normalized_path = req.uri().path().replace("/delivery/", "/");
    let uri_path = normalized_path.as_str();
    let Some(served_git_dir) = resolve_git_dir_for_request(uri_path, &info) else {
        return (
            StatusCode::NOT_FOUND,
            "repository or submodule is not registered in this checkout",
        )
            .into_response();
    };

    // Different worktrees can share refs while having different HEADs.
    let head_ref = crate::pod_metadata::host_head_ref(token);
    let host_head_dir = served_git_dir.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let dir = host_head_dir.to_string_lossy().to_string();
        let _ = std::process::Command::new("git")
            .args(["--git-dir", &dir, "update-ref", &head_ref, "HEAD"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    })
    .await;

    // Configure CGI service for this specific pod.
    // http.receivepack is passed via env vars so we do not need to
    // modify the host repo's git config.
    //
    // git-http-backend uses GIT_PROJECT_ROOT + the first URL path
    // component to locate the repo.  We set the project root to the
    // PARENT of the served git dir and rewrite the URL to use the
    // git dir's basename (typically ".git" or "modules/<name>").
    let project_root = served_git_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/"));
    let git_dir_name = served_git_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| ".git".to_string());

    let new_path = rewrite_url_path(uri_path, &git_dir_name);
    let (mut parts, body) = req.into_parts();
    // Preserve the query string when rewriting the URI.
    let new_uri_str = match parts.uri.query() {
        Some(q) => format!("{new_path}?{q}"),
        None => new_path,
    };
    if let Ok(new_uri) = new_uri_str.parse::<axum::http::Uri>() {
        parts.uri = new_uri;
    }
    let req = Request::from_parts(parts, body);

    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            warn!("Cannot locate Git backend wrapper: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let cgi_config = CgiConfig::new(executable.to_string_lossy())
        .args(vec!["git-hook".into(), "host-backend".into()])
        .env("RUMPELPOD_GIT_BACKEND", git_http_backend_path())
        .env("RUMPELPOD_REF_REPO", info.repo_path.to_string_lossy())
        .env(
            "RUMPELPOD_REF_INSTANCE",
            info.instance.as_deref().unwrap_or(""),
        )
        .env("GIT_PROJECT_ROOT", project_root.to_string_lossy())
        .env("GIT_HTTP_EXPORT_ALL", "")
        .env(POD_NAME_ENV, &info.pod_name)
        .env(
            crate::daemon::SOCKET_PATH_ENV,
            daemon_socket.to_string_lossy(),
        )
        .env("GIT_CONFIG_COUNT", if delivery { "4" } else { "1" })
        .env("GIT_CONFIG_KEY_0", "http.receivepack")
        .env("GIT_CONFIG_VALUE_0", "true")
        .env("GIT_CONFIG_KEY_1", "receive.hideRefs")
        .env("GIT_CONFIG_VALUE_1", "refs/")
        .env("GIT_CONFIG_KEY_2", "receive.hideRefs")
        .env("GIT_CONFIG_VALUE_2", "!refs/rumpelpod/")
        .env("GIT_CONFIG_KEY_3", "transfer.hideRefs")
        .env("GIT_CONFIG_VALUE_3", "HEAD")
        .script_name("");

    let mut cgi_service = CgiService::with_config(cgi_config);

    // Call the CGI service
    match cgi_service.call(req).await {
        Ok(response) => response.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

// -- URL routing helpers ------------------------------------------------------

/// A missing submodule must never redirect a pod's writes into the root repo.
fn resolve_git_dir_for_request(uri_path: &str, info: &PodInfo) -> Option<PathBuf> {
    if uri_path == "/rumpelpod.git" || uri_path.starts_with("/rumpelpod.git/") {
        return Some(info.git_dir.clone());
    }
    let rest = uri_path.strip_prefix("/submodules/")?;
    let (displaypath, _) = rest.split_once("/rumpelpod.git")?;
    info.submodule_git_dirs
        .iter()
        .find(|(path, _)| path == displaypath)
        .map(|(_, directory)| directory.clone())
}

/// Rewrite the URL path so git-http-backend finds the repo.
///
/// Replaces the repo-name portion of the path (e.g. `repo.git` or
/// `submodules/foo/rumpelpod.git`) with the actual git dir basename so
/// that `GIT_PROJECT_ROOT/<basename>` resolves to the correct directory.
fn rewrite_url_path(uri_path: &str, git_dir_name: &str) -> String {
    // Find where the git service path starts (after the repo name).
    let service_start = uri_path
        .find("/info/")
        .or_else(|| uri_path.find("/git-"))
        .or_else(|| uri_path.find("/HEAD"))
        .or_else(|| uri_path.find("/objects/"));

    match service_start {
        Some(pos) => format!("/{git_dir_name}{}", &uri_path[pos..]),
        None => format!("/{git_dir_name}"),
    }
}

// -- SSH agent relay ----------------------------------------------------------

/// WebSocket endpoint that bridges to the host-side ssh-agent Unix socket.
///
/// The container-serve process inside the pod connects here (through the
/// existing tunnel) when an SSH client connects to SSH_AUTH_SOCK.  Bytes
/// are piped bidirectionally between the WebSocket and the agent socket.
async fn ssh_agent_handler(
    ws: axum::extract::ws::WebSocketUpgrade,
    State(state): State<SharedGitServerState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());
    let token = match auth {
        Some(h) if h.starts_with("Bearer ") => &h[7..],
        _ => return StatusCode::UNAUTHORIZED.into_response(),
    };
    let info = match state.get_pod_info(token) {
        Ok(Some(info)) => info,
        Ok(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(error) => {
            warn!("Failed to load pod information: {error:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let ssh_agent = match load_json_config(&info.repo_path) {
        Ok(config) => match config.ssh_agent.ambient {
            true => SshAgentBackend::Ambient,
            false => {
                let pod_name = crate::daemon::protocol::PodName(info.pod_name);
                let agent_sock =
                    crate::daemon::ssh_agent_dir(&info.repo_path, &pod_name).join("agent.sock");
                SshAgentBackend::Managed(agent_sock)
            }
        },
        Err(error) => {
            warn!("Failed to load SSH agent configuration: {error:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let ambient_ssh_agents = state.ambient_ssh_agents;
    ws.on_upgrade(move |socket| async move {
        match ssh_agent {
            SshAgentBackend::Managed(agent_sock) => {
                match tokio::net::UnixStream::connect(&agent_sock).await {
                    Ok(agent) => ssh_agent_bridge(socket, agent).await,
                    Err(error) => {
                        let path = agent_sock.display();
                        warn!("ssh-agent relay: cannot connect to {path}: {error}");
                        close_ssh_agent_websocket(socket).await;
                    }
                }
            }
            SshAgentBackend::Ambient => {
                if let Some(agent) = ambient_ssh_agents
                    .connect_latest_live(&info.repo_path)
                    .await
                {
                    ssh_agent_bridge(socket, agent).await;
                } else {
                    close_ssh_agent_websocket(socket).await;
                }
            }
        }
    })
}

async fn ssh_agent_bridge(mut ws: WebSocket, agent: tokio::net::UnixStream) {
    let (mut agent_read, mut agent_write) = tokio::io::split(agent);

    // Read from the agent socket in a background task and feed a channel,
    // because we cannot split axum's WebSocket into independent read/write
    // halves.
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let agent_reader = tokio::spawn(async move {
        let mut buf = vec![0u8; 16384];
        loop {
            let n = match agent_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if agent_tx.send(buf[..n].to_vec()).await.is_err() {
                break;
            }
        }
    });

    loop {
        tokio::select! {
            ws_msg = ws.recv() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data)))
                        if agent_write.write_all(&data).await.is_err() =>
                    {
                        break;
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
            agent_data = agent_rx.recv() => {
                match agent_data {
                    Some(data) => {
                        if ws.send(Message::Binary(data.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    agent_reader.abort();
    if let Err(e) = ws.send(Message::Close(None)).await {
        warn!("ssh-agent relay: failed to send close frame: {e}");
    }
}

async fn close_ssh_agent_websocket(mut ws: WebSocket) {
    if let Err(error) = ws.send(Message::Close(None)).await {
        warn!("ssh-agent relay: failed to send close frame: {error}");
    }
}
