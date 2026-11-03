// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

pub(crate) mod checkouts;
mod compatibility;
mod connections;
mod creation;
pub mod db;
pub mod host_connection;
mod inventory;
pub mod pod_connection;
pub mod protocol;
pub mod reconnect;
mod recreate_checkpoint;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::image::OutputLine;
use crate::CommandExt;

use anyhow::{Context, Result};
use git2::Repository;
use listenfd::ListenFd;
use log::error;
use rusqlite::Connection;
use tokio::net::UnixListener;

use sha2::{Digest, Sha256};

use crate::async_runtime::block_on;
use crate::config::{load_json_config, ContainerEngine, Host};
use crate::devcontainer::{
    self, check_no_unresolved_mount_vars, resolve_devcontainer_vars, BuildOptions, DevContainer,
    GpuRequirement, HostRequirements, MountType, Port, PortAttributes,
};
use crate::executor::PodBackendInfo;
use crate::gateway;
use crate::git_http_server::{AmbientSshAgents, GitHttpServer, SharedGitServerState};
use connections::Connections;
use pod_connection::{PodConnection, PodConnectionStatus, PodEndpoint};
use protocol::{
    AddForwardedPortRequest, ClaudeConnection, ClientContext, ConnectPodRequest, ContainerId,
    Daemon, DaemonEvent, EnsureClaudeConfigRequest, EnsurePiConfigRequest, ForkPodRequest, Image,
    LaunchResult, PodInfo, PodLaunchParams, PodListMode, PodName, PodStatus, PortInfo,
    PreparedPodConnection,
};
use recreate_checkpoint::RecreateCheckpoint;

use crate::pod::types::{ClaudeState, CodexState, GitSetupParams};
use crate::pod::PodClient;

/// Environment variable to override the daemon socket path for testing.
pub const SOCKET_PATH_ENV: &str = "RUMPELPOD_DAEMON_SOCKET";

/// Returns the local Docker socket path.
/// Checks DOCKER_HOST first, then probes standard socket locations.
pub fn default_docker_socket() -> PathBuf {
    if let Ok(host) = std::env::var("DOCKER_HOST") {
        if let Some(path) = host.strip_prefix("unix://") {
            return PathBuf::from(path);
        }
    }
    let mut candidates = vec![PathBuf::from("/var/run/docker.sock")];
    if let Some(home) = dirs::home_dir() {
        // Docker Desktop (macOS 4.13+)
        candidates.push(home.join(".docker/run/docker.sock"));
        // Colima
        candidates.push(home.join(".colima/default/docker.sock"));
        // Rancher Desktop
        candidates.push(home.join(".rd/docker.sock"));
    }
    candidates
        .into_iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("/var/run/docker.sock"))
}

fn initialize_docker_socket(host: &Host) -> Option<PathBuf> {
    match host {
        Host::Localhost {
            engine: ContainerEngine::Docker,
        } => Some(default_docker_socket()),
        Host::Localhost {
            engine: ContainerEngine::Podman,
        }
        | Host::Ssh {
            engine: ContainerEngine::Docker | ContainerEngine::Podman,
            ..
        }
        | Host::Kubernetes { .. } => None,
        Host::Localhost {
            engine: ContainerEngine::Auto,
        }
        | Host::Ssh {
            engine: ContainerEngine::Auto,
            ..
        } => panic!("container engine auto remained after resolve"),
    }
}

/// Build a `BuildOutputFn` that forwards every line to `tx`.
///
/// `BuildOutputFn` is a one-shot boxed closure (consumed by the
/// single build it drives), so callers that run multiple builds
/// through the same progress channel need a fresh callback per step.
fn make_build_output(
    tx: &std::sync::mpsc::Sender<crate::image::OutputLine>,
) -> Option<crate::image::BuildOutputFn> {
    let tx = tx.clone();
    Some(Box::new(move |line: crate::image::OutputLine| {
        let line = match line {
            crate::image::OutputLine::Stdout(s) | crate::image::OutputLine::Stderr(s) => {
                crate::image::OutputLine::Stderr(s)
            }
        };
        // Send failure means the client disconnected mid-build.
        // The caller notices when the progress iterator drains.
        if tx.send(line).is_err() {
            log::debug!("build output channel closed");
        }
    }) as crate::image::BuildOutputFn)
}

/// Sorted list of the resolved `containerEnv` key names (after
/// `--env-file` resolution).  Baked into the prepared image as
/// `/opt/rumpelpod/container-env-keys` so the pod server can scope
/// `/container-env` to keys the daemon actually set.
fn container_env_keys_sorted(dc: &DevContainer) -> Vec<String> {
    let mut keys: Vec<String> = dc
        .container_env
        .as_ref()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

/// Preflight check that `image` is present on the docker host.
/// Forks fail fast here rather than fall back to a rebuild: the user
/// explicitly opted into "reuse the source's exact image".  The
/// kubernetes path of `image_present` trivially returns true (the
/// cluster's image inventory is not globally visible to the client),
/// so this check is effectively docker-only.
async fn preflight_image_present_async(
    executor: &crate::executor::Executor,
    image: &str,
) -> Result<()> {
    if executor.image_present_async(image).await? {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "image '{image}' is not present on the docker host.\n\
             Recreate the source pod first if you want to fork from it."
        ))
    }
}

/// Build a `GitSetupParams` for a fresh pod: one branch named after
/// the pod, based on `host/HEAD`, optionally tracking `host/<host_branch>`.
/// Forks build their own params with multiple branches and an
/// `extra_host_fetch` refspec.
fn fresh_pod_git_setup(
    pod_name: &str,
    host_branch: Option<&str>,
    git_identity: Option<crate::git::GitIdentity>,
    remotes: Vec<crate::git::GitRemote>,
    description_file: Option<String>,
) -> GitSetupParams {
    GitSetupParams {
        branches: vec![crate::pod::git_setup::GitSetupBranch {
            name: pod_name.to_string(),
            base: "host/HEAD".to_string(),
            upstream: host_branch.map(|b| format!("host/{b}")),
        }],
        primary: pod_name.to_string(),
        extra_host_fetch: Vec::new(),
        git_identity,
        remotes,
        description_file,
    }
}

/// Inverse of `serialize_local_env`: parses the JSON array of
/// "KEY=VALUE" strings stored at pod creation back into a HashMap.
fn deserialize_local_env(json: &str) -> Result<HashMap<String, String>> {
    let entries: Vec<String> =
        serde_json::from_str(json).context("parsing local_env from source pod row")?;
    let mut map = HashMap::new();
    for entry in entries {
        if let Some((k, v)) = entry.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    Ok(map)
}

/// Translate a source-pod branch's upstream for use on the fork.
///
/// Rules:
/// - `host/<x>` is preserved.
/// - `rumpelpod/<S>` (the source's primary shortcut) becomes
///   `rumpelpod/<N>`; same with `@<branch>` suffix.
/// - `rumpelpod/<other>` (any other pod's branch) is preserved.
/// - A local upstream named `<S>` (the source's primary, by name)
///   becomes local `<N>`.
/// - A local upstream that names another branch in the same pod is
///   preserved iff that branch is also being copied.  Otherwise dropped.
/// - `None` stays `None`.
fn rewrite_upstream(
    upstream: Option<&str>,
    source: &str,
    new_name: &str,
    branch_set: &std::collections::HashSet<String>,
) -> Option<String> {
    let upstream = upstream?;
    if let Some(rest) = upstream.strip_prefix("host/") {
        let _ = rest;
        return Some(upstream.to_string());
    }
    if let Some(rest) = upstream.strip_prefix("rumpelpod/") {
        // "rumpelpod/<pod>" or "rumpelpod/<branch>@<pod>"
        let (pod, branch) = match rest.rsplit_once('@') {
            Some((br, pd)) => (pd, Some(br)),
            None => (rest, None),
        };
        if pod == source {
            return Some(match branch {
                Some(b) => format!("rumpelpod/{b}@{new_name}"),
                None => format!("rumpelpod/{new_name}"),
            });
        }
        return Some(upstream.to_string());
    }
    // Local upstream: a bare branch name with no remote prefix.
    if upstream == source {
        return Some(new_name.to_string());
    }
    if branch_set.contains(upstream) {
        return Some(upstream.to_string());
    }
    eprintln!(
        "fork: dropping upstream '{upstream}' (refers to a local branch \
         that is not being copied)"
    );
    None
}

/// Agents whose home-relative state is transferred between pods.
/// Mirrors the registry in `pod::server::agent_paths`; kept here as a
/// flat list because recreate / fork iterate over it.
pub(crate) const AGENT_NAMES: &[&str] = &["claude", "codex", "grok", "pi"];

#[derive(Clone, Copy, Debug, Default)]
struct CopiedAgentConfigs {
    // TODO: Move codex, grok, and pi config-copy idempotence onto the
    // same database-backed model as Claude. Keeping this split across
    // harnesses makes fork/recreate behavior depend on agent-specific
    // copy semantics instead of one shared policy.
    claude: bool,
}

fn copied_agent_configs(conn: &Connection, pod_id: db::PodId) -> Result<CopiedAgentConfigs> {
    Ok(CopiedAgentConfigs {
        claude: db::has_claude_config_copied(conn, pod_id)?,
    })
}

fn mark_restored_agent_configs(
    conn: &Connection,
    pod_id: db::PodId,
    copied: CopiedAgentConfigs,
    restored_agent_names: &[&'static str],
) -> Result<()> {
    if copied.claude && restored_agent_names.contains(&"claude") {
        db::mark_claude_config_copied(conn, pod_id)?;
    }
    Ok(())
}

/// Buffer the tar body from GET /agent-files/<agent> into memory.
/// Returns None if the agent has no state to transfer.  Used by
/// recreate (the old pod is deleted before the new one exists, so
/// streaming is impossible) and by `rumpel fork` (the new pod does
/// not yet exist when we read from the source).
///
/// The body is whatever the transport layer hands us -- typically
/// already-decompressed plain tar -- so we just read it through.
/// The subsequent put_agent_files call applies its own gzip on the
/// upload side.
async fn snapshot_agent_files(pod: &PodClient, agent: &str) -> Result<Option<Vec<u8>>> {
    match pod.get_agent_files_async(agent).await? {
        Some(response) => Ok(Some(
            response
                .bytes()
                .await
                .context("reading agent-files body")?
                .to_vec(),
        )),
        None => Ok(None),
    }
}

/// Serialize the --local-env vars as a JSON array of "KEY=VALUE" strings.
///
/// HashMap iteration order is unstable, so sort to keep DB rows
/// reproducible (a fork that inherits this string compares cleanly).
fn serialize_local_env(local_env: &HashMap<String, String>) -> String {
    let mut entries: Vec<String> = local_env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    entries.sort();
    serde_json::to_string(&entries).expect("Vec<String> is serializable")
}

/// Get the daemon socket path.
/// Uses $RUMPELPOD_DAEMON_SOCKET if set, then $XDG_RUNTIME_DIR/rumpelpod.sock,
/// then /tmp/rumpelpod-<uid>/rumpelpod.sock as fallback.
pub fn socket_path() -> Result<PathBuf> {
    if let Ok(path) = std::env::var(SOCKET_PATH_ENV) {
        return Ok(PathBuf::from(path));
    }

    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/tmp/rumpelpod-{uid}"))
        });
    Ok(runtime_dir.join("rumpelpod.sock"))
}

/// Compute the local-machine directory for a pod's ssh-agent socket.
///
/// Uses the same runtime directory logic as `socket_path()`, placing agent
/// sockets under `<runtime_dir>/rumpelpod/agents/<hash>/`.  The directory
/// name is a short hash to stay within the Unix socket path length limit
/// (108 bytes on Linux).
pub fn ssh_agent_dir(repo_path: &Path, pod_name: &PodName) -> PathBuf {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/tmp/rumpelpod-{uid}"))
        });

    let mut hasher = Sha256::new();
    hasher.update(repo_path.as_os_str().as_encoded_bytes());
    hasher.update(pod_name.0.as_bytes());
    let hash = hex::encode(hasher.finalize());
    let hash_prefix = &hash[..12];

    runtime_dir.join("rumpelpod/agents").join(hash_prefix)
}

pub struct DaemonServer {
    /// Upgrade path for `&self` methods that spawn work.  The daemon
    /// lives in an `Arc`; it is not `Clone`.
    this: Weak<DaemonServer>,
    /// SQLite connection for pod metadata.
    db: Arc<Mutex<Connection>>,
    /// Port the localhost git HTTP server is listening on (tunnel target).
    localhost_server_port: u16,
    /// Host and pod connection tables, plus the loops that use both.
    connections: Connections,
    /// Screen-style PTY sessions managed by the daemon (currently only
    /// codex).  Sessions are keyed by name (repo path plus pod name) and
    /// outlive any single client connection so the user can detach
    /// (Ctrl-a d) and reattach to the same TUI process.
    pty_sessions: crate::pty_session::PtySessions,
    /// Backend container ids served by plain `list` (no --sync).
    container_ids: Mutex<ContainerIdCache>,
    /// Invalidation stream consumed by editor integrations.
    events_tx: tokio::sync::broadcast::Sender<DaemonEvent>,
    /// Serializes lifecycle decisions for each logical pod.
    lifecycle_locks: PodLifecycleLocks,
    /// Keep ambient agent selection independent between checkout bindings.
    ambient_ssh_agents: AmbientSshAgents,
}

pub(crate) struct ExecConnection {
    pub client: reqwest::Client,
    pub endpoint: pod_connection::PodEndpoint,
    pub http_version: reqwest::Version,
}

impl DaemonServer {
    pub(crate) fn exec_connection(
        &self,
        request: &ConnectPodRequest,
    ) -> Result<Option<ExecConnection>> {
        self.remember_client_context(&request.repo_path, &request.client_context);
        let record = {
            let conn = self.db.lock().unwrap();
            let Some(record) = db::get_pod(&conn, &request.repo_path, &request.pod_name)? else {
                return Ok(None);
            };
            record
        };
        self.validate_pod_scope(
            &record,
            &request.repo_path,
            request.client_context.host.clone(),
        )?;
        let name = &request.pod_name;
        match record.status {
            db::PodStatus::Ready => {}
            db::PodStatus::Initializing
            | db::PodStatus::Error
            | db::PodStatus::Stopping
            | db::PodStatus::Deleting
            | db::PodStatus::DeleteFailed => return Ok(None),
        }
        let Some(connection) = self.connections.pod(&request.repo_path, name) else {
            return Ok(None);
        };
        match connection.status() {
            PodConnectionStatus::Connected => {}
            PodConnectionStatus::Connecting
            | PodConnectionStatus::HostDisconnected
            | PodConnectionStatus::PodDisconnected
            | PodConnectionStatus::Stopped => return Ok(None),
        }
        let Some(endpoint) = connection.endpoint() else {
            return Ok(None);
        };
        if endpoint.token != record.token {
            return Ok(None);
        }
        Ok(Some(ExecConnection {
            client: connection.http_client.clone(),
            endpoint,
            http_version: connection.event_http_version()?,
        }))
    }

    fn prepared_connection(
        &self,
        request: ConnectPodRequest,
        require_claude_config: bool,
    ) -> Result<Option<PreparedPodConnection>> {
        self.remember_client_context(&request.repo_path, &request.client_context);
        let record = {
            let conn = self.db.lock().unwrap();
            let Some(record) = db::get_pod(&conn, &request.repo_path, &request.pod_name)? else {
                return Ok(None);
            };
            match record.status {
                db::PodStatus::Ready => {}
                db::PodStatus::Initializing
                | db::PodStatus::Error
                | db::PodStatus::Stopping
                | db::PodStatus::Deleting
                | db::PodStatus::DeleteFailed => return Ok(None),
            }
            if require_claude_config && !db::has_claude_config_copied(&conn, record.id)? {
                return Ok(None);
            }
            record
        };
        self.validate_pod_scope(
            &record,
            &request.repo_path,
            request.client_context.host.clone(),
        )?;
        let Some(connection) = self.connections.pod(&request.repo_path, &request.pod_name) else {
            return Ok(None);
        };
        // Only the readiness greeting confirms that pod setup finished.
        match connection.status() {
            PodConnectionStatus::Connected => {}
            PodConnectionStatus::Connecting
            | PodConnectionStatus::HostDisconnected
            | PodConnectionStatus::PodDisconnected
            | PodConnectionStatus::Stopped => return Ok(None),
        }
        let Some((endpoint, container_id)) = connection.exec_endpoint() else {
            return Ok(None);
        };

        // Recreating a pod can replace its connection after the database read.
        if endpoint.token != record.token {
            return Ok(None);
        }

        // Host configuration edits must not change a running pod's workspace.
        let devcontainer = compatibility::parse_devcontainer(&record)?;
        let host = connection.host();
        connection.request_connection();
        Ok(Some(PreparedPodConnection {
            container_id: ContainerId(container_id),
            docker_socket: initialize_docker_socket(&host),
            host,
            container_url: endpoint.url,
            container_token: endpoint.token,
            container_repo_path: devcontainer.container_repo_path(&request.repo_path),
        }))
    }

    fn handle(&self) -> Arc<Self> {
        self.this
            .upgrade()
            .expect("DaemonServer is always stored in an Arc")
    }

    pub(crate) fn remember_client_context(&self, repo_path: &Path, client_context: &ClientContext) {
        if let Some(socket_path) = client_context.ssh_auth_sock.as_ref() {
            self.ambient_ssh_agents
                .remember(repo_path, socket_path.clone());
        }
    }
}

/// Cache of backend container ids, keyed by (repo path, pod name).
///
/// Docker assigns container ids at creation and nothing persists
/// them, so after a daemon restart they can only be recovered by
/// querying the backend.  The cache is filled at launch and by the
/// per-host queries in `list_pods`, and entries are dropped when the
/// daemon deletes the container.  `warmed_hosts` records (repo path,
/// host json) pairs that have been reconciled against a successful
/// backend query once this daemon lifetime, so pods whose containers
/// are gone show no id instead of triggering a backend query on
/// every list.
#[derive(Default)]
struct ContainerIdCache {
    ids: HashMap<(PathBuf, String), String>,
    warmed_hosts: HashSet<(PathBuf, String)>,
}

#[derive(Default)]
struct PodLifecycleLocks {
    locks: Mutex<HashMap<PodLifecycleKey, Weak<PodLifecycleLock>>>,
}

type PodLifecycleKey = (PathBuf, String);

#[derive(Default)]
struct PodLifecycleLock {
    state: Mutex<PodLifecycleState>,
    lease: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct PodLifecycleState {
    generation: u64,
    deleting: usize,
    next_task: u64,
    tasks: HashMap<u64, StartupTask>,
    owner: Option<u64>,
    host: String,
}

struct StartupTask {
    operation: crate::control::Operation,
    abort: tokio::task::AbortHandle,
    done: tokio::sync::watch::Receiver<bool>,
}

// This is captured before the first poll, so even an unpolled aborted task
// releases its registration. The task's local resources drop before it.
struct StartupCompletion {
    lock: Arc<PodLifecycleLock>,
    id: u64,
    done: tokio::sync::watch::Sender<bool>,
}

impl Drop for StartupCompletion {
    fn drop(&mut self) {
        let mut state = self.lock.state.lock().unwrap();
        if let Some(task) = state.tasks.remove(&self.id) {
            log::debug!(
                "pod lifecycle operation finished or cancelled: {}",
                task.operation.describe()
            );
        }
        if state.owner == Some(self.id) {
            state.owner = None;
        }
        self.done.send_replace(true);
    }
}

// Failed startup must release its connection resources. Existing sessions
// survive reconnect failure, but recreate can remove their backing pod.
struct StartupResources {
    connections: Connections,
    db: Arc<Mutex<Connection>>,
    repo_path: PathBuf,
    pod_name: String,
    retain: bool,
}

impl Drop for StartupResources {
    fn drop(&mut self) {
        let retain = self.retain && {
            let conn = self.db.lock().unwrap();
            match db::get_pod(&conn, &self.repo_path, &self.pod_name) {
                Ok(record) => record.is_some(),
                Err(error) => {
                    error!("checking startup resources before cleanup: {error:#}");
                    true
                }
            }
        };
        if !retain {
            self.connections.remove_pod(&self.repo_path, &self.pod_name);
        }
    }
}

struct PodLifecycleRequest {
    lifecycle_lock: Arc<PodLifecycleLock>,
    generation: u64,
}

struct PodLifecycleGuard {
    _lease: tokio::sync::OwnedMutexGuard<()>,
    lifecycle_lock: Arc<PodLifecycleLock>,
    deleting: bool,
}

impl PodLifecycleLock {
    fn describe_owner(&self) -> String {
        let state = self.state.lock().unwrap();
        state
            .owner
            .and_then(|id| state.tasks.get(&id))
            .map(|task| task.operation.describe())
            .unwrap_or_else(|| "another lifecycle operation".to_string())
    }

    fn queue(self: &Arc<Self>) -> Result<PodLifecycleRequest> {
        let state = self.state.lock().unwrap();
        if state.deleting != 0 {
            return Err(anyhow::anyhow!("pod operation cancelled by delete"));
        }
        Ok(PodLifecycleRequest {
            lifecycle_lock: self.clone(),
            generation: state.generation,
        })
    }

    fn spawn<T: Send + 'static>(
        self: &Arc<Self>,
        host: String,
        name: &'static str,
        pod_name: String,
        progress: Option<std::sync::mpsc::Sender<OutputLine>>,
        future: impl std::future::Future<Output = Result<T>> + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<Result<T>>> {
        let mut state = self.state.lock().unwrap();
        if state.deleting != 0 {
            return Err(anyhow::anyhow!("pod operation cancelled by delete"));
        }
        let id = state.next_task;
        state.next_task += 1;
        state.host = host;
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let completion = StartupCompletion {
            lock: self.clone(),
            id,
            done: done_tx,
        };
        let lease = self.lease.clone();
        let lock = self.clone();
        let operation = crate::control::Operation::new(format!("{name} pod '{pod_name}'"));
        let task_operation = operation.clone();
        let handle = crate::async_runtime::RUNTIME.spawn(async move {
            let _completion = completion;
            let _lease = match lease.clone().try_lock_owned() {
                Ok(lease) => lease,
                Err(_) => {
                    let owner = lock.describe_owner();
                    let message = format!("waiting for another operation on this pod... ({owner})");
                    log::info!("{message}");
                    if let Some(progress) = progress {
                        if progress.send(OutputLine::Stderr(message)).is_err() {
                            log::debug!(
                                "startup client disconnected while waiting for the lifecycle lock"
                            );
                        }
                    }
                    crate::control::bounded("waiting for pod lifecycle lock", async {
                        Ok(lease.lock_owned().await)
                    }).await.with_context(|| format!("pod is busy ({}); the existing operation is still running; retry later", lock.describe_owner()))?
                }
            };
            lock.state.lock().unwrap().owner = Some(id);
            let result = task_operation.scope(future).await;
            if result.is_err() {
                log::warn!(
                    "pod lifecycle operation failed: {}",
                    task_operation.describe()
                );
            }
            result
        });
        state.tasks.insert(
            id,
            StartupTask {
                operation,
                abort: handle.abort_handle(),
                done: done_rx,
            },
        );
        Ok(handle)
    }

    fn acquire_for_delete(self: &Arc<Self>) -> PodLifecycleGuard {
        let tasks = {
            let mut state = self.state.lock().unwrap();
            state.deleting += 1;
            state.generation += 1;
            state
                .tasks
                .drain()
                .map(|(_, task)| task)
                .collect::<Vec<_>>()
        };
        for task in &tasks {
            log::info!(
                "cancelling pod lifecycle operation for deletion: {}",
                task.operation.describe()
            );
            task.abort.abort();
        }
        let lease = block_on(async {
            for mut task in tasks {
                while !*task.done.borrow_and_update() {
                    task.done
                        .changed()
                        .await
                        .expect("startup completion disappeared without signalling");
                }
            }
            self.lease.clone().lock_owned().await
        });
        PodLifecycleGuard {
            _lease: lease,
            lifecycle_lock: self.clone(),
            deleting: true,
        }
    }
}

impl PodLifecycleRequest {
    fn acquire(self, on_wait: impl FnOnce()) -> Result<PodLifecycleGuard> {
        let lease = match self.lifecycle_lock.lease.clone().try_lock_owned() {
            Ok(lease) => lease,
            Err(_) => {
                on_wait();
                block_on(crate::control::bounded(
                    "waiting for pod lifecycle lock",
                    async { Ok(self.lifecycle_lock.lease.clone().lock_owned().await) },
                ))?
            }
        };
        let state = self.lifecycle_lock.state.lock().unwrap();
        if state.generation != self.generation || state.deleting != 0 {
            return Err(anyhow::anyhow!("pod operation cancelled by delete"));
        }
        Ok(PodLifecycleGuard {
            _lease: lease,
            lifecycle_lock: self.lifecycle_lock.clone(),
            deleting: false,
        })
    }
}

impl Drop for PodLifecycleGuard {
    fn drop(&mut self) {
        if self.deleting {
            self.lifecycle_lock.state.lock().unwrap().deleting -= 1;
        }
    }
}

impl PodLifecycleLocks {
    fn for_pod(&self, repo_path: &Path, pod_name: &str) -> Arc<PodLifecycleLock> {
        let key = (repo_path.to_path_buf(), pod_name.to_string());
        let mut locks = self.locks.lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(PodLifecycleLock::default());
        locks.insert(key, Arc::downgrade(&lock));
        lock
    }
}

#[derive(Clone, Copy)]
enum InitializeMode {
    IfCreating,
    AlreadyRun,
}

#[derive(Clone, Copy)]
enum PodConnectionDisposition {
    Remove,
    Preserve,
}

#[derive(Clone, Copy)]
struct ReconnectOptions {
    repair_pod_server: bool,
    start_stopped: bool,
}

/// Sanitize a string for use as a container hostname (RFC 1123):
/// alphanumeric and hyphens only, max 63 chars, cannot start/end with hyphen.
fn sanitize_hostname(s: &str) -> String {
    let sanitized: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();

    let trimmed = sanitized.trim_matches('-');

    if trimmed.is_empty() {
        "pod".to_string()
    } else if trimmed.len() > 63 {
        trimmed[..63].trim_end_matches('-').to_string()
    } else {
        trimmed.to_string()
    }
}

/// Dockerfile used when a project has no devcontainer.json.
const DEFAULT_DOCKERFILE: &str = indoc::indoc! {"
    FROM debian:testing

    RUN apt-get update \
     && apt-get install -y --no-install-recommends \
            ca-certificates \
            curl \
            git \
            jq \
            less \
            openssh-client \
            sudo \
            unzip \
            vim \
            wget

    RUN useradd -m -s /bin/bash user \
     && echo 'user ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/user
    USER user
"};

/// Write the embedded default Dockerfile to a fresh tempdir and
/// populate `devcontainer.build` to point at it.  The returned
/// `TempDir` must outlive the subsequent `resolve_image` call --
/// `compute_image_tag` walks the context and `docker build` reads
/// from it.  The context *path* no longer participates in the image
/// tag, so tempdir churn does not burn the image cache.
fn stage_default_image(devcontainer: &mut DevContainer) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir().context("creating default image tempdir")?;
    let dockerfile = dir.path().join("Dockerfile");
    fs::write(&dockerfile, DEFAULT_DOCKERFILE)
        .with_context(|| format!("writing {}", dockerfile.display()))?;
    devcontainer.build = Some(BuildOptions {
        dockerfile: Some(dockerfile.to_string_lossy().to_string()),
        context: Some(dir.path().to_string_lossy().to_string()),
        ..Default::default()
    });
    Ok(dir)
}

/// Load devcontainer.json from `repo_path`, fully resolve all variables
/// using the client-provided `${localEnv:...}` map, normalize build
/// paths, inline `--env-file` runArgs, and fall back to a built-in
/// default image when the repo has no devcontainer.json.
///
/// The daemon does this itself so the client can send just the repo
/// path and a localEnv map over the wire.
///
/// Returns `used_default_image = true` when no image or build was
/// configured; the caller is responsible for emitting a user-visible
/// warning via the progress channel.
fn load_and_resolve_devcontainer(
    repo_path: &Path,
    devcontainer_path: Option<&Path>,
    pod_name: &str,
    local_env: &HashMap<String, String>,
) -> Result<(DevContainer, PathBuf, bool)> {
    let (mut devcontainer, devcontainer_dir) =
        DevContainer::find_and_load(repo_path, devcontainer_path)?
            .unwrap_or_else(|| (DevContainer::default(), repo_path.to_path_buf()));

    let used_default_image = devcontainer.docker_compose_file.is_none()
        && devcontainer.image.is_none()
        && !devcontainer.has_build();
    // The default-image fallback deliberately happens later in
    // `launch_pod_impl`, past the reentry check: a reconnect does
    // not need the embedded Dockerfile staged at all.
    if !used_default_image {
        devcontainer.resolve_build_paths(&devcontainer_dir);
    }

    devcontainer
        .resolve_env_files(repo_path)
        .context("resolving --env-file from runArgs")?;

    let devcontainer = resolve_devcontainer_vars(devcontainer, repo_path, pod_name, local_env);
    Ok((devcontainer, devcontainer_dir, used_default_image))
}

/// Format a single-line `hostRequirements: ...` summary for the progress
/// stream so the client can see what the config asked for and whether it
/// matters on the chosen backend.
fn host_requirements_message(
    requirements: &HostRequirements,
    docker_host: &Host,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(cpus) = requirements.cpus {
        parts.push(format!("cpus={cpus}"));
    }
    if let Some(ref memory) = requirements.memory {
        parts.push(format!("memory={memory}"));
    }
    if let Some(ref storage) = requirements.storage {
        parts.push(format!("storage={storage}"));
    }
    if let Some(ref gpu) = requirements.gpu {
        match gpu {
            GpuRequirement::Required(true) => parts.push("gpu=required".to_string()),
            GpuRequirement::Required(false) => {}
            GpuRequirement::Optional(s) => parts.push(format!("gpu={s}")),
            GpuRequirement::Detailed(details) => parts.push(format!("gpu={details:?}")),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join(", ");
    let note = match docker_host {
        Host::Localhost { .. } | Host::Ssh { .. } => {
            "advisory only on local/remote container hosts"
        }
        Host::Kubernetes { .. } => "mapped to pod resource requests on Kubernetes",
    };
    Some(format!("hostRequirements: {joined} ({note})"))
}

/// Verify that every file under each bind mount source is owned by the
/// current user.  The daemon will tar these directories and upload them
/// into the container via the pod server, which runs as a regular user
/// and cannot chown arbitrary files.
fn validate_bind_mount_ownership(devcontainer: &DevContainer) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let my_uid = nix::unistd::getuid().as_raw();
    for m in devcontainer.resolved_mounts()? {
        if m.mount_type != MountType::Bind {
            continue;
        }
        let source = match &m.source {
            Some(s) => PathBuf::from(s),
            None => continue,
        };
        if !source.exists() {
            let source = source.display();
            return Err(anyhow::anyhow!(
                "bind mount source '{source}' does not exist"
            ));
        }
        for entry in walkdir::WalkDir::new(&source) {
            let entry = entry.with_context(|| {
                let source = source.display();
                format!("walking bind mount source '{source}'")
            })?;
            let meta = entry.metadata().with_context(|| {
                let path = entry.path().display();
                format!("stat '{path}'")
            })?;
            if meta.uid() != my_uid {
                let path = entry.path().display();
                let owner = meta.uid();
                return Err(anyhow::anyhow!(
                    "bind mount source contains file '{path}' owned by uid {owner}, \
                     not the current user (uid {my_uid}). \
                     All files must be owned by the current user for remote bind mounts."
                ));
            }
        }
    }
    Ok(())
}

/// Clean up pod refs in a repo's git directory.
///
/// Removes all refs matching `refs/rumpelpod/*@<pod_name>` and the primary
/// shortcut `refs/rumpelpod/<pod_name>`.
fn cleanup_pod_refs_in_git_dir(git_dir: &Path, pod_name: &PodName) -> Result<()> {
    let pod = &pod_name.0;
    let git_dir_arg = git_dir.to_string_lossy();
    let pattern = format!("refs/rumpelpod/*@{pod}");
    let output = Command::new("git")
        .args([
            "--git-dir",
            &git_dir_arg,
            "for-each-ref",
            "--format=%(refname)",
            &pattern,
        ])
        .success()?;
    for reference in String::from_utf8(output)?.lines() {
        Command::new("git")
            .args(["--git-dir", &git_dir_arg, "update-ref", "-d", reference])
            .success()?;
    }
    Command::new("git")
        .args([
            "--git-dir",
            &git_dir_arg,
            "update-ref",
            "-d",
            &format!("refs/rumpelpod/{pod}"),
        ])
        .success()?;
    Ok(())
}

fn cleanup_pod_refs(repo_path: &Path, pod_name: &PodName) -> Result<()> {
    cleanup_pod_refs_in_git_dir(&gateway::resolve_git_dir(repo_path)?, pod_name)?;
    for sub in gateway::detect_submodules(repo_path) {
        let path = repo_path.join(&sub.displaypath);
        if path.join(".git").exists() {
            cleanup_pod_refs_in_git_dir(&gateway::resolve_git_dir(&path)?, pod_name)?;
        }
    }
    Ok(())
}

/// Parsed docker run arguments extracted from devcontainer.json `runArgs`.
///
/// These are mapped to the corresponding docker create flags when
/// creating the container.  Values we don't recognise are silently ignored
/// (they likely belong to newer Docker versions or are unsupported).
struct DockerRunArgs {
    runtime: Option<String>,
    network: Option<String>,
    dns: Vec<String>,
    devices: Vec<String>,
    cap_add: Vec<String>,
    security_opt: Vec<String>,
    labels: Vec<(String, String)>,
    privileged: bool,
    init: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RemoteUserIdUpdateDecision {
    Disabled,
    Enabled,
    Unsupported,
}

fn remote_user_id_update_decision(
    setting: Option<bool>,
    host: &Host,
    has_bind_mount: bool,
) -> RemoteUserIdUpdateDecision {
    let supported = cfg!(target_os = "linux") && matches!(host, Host::Localhost { .. });
    if !supported {
        return match setting {
            Some(true) => RemoteUserIdUpdateDecision::Unsupported,
            Some(false) | None => RemoteUserIdUpdateDecision::Disabled,
        };
    }

    match setting {
        Some(true) => RemoteUserIdUpdateDecision::Enabled,
        Some(false) => RemoteUserIdUpdateDecision::Disabled,
        None if has_bind_mount => RemoteUserIdUpdateDecision::Enabled,
        None => RemoteUserIdUpdateDecision::Disabled,
    }
}

/// Map devcontainer.json `runArgs` strings to docker create fields.
///
/// Handles `--key=value` and `--key value` forms for all recognised flags.
fn parse_run_args_for_docker(args: &[String]) -> DockerRunArgs {
    let mut result = DockerRunArgs {
        runtime: None,
        network: None,
        dns: Vec::new(),
        devices: Vec::new(),
        cap_add: Vec::new(),
        security_opt: Vec::new(),
        labels: Vec::new(),
        privileged: false,
        init: false,
    };

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = strip_flag(arg, "--runtime") {
            result.runtime = Some(val.to_string());
        } else if arg == "--runtime" {
            if let Some(val) = iter.next() {
                result.runtime = Some(val.to_string());
            }
        } else if let Some(val) = strip_flag(arg, "--network") {
            result.network = Some(val.to_string());
        } else if arg == "--network" {
            if let Some(val) = iter.next() {
                result.network = Some(val.to_string());
            }
        } else if let Some(val) = strip_flag(arg, "--dns") {
            result.dns.push(val.to_string());
        } else if arg == "--dns" {
            if let Some(val) = iter.next() {
                result.dns.push(val.to_string());
            }
        } else if let Some(val) = strip_flag(arg, "--device") {
            result.devices.push(val.to_string());
        } else if arg == "--device" {
            if let Some(val) = iter.next() {
                result.devices.push(val.to_string());
            }
        } else if let Some(val) = strip_flag(arg, "--cap-add") {
            result.cap_add.push(val.to_string());
        } else if arg == "--cap-add" {
            if let Some(val) = iter.next() {
                result.cap_add.push(val.to_string());
            }
        } else if let Some(val) = strip_flag(arg, "--security-opt") {
            result.security_opt.push(val.to_string());
        } else if arg == "--security-opt" {
            if let Some(val) = iter.next() {
                result.security_opt.push(val.to_string());
            }
        } else if let Some(val) = strip_flag(arg, "--label") {
            if let Some((k, v)) = val.split_once('=') {
                result.labels.push((k.to_string(), v.to_string()));
            }
        } else if arg == "--label" {
            if let Some(val) = iter.next() {
                if let Some((k, v)) = val.split_once('=') {
                    result.labels.push((k.to_string(), v.to_string()));
                }
            }
        } else if arg == "--privileged" {
            result.privileged = true;
        } else if arg == "--init" {
            result.init = true;
        }
    }

    result
}

/// Strip `--flag=` prefix and return the value, or None if the arg doesn't
/// start with `--flag=`.
fn strip_flag<'a>(arg: &'a str, flag: &str) -> Option<&'a str> {
    let prefix = format!("{flag}=");
    arg.strip_prefix(&prefix)
}

/// Merge an optional Vec from devcontainer.json first-class properties with
/// additional values parsed from runArgs.
fn merge_string_vecs(base: Option<&Vec<String>>, extra: &[String]) -> Option<Vec<String>> {
    let mut result: Vec<String> = base.cloned().unwrap_or_default();
    result.extend(extra.iter().cloned());
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

/// A bind mount source + container target pair, kept around so the daemon
/// can populate the mount after the container starts.
struct BindSource {
    /// Host-side path to the directory.
    source: PathBuf,
    /// Absolute path inside the container.
    target: String,
}

struct ForkSnapshot {
    patch: Option<Vec<u8>>,
    agents: Vec<(&'static str, Arc<[u8]>)>,
}

#[derive(Clone, Copy)]
enum CreationRestore<'a> {
    Recreate(&'a RecreateCheckpoint),
    Fork(&'a ForkSnapshot),
}

impl CreationRestore<'_> {
    async fn restore(
        &self,
        pod: &PodClient,
        executor: &crate::executor::Executor,
        container: &str,
        workspace: &Path,
    ) -> Result<Vec<&'static str>> {
        match self {
            Self::Recreate(checkpoint) => {
                checkpoint
                    .restore(pod, executor, container, workspace)
                    .await
            }
            Self::Fork(snapshot) => {
                for (agent, contents) in &snapshot.agents {
                    pod.put_agent_files_async(
                        agent,
                        std::io::Cursor::new(Arc::clone(contents)),
                        None,
                    )
                    .await
                    .with_context(|| format!("restoring {agent} state to fork"))?;
                }
                if let Some(patch) = &snapshot.patch {
                    pod.git_patch_apply_async(patch)
                        .await
                        .context("applying source changes to fork")?;
                }
                Ok(snapshot.agents.iter().map(|(agent, _)| *agent).collect())
            }
        }
    }
}

/// Inputs to `create_pod_container`, produced by either the fresh-pod
/// launch path or the fork-mode launch path.  Holds everything the
/// docker/k8s creation step needs after image resolution and gateway
/// setup are done.
struct ResolvedLaunch<'a> {
    restoration: Option<CreationRestore<'a>>,
    protocol: db::PodProtocol,
    pod_name: PodName,
    repo_path: PathBuf,
    docker_host: Host,
    devcontainer: DevContainer,
    raw_devcontainer_json: String,
    image: Image,
    image_built: bool,
    compose_model: Option<crate::compose::Model>,
    agent_service: Option<String>,
    compose_services: Vec<String>,
    git_setup: GitSetupParams,
    local_env_vars: HashMap<String, String>,
    client_env: HashMap<String, String>,
    /// Docker mount list with bind mounts on remote hosts already
    /// converted to volumes.  Unused by the k8s path, which
    /// builds its own mount spec.
    mounts: Vec<devcontainer::MountObject>,
    /// Host-side bind mount sources that get tar-uploaded into the
    /// container's volumes after startup.  Empty for local docker hosts.
    bind_sources: Vec<BindSource>,
    container_repo_path: PathBuf,
    executor: crate::executor::Executor,
    /// Unix socket for engine CLI invocations during the launch: the
    /// daemon-resolved socket for localhost Docker, the daemon's proxy
    /// socket for SSH Podman, `None` otherwise.  Only the localhost
    /// Docker value is forwarded to the client, which reuses it for
    /// interactive exec.
    docker_socket: Option<PathBuf>,
}

/// On remote hosts, convert bind mounts to volumes so the container
/// can be created without referencing the developer's filesystem.  Returns
/// the (possibly converted) mount list and the original bind source/target
/// pairs that still need to be uploaded.
fn split_bind_mounts(
    mounts: Vec<devcontainer::MountObject>,
    host: &Host,
    pod_name: &str,
    protocol: db::PodProtocol,
) -> (Vec<devcontainer::MountObject>, Vec<BindSource>) {
    if !host.is_remote() {
        return (mounts, Vec::new());
    }

    let mut converted = Vec::with_capacity(mounts.len());
    let mut bind_sources = Vec::new();

    for m in mounts {
        if m.mount_type != devcontainer::MountType::Bind {
            converted.push(m);
            continue;
        }

        let source_path = m.source.as_deref().unwrap_or("");
        bind_sources.push(BindSource {
            source: PathBuf::from(source_path),
            target: m.target.clone(),
        });

        let source = match protocol {
            // Reconstruct the saved mount names when managing an older pod.
            db::PodProtocol::Legacy => {
                let hash_input = format!("{pod_name}\0{}", m.target);
                let hash = Sha256::digest(hash_input.as_bytes());
                let short_hash = hex::encode(&hash[..6]);
                Some(format!("rumpelpod-bind-{short_hash}"))
            }
            // An upload belongs to this container, even if another client is
            // creating a pod with the same name or replacing this instance.
            db::PodProtocol::MultiClient => None,
        };

        converted.push(devcontainer::MountObject {
            mount_type: devcontainer::MountType::Volume,
            source,
            target: m.target,
            // Writable so we can copy data in; original read_only is not
            // preserved (documented limitation for now).
            read_only: None,
        });
    }

    (converted, bind_sources)
}

/// Build a single tar of all bind mount sources (entries at absolute
/// container paths) and stream it to the pod server in one request.
async fn upload_bind_mounts(pod: &PodClient, binds: &[BindSource]) -> Result<()> {
    if binds.is_empty() {
        return Ok(());
    }

    let binds_owned: Vec<(PathBuf, String)> = binds
        .iter()
        .map(|b| (b.source.clone(), b.target.clone()))
        .collect();

    pod.init_mounts_async(move |writer| {
        let mut archive = tar::Builder::new(writer);
        archive.follow_symlinks(true);
        for (source, target) in &binds_owned {
            // target is absolute, e.g. "/mnt/data".  Strip the leading
            // slash so tar entries are "mnt/data/...".
            let target_stripped = target.strip_prefix('/').unwrap_or(target);

            if source.is_dir() {
                for entry in walkdir::WalkDir::new(source) {
                    let entry = entry.with_context(|| {
                        let source = source.display();
                        format!("walking bind source '{source}'")
                    })?;
                    let rel = entry
                        .path()
                        .strip_prefix(source)
                        .expect("walkdir entry must be under source");
                    let tar_path = Path::new(target_stripped).join(rel);
                    let meta = entry.metadata().with_context(|| {
                        let path = entry.path().display();
                        format!("stat '{path}'")
                    })?;
                    if meta.is_dir() {
                        let mut header = tar::Header::new_gnu();
                        header.set_entry_type(tar::EntryType::Directory);
                        header.set_size(0);
                        header.set_mode(meta.permissions().mode());
                        header.set_cksum();
                        archive
                            .append_data(&mut header, &tar_path, std::io::empty())
                            .with_context(|| {
                                let tar_path = tar_path.display();
                                format!("adding directory '{tar_path}' to tar")
                            })?;
                    } else if meta.is_file() {
                        archive
                            .append_path_with_name(entry.path(), &tar_path)
                            .with_context(|| {
                                let tar_path = tar_path.display();
                                format!("adding file '{tar_path}' to tar")
                            })?;
                    }
                    // Skip symlinks, sockets, etc. for now.
                }
            } else {
                // Single file bind mount.
                let file_name = source
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let tar_path = Path::new(target_stripped).join(&file_name);
                archive
                    .append_path_with_name(source, &tar_path)
                    .with_context(|| {
                        let source = source.display();
                        format!("adding file '{source}' to tar")
                    })?;
            }
        }
        archive.finish().context("finalizing bind mount tar")?;
        Ok(())
    })
    .await
    .context("uploading bind mount data to container")?;

    Ok(())
}

/// Build a [`crate::executor::PodSpec`] for kubernetes from devcontainer
/// config.  Bind-mount sources surface through `bind_sources` so the
/// caller can upload the data once the pod is running.  Warnings for
/// k8s-incompatible devcontainer knobs are emitted via `progress_tx`.
#[allow(clippy::too_many_arguments)]
fn build_k8s_pod_spec(
    pod_name: &PodName,
    image: &str,
    repo_path: &Path,
    dc: &DevContainer,
    node_selector: Option<std::collections::BTreeMap<String, String>>,
    tolerations: Option<Vec<crate::config::KubernetesToleration>>,
    progress_tx: &std::sync::mpsc::Sender<OutputLine>,
    bind_sources: &mut Vec<BindSource>,
) -> Result<crate::executor::PodSpec> {
    use crate::executor::{DockerOnly, K8sOnly, Mount, PodSpec, Resources};

    let all_mounts = dc.resolved_mounts()?;
    check_no_unresolved_mount_vars(&all_mounts)?;
    let run_args = dc.run_args.as_deref().unwrap_or(&[]);
    let run_args_config = parse_run_args_for_docker(run_args);

    let spec_mounts: Vec<Mount> = all_mounts
        .iter()
        .map(|m| match m.mount_type {
            devcontainer::MountType::Volume => Mount {
                source: None,
                target: m.target.clone(),
                mount_type: crate::executor::MountType::Volume,
                read_only: m.read_only.unwrap_or(false),
            },
            devcontainer::MountType::Tmpfs => Mount {
                source: None,
                target: m.target.clone(),
                mount_type: crate::executor::MountType::Tmpfs,
                read_only: m.read_only.unwrap_or(false),
            },
            devcontainer::MountType::Bind => {
                bind_sources.push(BindSource {
                    source: PathBuf::from(m.source.as_deref().unwrap_or("")),
                    target: m.target.clone(),
                });
                // K8s has no analogue of docker bind mounts; fall back
                // to a disk-backed emptyDir that the daemon tars the
                // host data into after the pod starts.
                Mount {
                    source: None,
                    target: m.target.clone(),
                    mount_type: crate::executor::MountType::Bind,
                    read_only: false,
                }
            }
        })
        .collect();

    let privileged = dc.privileged == Some(true) || run_args_config.privileged;
    let cap_add =
        merge_string_vecs(dc.cap_add.as_ref(), &run_args_config.cap_add).unwrap_or_default();

    let merged_security_opt =
        merge_string_vecs(dc.security_opt.as_ref(), &run_args_config.security_opt)
            .unwrap_or_default();
    let mut seccomp_unconfined = false;
    let mut apparmor_unconfined = false;
    for opt in &merged_security_opt {
        if opt == "seccomp=unconfined" || opt == "seccomp:unconfined" {
            seccomp_unconfined = true;
        } else if opt == "apparmor=unconfined" || opt == "apparmor:unconfined" {
            apparmor_unconfined = true;
        } else {
            log::warn!("unrecognized security_opt '{opt}' ignored on Kubernetes");
        }
    }

    let resources = dc.host_requirements.as_ref().and_then(|hr| {
        let cpu = hr.cpus.map(|c| c.to_string());
        let memory = hr
            .memory
            .as_deref()
            .and_then(crate::k8s::convert_memory_to_k8s);
        if cpu.is_some() || memory.is_some() {
            Some(Resources { cpu, memory })
        } else {
            None
        }
    });

    if dc.init == Some(true) || run_args_config.init {
        progress_tx
            .send(OutputLine::Stderr(
                "warning: init has no effect on Kubernetes -- \
                 bake an init process (e.g. tini) into the image instead"
                    .into(),
            ))
            .ok();
    }
    if !run_args_config.devices.is_empty() {
        progress_tx
            .send(OutputLine::Stderr(
                "warning: --device has no effect on Kubernetes -- \
                 use cluster-specific device plugins instead"
                    .into(),
            ))
            .ok();
    }
    if run_args_config.network.is_some() {
        progress_tx
            .send(OutputLine::Stderr(
                "warning: --network has no effect on Kubernetes".into(),
            ))
            .ok();
    }
    if !run_args_config.labels.is_empty() {
        progress_tx
            .send(OutputLine::Stderr(
                "warning: --label in runArgs has no effect on Kubernetes".into(),
            ))
            .ok();
    }

    let env: Vec<(String, String)> = dc
        .container_env
        .as_ref()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    let override_command = dc.override_command.unwrap_or(true);
    let cmd = if override_command {
        Some(vec!["sleep".to_string(), "infinity".to_string()])
    } else {
        None
    };

    let labels = crate::executor::k8s_pod_labels(pod_name, repo_path);
    let annotations = crate::executor::k8s_pod_annotations();

    // "runc" is the Docker default runtime; on k8s, omitting
    // runtimeClassName achieves the same thing.  Only set it for
    // non-default runtimes (e.g. sysbox-runc) that need a matching
    // RuntimeClass object in the cluster.  Per-pod devcontainer
    // runArgs win over the environment default
    // (`RUMPELPOD_RUNTIME_CLASS`), which xtest uses to thread its
    // `--runtime <name>` flag through to every pod without touching
    // the on-disk rumpelpod config format.
    let runtime = run_args_config
        .runtime
        .or_else(|| std::env::var("RUMPELPOD_RUNTIME_CLASS").ok());

    Ok(PodSpec {
        image: image.to_string(),
        hostname: crate::executor::hostname_for(pod_name),
        cmd,
        env,
        mounts: spec_mounts,
        labels,
        annotations,
        privileged,
        cap_add,
        seccomp_unconfined,
        apparmor_unconfined,
        resources,
        runtime,
        dns: run_args_config.dns,
        docker_only: DockerOnly::default(),
        k8s_only: K8sOnly {
            node_selector,
            tolerations,
        },
    })
}

/// Build a [`crate::executor::PodSpec`] for docker from devcontainer
/// config.  The executor's docker backend consumes this directly.
#[allow(clippy::too_many_arguments)]
fn build_docker_pod_spec(
    pod_name: &PodName,
    image: &Image,
    repo_path: &Path,
    container_repo_path: &Path,
    container_engine: ContainerEngine,
    dc: &DevContainer,
    mounts: &[devcontainer::MountObject],
    publish_ports: &HashMap<u16, u16>,
    progress_tx: &std::sync::mpsc::Sender<OutputLine>,
) -> Result<crate::executor::PodSpec> {
    use crate::executor::{DockerOnly, K8sOnly, Mount, PodSpec};

    let run_args = dc.run_args.as_deref().unwrap_or(&[]);
    let run_args_config = parse_run_args_for_docker(run_args);

    let mut labels = crate::executor::docker_pod_labels(pod_name, repo_path, container_repo_path);
    for (k, v) in &run_args_config.labels {
        if k.starts_with("dev.rumpelpod.") {
            return Err(anyhow::anyhow!(
                "runArgs cannot override reserved pod label {k}"
            ));
        }
        labels.insert(k.clone(), v.clone());
    }
    labels.insert(
        crate::pod_metadata::LABEL_REPO.into(),
        crate::pod_metadata::repo_name(repo_path)?,
    );
    labels.insert(crate::pod_metadata::LABEL_SCHEMA.into(), "1".into());

    let mut env: Vec<(String, String)> = dc
        .container_env
        .as_ref()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    env.push((
        "SSH_AUTH_SOCK".to_string(),
        crate::pod::SSH_AGENT_SOCK_PATH.to_string(),
    ));

    let spec_mounts: Vec<Mount> = mounts
        .iter()
        .map(|m| {
            let mount_type = match m.mount_type {
                devcontainer::MountType::Bind => crate::executor::MountType::Bind,
                devcontainer::MountType::Volume => crate::executor::MountType::Volume,
                devcontainer::MountType::Tmpfs => crate::executor::MountType::Tmpfs,
            };
            Mount {
                source: m.source.clone(),
                target: m.target.clone(),
                mount_type,
                read_only: m.read_only.unwrap_or(false),
            }
        })
        .collect();

    let privileged = dc.privileged == Some(true) || run_args_config.privileged;
    let cap_add =
        merge_string_vecs(dc.cap_add.as_ref(), &run_args_config.cap_add).unwrap_or_default();
    let security_opt = merge_string_vecs(dc.security_opt.as_ref(), &run_args_config.security_opt)
        .unwrap_or_default();

    let override_command = dc.override_command.unwrap_or(true);
    let cmd = if override_command {
        Some(vec!["sleep".to_string(), "infinity".to_string()])
    } else {
        None
    };

    let init = dc.init == Some(true) || run_args_config.init;

    let runtime = match container_engine {
        ContainerEngine::Docker => run_args_config.runtime,
        ContainerEngine::Podman => {
            if run_args_config.runtime.is_some() {
                progress_tx
                    .send(OutputLine::Stderr(
                        "warning: --runtime in runArgs is ignored by Podman; \
                         configure the OCI runtime in containers.conf instead"
                            .into(),
                    ))
                    .ok();
            }
            None
        }
        ContainerEngine::Auto => {
            panic!("container engine auto remained after resolve")
        }
    };

    Ok(PodSpec {
        image: image.0.clone(),
        hostname: crate::executor::Hostname::new(sanitize_hostname(&pod_name.0))
            .expect("sanitized hostname is DNS-1123"),
        cmd,
        env,
        mounts: spec_mounts,
        labels,
        annotations: std::collections::BTreeMap::new(),
        privileged,
        cap_add,
        // Raw security_opt passthrough for docker only.  The executor's
        // docker path re-materializes `seccomp=unconfined` /
        // `apparmor=unconfined` from the semantic booleans; anything
        // else flows through docker_only.security_opt unchanged.
        seccomp_unconfined: false,
        apparmor_unconfined: false,
        resources: None,
        runtime,
        dns: run_args_config.dns,
        docker_only: DockerOnly {
            init,
            devices: run_args_config.devices,
            network: run_args_config.network,
            security_opt,
            port_bindings: publish_ports.clone(),
        },
        k8s_only: K8sOnly::default(),
    })
}

/// Check if an error looks like the known Docker overlay2 issue where the
/// container filesystem is not fully visible right after creation.
fn is_overlay2_setup_error(err: &anyhow::Error) -> bool {
    let msg = format!("{:#}", err);
    // "Directory nonexistent" comes from git clone, "index.lock" from
    // git reset/clean -- both are overlay2 failing to expose .git.
    if (msg.contains("Directory nonexistent") && msg.contains(".git"))
        || (msg.contains("index.lock") && msg.contains("No such file or directory"))
    {
        return true;
    }
    // copy_rumpel_binary runs before git ops and hits the same overlay2
    // issue -- the container filesystem is not yet writeable/visible.
    if msg.contains("creating /opt/rumpelpod/bin")
        || msg.contains("writing rumpel binary")
        || msg.contains("making rumpel binary executable")
    {
        return true;
    }
    false
}

struct ForwardTarget {
    service: String,
    container_port: u16,
}

fn resolve_forward_target(
    port: &Port,
    agent_service: Option<&str>,
    compose_model: Option<&crate::compose::Model>,
) -> Result<ForwardTarget> {
    match port {
        Port::Number(0) => Err(anyhow::anyhow!(
            "forwardPorts entries must use a non-zero port"
        )),
        Port::Number(container_port) => Ok(ForwardTarget {
            service: agent_service.unwrap_or("").to_string(),
            container_port: *container_port,
        }),
        Port::String(s) => {
            let model = compose_model.context(format!(
                "string forwardPorts entry '{s}' requires a dockerComposeFile pod and must use '<service>:<port>'"
            ))?;
            let agent_service = agent_service.context(
                "compose forwardPorts validation is missing the configured agent service",
            )?;
            let (service, raw_port) = s.split_once(':').with_context(|| {
                format!("invalid forwardPorts entry '{s}': expected '<service>:<port>'")
            })?;
            if service.is_empty() || raw_port.is_empty() || raw_port.contains(':') {
                return Err(anyhow::anyhow!(
                    "invalid forwardPorts entry '{s}': expected '<service>:<port>'"
                ));
            }
            model.validate_service(service)?;
            if service == agent_service {
                return Err(anyhow::anyhow!(
                    "forwardPorts entry '{s}' names the agent service; use the numeric port form instead"
                ));
            }
            let container_port: u16 = raw_port.parse().with_context(|| {
                format!("invalid port '{raw_port}' in forwardPorts entry '{s}'")
            })?;
            if container_port == 0 {
                return Err(anyhow::anyhow!(
                    "invalid forwardPorts entry '{s}': port must be non-zero"
                ));
            }
            Ok(ForwardTarget {
                service: service.to_string(),
                container_port,
            })
        }
    }
}

fn validate_declared_forward_ports(
    ports: &[Port],
    agent_service: Option<&str>,
    compose_model: Option<&crate::compose::Model>,
    selected_services: Option<&HashSet<String>>,
) -> Result<()> {
    for port in ports {
        let target = resolve_forward_target(port, agent_service, compose_model)?;
        if !target.service.is_empty()
            && selected_services.is_some_and(|services| !services.contains(&target.service))
        {
            return Err(anyhow::anyhow!(
                "forwardPorts targets compose service '{}', but runServices does not start it",
                target.service
            ));
        }
    }
    Ok(())
}

fn forwarding_container(
    service: &str,
    agent_container: &str,
    agent_service: Option<&str>,
    compose_project: Option<&crate::compose::Project>,
) -> Result<String> {
    crate::async_runtime::block_on(forwarding_container_async(
        service,
        agent_container,
        agent_service,
        compose_project,
    ))
}

async fn forwarding_container_async(
    service: &str,
    agent_container: &str,
    agent_service: Option<&str>,
    compose_project: Option<&crate::compose::Project>,
) -> Result<String> {
    match (compose_project, agent_service) {
        (Some(_), Some(agent)) if service == agent => Ok(agent_container.to_string()),
        (Some(project), Some(_)) => project.one_service_container_async(service).await,
        (None, None) if service.is_empty() => Ok(agent_container.to_string()),
        (Some(_), None) | (None, Some(_)) => Err(anyhow::anyhow!(
            "compose port forwarding is missing its project or agent service"
        )),
        (None, None) => Err(anyhow::anyhow!(
            "single-container pod has an invalid stored forwarding service '{service}'"
        )),
    }
}

fn forwarded_port_attributes<'a>(
    service: &str,
    container_port: u16,
    agent_service: Option<&str>,
    ports_attributes: &'a HashMap<String, PortAttributes>,
    other_ports_attributes: &'a Option<PortAttributes>,
) -> Option<&'a PortAttributes> {
    let attribute_key = if service.is_empty() || agent_service == Some(service) {
        container_port.to_string()
    } else {
        format!("{service}:{container_port}")
    };
    ports_attributes
        .get(&attribute_key)
        .or_else(|| ports_attributes.get(&container_port.to_string()))
        .or(other_ports_attributes.as_ref())
}

/// Set up exec-proxy listeners on the host for each devcontainer
/// `forwardPorts` entry.
///
/// On fresh pod creation (no DB rows for this pod) we bind a host
/// port near the container port, insert a row, and start one
/// `rumpel tcp-proxy` exec per accepted connection.
///
/// On reconnect (rows exist) the DB is authoritative: we iterate the
/// saved rows, try to reclaim the same host port to keep URLs stable
/// across daemon restarts, and fall back to a port near the
/// container port if the saved one has been grabbed by another
/// process.
///
/// Returns the listener handles; the caller must keep them alive
/// (dropping cancels the listener).
#[allow(clippy::too_many_arguments)]
fn setup_port_forwarding(
    database: &Mutex<Connection>,
    executor: &crate::executor::Executor,
    agent_container: &str,
    db_pod_id: db::PodId,
    forward_ports: &[Port],
    ports_attributes: &std::collections::HashMap<String, PortAttributes>,
    other_ports_attributes: &Option<PortAttributes>,
    agent_service: Option<&str>,
    compose_model: Option<&crate::compose::Model>,
    compose_project: Option<&crate::compose::Project>,
) -> Result<Vec<crate::exec_proxy::ExecProxyHandle>> {
    crate::async_runtime::block_on(setup_port_forwarding_async(
        database,
        executor,
        agent_container,
        db_pod_id,
        forward_ports,
        ports_attributes,
        other_ports_attributes,
        agent_service,
        compose_model,
        compose_project,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn setup_port_forwarding_async(
    database: &Mutex<Connection>,
    executor: &crate::executor::Executor,
    agent_container: &str,
    db_pod_id: db::PodId,
    forward_ports: &[Port],
    ports_attributes: &std::collections::HashMap<String, PortAttributes>,
    other_ports_attributes: &Option<PortAttributes>,
    agent_service: Option<&str>,
    compose_model: Option<&crate::compose::Model>,
    compose_project: Option<&crate::compose::Project>,
) -> Result<Vec<crate::exec_proxy::ExecProxyHandle>> {
    let existing = db::list_forwarded_ports(&database.lock().unwrap(), db_pod_id)?;
    let allocated_globally: std::collections::HashSet<u16> =
        db::get_all_allocated_local_ports(&database.lock().unwrap())?
            .into_iter()
            .collect();

    let mut handles = Vec::new();

    if existing.is_empty() {
        let mut reserved = allocated_globally;
        for port_spec in forward_ports {
            let target = resolve_forward_target(port_spec, agent_service, compose_model)?;
            let container_port = target.container_port;

            let listener = (bind_near(container_port, &reserved))
                .await
                .context("binding host listener for forwardPorts entry")?;
            let local_port = listener.local_addr()?.port();
            reserved.insert(local_port);

            let attributes = forwarded_port_attributes(
                &target.service,
                container_port,
                agent_service,
                ports_attributes,
                other_ports_attributes,
            );
            let label = attributes
                .and_then(|attributes| attributes.label.as_deref())
                .unwrap_or("")
                .to_string();

            db::insert_forwarded_port(
                &database.lock().unwrap(),
                db_pod_id,
                &target.service,
                container_port,
                local_port,
                &label,
            )?;

            let container = forwarding_container_async(
                &target.service,
                agent_container,
                agent_service,
                compose_project,
            )
            .await?;
            let handle = crate::exec_proxy::start_exec_proxy_on_listener_in_container(
                listener,
                executor.clone(),
                container,
                container_port,
            )?;
            handles.push(handle);
        }
    } else {
        let my_existing_ports: std::collections::HashSet<u16> =
            existing.iter().map(|p| p.local_port).collect();
        let mut reserved: std::collections::HashSet<u16> = allocated_globally
            .difference(&my_existing_ports)
            .copied()
            .collect();

        for saved in existing {
            let listener = (rebind_or_near(saved.local_port, saved.container_port, &reserved))
                .await
                .context("re-binding host listener on reconnect")?;
            let actual = listener.local_addr()?.port();
            if actual != saved.local_port {
                database
                    .lock()
                    .unwrap()
                    .execute(
                        "UPDATE forwarded_ports SET local_port = ? \
                     WHERE pod_id = ? AND service = ? AND container_port = ?",
                        rusqlite::params![
                            actual,
                            i64::from(db_pod_id),
                            saved.service,
                            saved.container_port
                        ],
                    )
                    .context("updating forwarded_ports.local_port after rebind")?;
            }
            reserved.insert(actual);

            let container = forwarding_container_async(
                &saved.service,
                agent_container,
                agent_service,
                compose_project,
            )
            .await?;
            let handle = crate::exec_proxy::start_exec_proxy_on_listener_in_container(
                listener,
                executor.clone(),
                container,
                saved.container_port,
            )?;
            handles.push(handle);
        }
    }

    Ok(handles)
}

/// Bind a loopback TCP listener, preferring a port near `preferred`.
///
/// Tries `preferred`, `preferred+1`, ..., up to `NEAR_ATTEMPTS`
/// consecutive ports; falls back to an OS-assigned port if none of
/// those are free.  Ports in `reserved` are skipped without an
/// actual bind attempt -- used so rows being processed in the same
/// pass don't race each other.
async fn bind_near(
    preferred: u16,
    reserved: &std::collections::HashSet<u16>,
) -> Result<tokio::net::TcpListener> {
    const NEAR_ATTEMPTS: u16 = 10;
    for offset in 0..NEAR_ATTEMPTS {
        let port = match preferred.checked_add(offset) {
            Some(p) if p != 0 => p,
            _ => continue,
        };
        if reserved.contains(&port) {
            continue;
        }
        if let Ok(l) = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await {
            return Ok(l);
        }
    }
    tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("binding loopback listener with OS-assigned port")
}

/// Like [`bind_near`] but first tries `preferred` exactly.
///
/// Used on reconnect: the daemon wants to reclaim the host port it
/// used last time so client URLs stay stable, but another process
/// may have grabbed it while the daemon was down -- in which case we
/// fall back to a port near the container port.
async fn rebind_or_near(
    preferred: u16,
    fallback_near: u16,
    reserved: &std::collections::HashSet<u16>,
) -> Result<tokio::net::TcpListener> {
    if !reserved.contains(&preferred) && preferred != 0 {
        if let Ok(l) = tokio::net::TcpListener::bind(format!("127.0.0.1:{preferred}")).await {
            return Ok(l);
        }
    }
    bind_near(fallback_near, reserved).await
}

struct PodGitInfo {
    /// e.g. "ahead 2, behind 3" or "up to date"
    repo_state: String,
    /// Committer timestamp (unix seconds) of the tip of the pod's primary branch.
    last_commit_time: i64,
}

enum ReconnectPodResult {
    Connected(Box<LaunchResult>),
    Gone(anyhow::Error),
    Unavailable(anyhow::Error),
}

/// Compute the git status of the pod's primary branch vs the currently checked out commit.
/// Returns None if the ref doesn't exist.
/// "ahead N" means the pod is N commits ahead of the host HEAD.
fn compute_git_info(repo_path: &Path, pod_name: &str) -> Option<PodGitInfo> {
    let repo = Repository::open(repo_path).ok()?;

    // Get the current HEAD commit (host)
    let head = repo.head().ok()?;
    let host_oid = head.target()?;

    // Get the pod's primary branch ref: refs/rumpelpod/<pod_name>
    let remote_ref_name = format!("refs/rumpelpod/{pod_name}");
    let remote_ref = repo.find_reference(&remote_ref_name).ok()?;
    let pod_oid = remote_ref.target()?;

    let commit = repo.find_commit(pod_oid).ok()?;
    let last_commit_time = commit.committer().when().seconds();

    let repo_state = if host_oid == pod_oid {
        "up to date".to_string()
    } else {
        // Count ahead/behind from pod's perspective
        // (ahead, behind) = how many commits pod is ahead/behind host
        let (ahead, behind) = repo.graph_ahead_behind(pod_oid, host_oid).ok()?;

        match (ahead, behind) {
            (0, 0) => "up to date".to_string(),
            (a, 0) => format!("ahead {a}"),
            (0, b) => format!("behind {b}"),
            (a, b) => format!("ahead {a}, behind {b}"),
        }
    };

    Some(PodGitInfo {
        repo_state,
        last_commit_time,
    })
}

fn cached_pod_status(
    db_status: db::PodStatus,
    connection_status: Option<PodConnectionStatus>,
) -> PodStatus {
    match db_status {
        db::PodStatus::Initializing | db::PodStatus::Error => PodStatus::Stopped,
        db::PodStatus::Stopping => PodStatus::Stopping,
        db::PodStatus::Deleting => PodStatus::Deleting,
        db::PodStatus::DeleteFailed => PodStatus::Broken,
        db::PodStatus::Ready => match connection_status {
            Some(PodConnectionStatus::Connected) | Some(PodConnectionStatus::Connecting) => {
                PodStatus::Running
            }
            Some(PodConnectionStatus::HostDisconnected)
            | Some(PodConnectionStatus::PodDisconnected)
            | None => PodStatus::Disconnected,
            Some(PodConnectionStatus::Stopped) => PodStatus::Stopped,
        },
    }
}

/// Copy only the minimal Claude Code config files needed to authenticate
/// and run inside a container.  Avoids leaking conversation history,
/// telemetry, stats, and other projects' data into untrusted pods.
///
/// Builds a tar in a pipe-thread containing the transformed
/// .claude.json (whitelisted keys + per-project remap), the credentials
/// file, settings.json (raw -- statusline/hooks are injected by the
/// pod's PUT handler), the project-data dir remapped to the container
/// path, and the filtered history.jsonl.  Streams it via PUT
/// /agent-files/claude.
fn copy_claude_config_via_pod(
    pod: &PodClient,
    repo_path: &Path,
    container_repo_path: &Path,
    permission_hook: bool,
    copy_sessions: bool,
) -> Result<()> {
    let local_home = dirs::home_dir().context("could not determine home directory")?;
    let claude_dir = local_home.join(".claude");

    // Materialize all in-memory pieces up-front so the pipe-thread sees
    // owned data and the host I/O errors surface synchronously here.
    let claude_json = match std::fs::read(local_home.join(".claude.json")) {
        Ok(data) => Some(strip_claude_json(&data, repo_path, container_repo_path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow::Error::from(e).context("reading ~/.claude.json")),
    };
    let credentials = crate::claude::read_local_credentials(&local_home)?;
    let settings = match std::fs::read(claude_dir.join("settings.json")) {
        Ok(data) => Some(data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow::Error::from(e).context("reading ~/.claude/settings.json")),
    };
    let history = std::fs::read(local_home.join(".claude/history.jsonl"))
        .ok()
        .map(|raw| filter_history(&raw, repo_path, container_repo_path))
        .filter(|f| !f.is_empty());

    let container_dir_name = claude_project_dir_name(container_repo_path);
    let project_dir = if copy_sessions {
        let local_dir_name = claude_project_dir_name(repo_path);
        let local_project_dir = local_home.join(".claude/projects").join(&local_dir_name);
        local_project_dir.is_dir().then_some(local_project_dir)
    } else {
        None
    };

    let (read_end, write_end) = std::io::pipe().context("creating pipe for claude tar")?;
    let handle = std::thread::spawn(move || -> Result<()> {
        let mut archive = tar::Builder::new(write_end);
        if let Some(data) = claude_json {
            append_bytes(&mut archive, ".claude.json", &data)?;
        }
        if let Some(data) = credentials {
            append_bytes(&mut archive, ".claude/.credentials.json", &data)?;
        }
        if let Some(data) = settings {
            append_bytes(&mut archive, ".claude/settings.json", &data)?;
        }
        if let Some(data) = history {
            append_bytes(&mut archive, ".claude/history.jsonl", &data)?;
        }
        if let Some(dir) = project_dir {
            let dest = format!(".claude/projects/{container_dir_name}");
            archive
                .append_dir_all(&dest, &dir)
                .with_context(|| format!("archiving {dest}"))?;
        }
        archive.into_inner().context("finalizing claude tar")?;
        Ok(())
    });

    pod.put_agent_files("claude", read_end, Some(permission_hook))
        .context("uploading claude config")?;
    handle
        .join()
        .map_err(|_| anyhow::anyhow!("claude tar thread panicked"))??;

    Ok(())
}

/// Copy the local machine's pi auth/config into the pod via
/// /agent-files/pi.
///
/// Streams ~/.pi/agent/{auth.json,settings.json,models.json} (each only
/// if present).  When `trust_workspace` is set, `defaultProjectTrust`
/// is forced to "always" in the copied settings.json so pi's in-pod TUI
/// never blocks on the project-trust prompt -- the pod is the sandbox.
fn copy_pi_config_via_pod(pod: &PodClient, trust_workspace: bool) -> Result<()> {
    let local_home = dirs::home_dir().context("Could not determine home directory")?;
    let agent_dir = local_home.join(".pi/agent");

    // Materialize all pieces up-front so the pipe-thread sees owned data
    // and host I/O errors surface synchronously here.
    let auth = read_optional(&agent_dir.join("auth.json"), "~/.pi/agent/auth.json")?;
    let models = read_optional(&agent_dir.join("models.json"), "~/.pi/agent/models.json")?;
    let settings = {
        let raw = read_optional(
            &agent_dir.join("settings.json"),
            "~/.pi/agent/settings.json",
        )?;
        if trust_workspace {
            Some(force_pi_trust(raw.as_deref())?)
        } else {
            raw
        }
    };

    let (read_end, write_end) = std::io::pipe().context("creating pipe for pi tar")?;
    let handle = std::thread::spawn(move || -> Result<()> {
        let mut archive = tar::Builder::new(write_end);
        if let Some(data) = auth {
            append_bytes(&mut archive, ".pi/agent/auth.json", &data)?;
        }
        if let Some(data) = settings {
            append_bytes(&mut archive, ".pi/agent/settings.json", &data)?;
        }
        if let Some(data) = models {
            append_bytes(&mut archive, ".pi/agent/models.json", &data)?;
        }
        append_bytes(&mut archive, PI_CONFIG_COPIED_SENTINEL, b"1\n")?;
        archive.into_inner().context("finalizing pi tar")?;
        Ok(())
    });

    pod.put_agent_files("pi", read_end, None)
        .context("uploading pi config")?;
    handle
        .join()
        .map_err(|_| anyhow::anyhow!("pi tar thread panicked"))??;

    Ok(())
}

/// Read a file, mapping a missing file to None.  Any other I/O error is
/// surfaced with the human-readable `label` for context.
fn read_optional(path: &Path, label: &str) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::from(e).context(format!("reading {label}"))),
    }
}

/// Force `defaultProjectTrust: "always"` into pi's settings.json,
/// starting from an empty object when the host has no settings file.
fn force_pi_trust(raw: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut obj: serde_json::Map<String, serde_json::Value> = match raw {
        Some(data) => serde_json::from_slice(data).context("parsing ~/.pi/agent/settings.json")?,
        None => serde_json::Map::new(),
    };
    obj.insert(
        "defaultProjectTrust".to_string(),
        serde_json::Value::String("always".to_string()),
    );
    serde_json::to_vec_pretty(&obj).context("serializing pi settings.json")
}

/// Append a byte slice as a regular file entry.  The tar crate's
/// `append_data` API needs an owned-style mutable header, so wrap the
/// bytes once here rather than at every call site.
fn append_bytes<W: std::io::Write>(
    archive: &mut tar::Builder<W>,
    rel: &str,
    data: &[u8],
) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    archive
        .append_data(&mut header, rel, data)
        .with_context(|| format!("archiving {rel}"))
}

/// Filter history.jsonl to entries matching this project, rewriting the
/// project path from the local machine to the container.
fn filter_history(data: &[u8], repo_path: &Path, container_repo_path: &Path) -> Vec<u8> {
    let local_project = repo_path.to_string_lossy();
    let container_project = container_repo_path.to_string_lossy();

    let mut filtered = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(mut obj) =
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(line)
        else {
            continue;
        };
        let matches = obj
            .get("project")
            .and_then(|v| v.as_str())
            .is_some_and(|p| p == &*local_project);
        if !matches {
            continue;
        }
        obj.insert(
            "project".to_string(),
            serde_json::Value::String(container_project.to_string()),
        );
        if let Ok(serialized) = serde_json::to_vec(&obj) {
            filtered.extend_from_slice(&serialized);
            filtered.push(b'\n');
        }
    }
    filtered
}

/// Claude stores per-project data under ~/.claude/projects/<dir-name> where
/// <dir-name> is the absolute path with every non-alphanumeric character
/// replaced by `-`.  This matches Claude Code's JS implementation:
///   path.replace(/[^a-zA-Z0-9]/g, "-")
fn claude_project_dir_name(repo_path: &Path) -> String {
    repo_path
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Keep only whitelisted keys from ~/.claude.json and remap the per-project
/// entry for `repo_path` so it appears under `container_repo_path`.
fn strip_claude_json(data: &[u8], repo_path: &Path, container_repo_path: &Path) -> Vec<u8> {
    // Global keys that are safe to copy into the container. Keys that leak
    // host filesystem paths (projects, githubRepoPaths) are omitted;
    // projects is remapped separately below.
    const KEEP_KEYS: &[&str] = &[
        "anonymousId",
        "autoUpdates",
        "autoUpdatesProtectedForNative",
        "birthdayHatAnimationCount",
        "bypassPermissionsModeAccepted",
        "cachedChromeExtensionInstalled",
        "cachedDynamicConfigs",
        "cachedExtraUsageDisabledReason",
        "cachedGrowthBookFeatures",
        "cachedStatsigGates",
        "changelogLastFetched",
        "claudeCodeFirstTokenDate",
        "clientDataCache",
        "customApiKeyResponses",
        "effortCalloutDismissed",
        "effortCalloutV2Dismissed",
        "feedbackSurveyState",
        "firstStartTime",
        "fullscreenUpsellSeenCount",
        "groveConfigCache",
        "hasAcknowledgedCostThreshold",
        "hasCompletedOnboarding",
        "hasSeenTasksHint",
        "hasShownOpus45Notice",
        "hasShownOpus46Notice",
        "hasVisitedExtraUsage",
        "hasVisitedPasses",
        "installMethod",
        "lastOnboardingVersion",
        "lastReleaseNotesSeen",
        "lspRecommendationDisabled",
        "numStartups",
        "oauthAccount",
        "officialMarketplaceAutoInstallAttempted",
        "officialMarketplaceAutoInstalled",
        "opus45MigrationComplete",
        "opus46FeedSeenCount",
        "opusProMigrationComplete",
        "passesEligibilityCache",
        "passesLastSeenCampaign",
        "passesLastSeenRemaining",
        "passesUpsellSeenCount",
        "penguinModeOrgEnabled",
        "primaryApiKey",
        "promptQueueUseCount",
        "s1mAccessCache",
        "s1mNonSubscriberAccessCache",
        "sonnet1m45MigrationComplete",
        "sonnet45MigrationComplete",
        "sonnet45MigrationTimestamp",
        "subscriptionNoticeCount",
        "thinkingMigrationComplete",
        "tipsHistory",
        "toolUsage",
        "userID",
    ];

    let Ok(mut obj) = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(data)
    else {
        // If the file is not valid JSON, pass through an empty object so
        // claude does not complain about a missing file.
        return b"{}".to_vec();
    };

    // Extract the project entry for this repo before stripping.
    let project_entry = obj
        .get("projects")
        .and_then(|v| v.as_object())
        .and_then(|projects| projects.get(&*repo_path.to_string_lossy()).cloned());

    obj.retain(|k, _| KEEP_KEYS.contains(&k.as_str()));

    // Build the project entry for the container workspace.  Start from the
    // host entry (if any) so per-project settings carry over, then force
    // trust-dialog and project-onboarding to accepted -- showing these
    // inside an already-sandboxed container is pointless friction.
    let container_key = container_repo_path.to_string_lossy().to_string();
    let mut entry = project_entry
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    entry.insert(
        "hasTrustDialogAccepted".to_string(),
        serde_json::Value::Bool(true),
    );
    entry.insert(
        "hasCompletedProjectOnboarding".to_string(),
        serde_json::Value::Bool(true),
    );
    let mut projects = serde_json::Map::new();
    projects.insert(container_key, serde_json::Value::Object(entry));
    obj.insert("projects".to_string(), serde_json::Value::Object(projects));

    serde_json::to_vec_pretty(&obj).unwrap_or_else(|_| b"{}".to_vec())
}

pub(crate) const RUMPEL_CONTAINER_BIN: &str = "/opt/rumpelpod/bin/rumpel";
pub(crate) const CLAUDE_CONTAINER_BIN: &str = "/opt/rumpelpod/bin/claude";
pub(crate) const CODEX_CONTAINER_BIN: &str = "/opt/rumpelpod/bin/codex";
pub(crate) const CODEX_CODE_MODE_HOST_CONTAINER_BIN: &str =
    "/opt/rumpelpod/bin/codex-code-mode-host";
pub(crate) const PI_CONTAINER_BIN: &str = "/opt/rumpelpod/bin/pi";
pub(crate) const PI_CONFIG_COPIED_SENTINEL: &str = ".pi/agent/.rumpelpod-config-copied";
pub(crate) const GROK_CONTAINER_BIN: &str = "/opt/rumpelpod/bin/grok";

struct CodexProxyHandle {
    port: u16,
    token: String,
    bypass: Arc<AtomicBool>,
    container_url: String,
    container_token: String,
    _cancel_tx: tokio::sync::watch::Sender<bool>,
}

pub(crate) struct CodexProxyEndpoint {
    pub(crate) port: u16,
    pub(crate) token: String,
}

/// Enables test-only paths in container-serve.  Detected via the
/// same env var tests already set to enable the LLM cache proxy.
fn is_test_mode() -> bool {
    std::env::var("RUMPELPOD_TEST_LLM_OFFLINE").is_ok()
}

/// Read the server-port file that `rumpel container-serve` writes
/// after binding its TCP listener.  Polls from outside the pod via
/// exec since the file lives inside the container's FS.
fn read_container_server_port(
    executor: &crate::executor::Executor,
    container: &str,
) -> Result<u16> {
    crate::async_runtime::block_on(read_container_server_port_async(executor, container))
}

async fn read_container_server_port_async(
    executor: &crate::executor::Executor,
    container: &str,
) -> Result<u16> {
    // In practice the file appears within a few hundred milliseconds
    // of the container-serve exec.
    let script = indoc::indoc! {r#"
        i=0
        while [ $i -lt 200 ]; do
            if [ -s /opt/rumpelpod/server-port ]; then
                cat /opt/rumpelpod/server-port
                exit 0
            fi
            i=$((i+1))
            sleep 0.1
        done
        echo "timeout waiting for /opt/rumpelpod/server-port" >&2
        exit 1
    "#};
    let out = crate::control::bounded(
        "server port query",
        executor.exec_async(
            container,
            crate::executor::ExecRequest {
                cmd: vec!["sh".into(), "-c".into(), script.into()],
                workdir: None,
                env: Vec::new(),
                stdin: None,
            },
        ),
    )
    .await
    .context("waiting for server-port file in container")?;
    if out.exit_code != 0 {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow::anyhow!(
            "server-port probe exited with {}: {}",
            out.exit_code,
            stderr.trim()
        ));
    }
    let text = std::str::from_utf8(&out.stdout)
        .context("server-port file contained non-utf8")?
        .trim();
    text.parse::<u16>()
        .with_context(|| format!("parsing server-port file content: {text:?}"))
}

/// Start the in-container HTTP server via detached docker exec and return
/// the bearer token for authenticating subsequent requests.
///
/// If the server is already running (token file exists and /events
/// responds), returns the existing token without starting a new process.
/// Start the in-container HTTP server via detached exec.
///
/// container-serve runs as the image USER -- the executor has no
/// override -- and calls switch_user() internally if it needs to drop
/// root.  Both backends treat this as fire-and-forget; readiness is
/// observed later by `PodClient::wait_and_connect` polling `/events`
/// through the exec proxy.
#[allow(clippy::too_many_arguments)]
async fn start_container_server_async(
    executor: &crate::executor::Executor,
    container: &str,
    container_repo_path: &Path,
    pod_name: &str,
    local_env_vars: &HashMap<String, String>,
    token: &str,
    git_setup: Option<&GitSetupParams>,
) -> Result<()> {
    let repo_path_str = container_repo_path.to_string_lossy().to_string();
    let mut cmd = vec![
        RUMPEL_CONTAINER_BIN.to_string(),
        "container-serve".to_string(),
        "--token".to_string(),
        token.to_string(),
        "--repo-path".to_string(),
        repo_path_str,
        "--pod-name".to_string(),
        pod_name.to_string(),
    ];
    if is_test_mode() {
        cmd.push("--test-mode".to_string());
    }
    for (key, value) in local_env_vars {
        cmd.push("--local-env".to_string());
        cmd.push(format!("{key}={value}"));
    }
    if let Some(setup) = git_setup {
        let json = serde_json::to_string(setup).context("serializing git_setup_spec")?;
        cmd.push("--git-setup-spec".to_string());
        cmd.push(json);
    }

    executor
        .exec_detached_async(
            container,
            crate::executor::ExecRequest {
                cmd,
                workdir: None,
                env: Vec::new(),
                stdin: None,
            },
        )
        .await
        .context("starting container-serve")?;
    Ok(())
}

/// Progress handle returned by `DaemonServer::launch_pod` / `recreate_pod`.
///
/// The startup task owns the work. Dropping this observer detaches from it;
/// explicit delete cancels it through the lifecycle registry.
pub struct ServerLaunchProgress {
    rx: Option<std::sync::mpsc::Receiver<crate::image::OutputLine>>,
    handle: Option<tokio::task::JoinHandle<Result<LaunchResult>>>,
}

impl Iterator for ServerLaunchProgress {
    type Item = crate::image::OutputLine;

    fn next(&mut self) -> Option<crate::image::OutputLine> {
        self.rx.as_ref()?.recv().ok()
    }
}

impl protocol::LaunchProgress for ServerLaunchProgress {
    fn finish(mut self) -> Result<LaunchResult> {
        // Completion callers no longer consume progress output.
        drop(self.rx.take());
        block_on(
            self.handle
                .take()
                .expect("finish() called twice on ServerLaunchProgress"),
        )
        .map_err(startup_join_error)?
    }
}

fn startup_join_error(error: tokio::task::JoinError) -> anyhow::Error {
    if error.is_cancelled() {
        anyhow::anyhow!("pod operation cancelled by delete")
    } else {
        anyhow::anyhow!("startup task failed: {error}")
    }
}

impl DaemonServer {
    fn emit_event(&self, event: DaemonEvent) {
        let _ = self.events_tx.send(event);
    }

    fn emit_status_changed(&self, repo_path: &Path, pod_name: &str) {
        self.emit_event(DaemonEvent::PodStatusChanged {
            repository: repo_path.to_string_lossy().into_owned(),
            pod: pod_name.to_string(),
        });
    }

    /// Build an executor for `host`, ensuring the underlying host
    /// connection is up.  This is the single chokepoint by which the
    /// daemon talks to a backend; it implicitly registers the host
    /// in the registry on first use.
    fn host_executor(&self, host: &Host) -> Result<crate::executor::Executor> {
        crate::async_runtime::block_on(self.host_executor_async(host))
    }

    async fn host_executor_async(&self, host: &Host) -> Result<crate::executor::Executor> {
        let conn = self.connections.get_or_create_host(host)?;
        crate::executor::Executor::new_async(&conn).await
    }

    fn compose_project_from_record(
        &self,
        record: &db::PodRecord,
        host: &Host,
    ) -> Result<Option<crate::compose::Project>> {
        if record.compose_config.is_empty() && record.agent_service.is_empty() {
            return Ok(None);
        }
        if record.compose_config.is_empty() || record.agent_service.is_empty() {
            return Err(anyhow::anyhow!(
                "stored compose configuration is missing its agent service or rendered model"
            ));
        }
        if !record.manifest.is_empty() {
            let manifest: crate::pod_metadata::Manifest = serde_json::from_str(&record.manifest)?;
            let host_conn = self.connections.get_or_create_host(host)?;
            return Ok(Some(crate::compose::Project::from_manifest(
                &manifest,
                host,
                self.engine_cli_socket(&host_conn)?.as_deref(),
            )?));
        }
        let repo_path = Path::new(&record.repo_path);
        let devcontainer = compatibility::parse_devcontainer(record)?;
        let all_mounts = devcontainer.resolved_mounts()?;
        check_no_unresolved_mount_vars(&all_mounts)?;
        let (mounts, _) = split_bind_mounts(all_mounts, host, &record.name, record.protocol);
        let project_id = compatibility::pod_id(record)?;
        let host_conn = self.connections.get_or_create_host(host)?;
        let docker_socket = self.engine_cli_socket(&host_conn)?;
        let workspace_repo_name = match record.protocol {
            db::PodProtocol::Legacy => None,
            db::PodProtocol::MultiClient => Some(crate::pod_metadata::repo_name(repo_path)?),
        };
        let workspace_identity =
            workspace_repo_name
                .as_deref()
                .map(|repo_name| crate::compose::WorkspaceIdentity {
                    name: &project_id,
                    repo_name,
                });
        Ok(Some(crate::compose::Project::new(
            &compatibility::compose_project_name(record.protocol, &project_id, &record.token),
            crate::compose::Model::parse(record.compose_config.clone())?,
            &record.agent_service,
            &record.name,
            &record.image,
            repo_path,
            &devcontainer.container_repo_path(repo_path),
            &devcontainer,
            &mounts,
            host,
            docker_socket.as_deref(),
            &HashMap::new(),
            &creation::id(&record.token),
            workspace_identity,
        )?))
    }

    // Reuse the tunnel handshake's observation rather than probing again when
    // an interrupted restart left the container running without its server.
    async fn ensure_git_tunnel_async(
        &self,
        pod_connection: &PodConnection,
        executor: &crate::executor::Executor,
        backend_container: &str,
    ) -> Result<bool> {
        let _setup = crate::control::bounded("waiting for git tunnel setup", async {
            Ok(pod_connection.git_tunnel_setup_guard_async().await)
        })
        .await?;
        if pod_connection.git_tunnel_is_alive()
            && pod_connection.git_tunnel_targets_container(backend_container)
        {
            return Ok(false);
        }

        pod_connection.remove_git_tunnel();
        let target = format!("127.0.0.1:{}", self.localhost_server_port);
        let route = self.client_route(
            pod_connection.key().repo_path(),
            pod_connection.key().pod_name(),
        )?;
        let tunnel =
            (crate::tunnel::start_tunnel(executor, backend_container, &target, &route)).await?;
        let server_missing = !tunnel.server_was_available();
        pod_connection.set_git_tunnel(tunnel);
        Ok(server_missing)
    }

    fn try_repair_git_tunnel(
        &self,
        pod_connection: &Arc<PodConnection>,
        admitted_host: &host_connection::HostKey,
    ) -> Result<()> {
        // Foreground setup already owns this pod's repair. Waiting behind it
        // would consume host capacity without doing any transport work.
        let Some(_setup) = pod_connection.try_git_tunnel_setup_guard() else {
            return Ok(());
        };
        let repair_epoch = pod_connection.pod_repair_epoch();
        if !pod_connection.git_tunnel_supervision_enabled()
            || !pod_connection.wants_reconnect()
            || (pod_connection.git_tunnel_is_alive()
                && pod_connection.has_alive_pod_server()
                && pod_connection.has_event_loop())
            || !self.connections.pod_host_is_connected(pod_connection)
        {
            return Ok(());
        }

        let host = pod_connection.host();
        // Recreation can move this connection after host admission.
        // Only use the host whose repair budget admitted this attempt.
        if host_connection::HostKey::from_host(&host) != *admitted_host {
            return Ok(());
        }
        let executor = self.host_executor(&host)?;
        let pod_name = PodName(pod_connection.key().pod_name().to_string());
        let record = {
            let conn = self.db.lock().unwrap();
            db::get_pod(
                &conn,
                pod_connection.key().repo_path(),
                pod_connection.key().pod_name(),
            )?
        };
        let pod_id = match record.as_ref() {
            Some(record) => compatibility::pod_id(record)?,
            None => crate::pod_metadata::pod_id(&pod_name, pod_connection.key().repo_path())?,
        };
        let compose_project = record
            .as_ref()
            .map(|record| self.compose_project_from_record(record, &host))
            .transpose()?
            .flatten();
        let backend_container = match (compose_project.as_ref(), record.as_ref()) {
            (Some(project), Some(record)) => {
                project.one_service_container(&record.agent_service)?
            }
            (None, Some(record)) => {
                if record.container_id.is_empty() {
                    pod_id.as_str().to_string()
                } else {
                    record.container_id.clone()
                }
            }
            (None, None) => pod_id.as_str().to_string(),
            (Some(_), None) => unreachable!("compose project requires a pod record"),
        };
        if pod_connection.validate_pod_before_git_tunnel_repair() {
            match executor.status(&backend_container)? {
                PodStatus::Starting => {
                    panic!("container backend returned a daemon-only startup status")
                }
                PodStatus::Running => {
                    pod_connection.mark_pod_validated_for_git_tunnel_repair();
                }
                PodStatus::Gone
                | PodStatus::Stopped
                | PodStatus::Stopping
                | PodStatus::Deleting
                | PodStatus::Broken => {
                    pod_connection.stop_events();
                    pod_connection.pause_pod_repair();
                    return Ok(());
                }
                PodStatus::Disconnected => {
                    return Err(anyhow::anyhow!("pod '{pod_id}' status is disconnected"));
                }
            }
        }
        let backend_container = if let Some(record) = record
            .as_ref()
            .filter(|record| record.protocol == db::PodProtocol::Legacy)
        {
            let lifecycle = self
                .lifecycle_locks
                .for_pod(Path::new(&record.repo_path), &record.name);
            let Ok(_lease) = lifecycle.lease.clone().try_lock_owned() else {
                return Ok(());
            };
            block_on(self.resolve_legacy_record(record))?.container_id
        } else {
            backend_container
        };
        if !pod_connection.git_tunnel_is_alive() {
            pod_connection.remove_git_tunnel();
            let target = format!("127.0.0.1:{}", self.localhost_server_port);
            let tunnel = block_on(crate::tunnel::try_start_tunnel(
                &executor,
                &backend_container,
                &target,
                &self.client_route(
                    pod_connection.key().repo_path(),
                    pod_connection.key().pod_name(),
                )?,
            ))?;
            pod_connection.install_repaired_git_tunnel(tunnel, repair_epoch);
        }
        if !pod_connection.has_alive_pod_server() {
            let record = record
                .as_ref()
                .context("pod removed during connection repair")?;
            let serve_port = read_container_server_port(&executor, &backend_container)?;
            let proxy = block_on(crate::exec_proxy::start_pod_http_proxy_in_container(
                executor.clone(),
                backend_container.clone(),
                serve_port,
            ))?;
            let handles = if pod_connection.has_forwarded_ports() {
                None
            } else {
                Some(setup_port_forwarding(
                    &self.db,
                    &executor,
                    &backend_container,
                    record.id,
                    &[],
                    &HashMap::new(),
                    &None,
                    if record.agent_service.is_empty() {
                        None
                    } else {
                        Some(&record.agent_service)
                    },
                    compose_project.as_ref().map(crate::compose::Project::model),
                    compose_project.as_ref(),
                )?)
            };
            pod_connection.install_repaired_routes(proxy, handles, repair_epoch);
        }
        self.connections
            .ensure_repaired_event_loop(pod_connection, repair_epoch);
        Ok(())
    }

    fn restore_processing_pods(&self) -> Result<()> {
        let pods = db::list_pods_by_status(&self.db.lock().unwrap(), db::PodStatus::Ready)?;
        for pod in pods.into_iter().filter(|pod| pod.agent_processing) {
            if let Err(error) = self.restore_processing_pod(&pod) {
                let name = &pod.name;
                let repo = &pod.repo_path;
                log::warn!("cannot restore processing pod '{name}' in '{repo}': {error:#}");
            }
        }
        Ok(())
    }

    fn restore_processing_pod(&self, pod: &db::PodRecord) -> Result<()> {
        let host: Host = serde_json::from_str(&pod.host)?;
        let host = host.resolve_docker_engine()?;
        let lifecycle = self
            .lifecycle_locks
            .for_pod(Path::new(&pod.repo_path), &pod.name);
        let _lease = lifecycle
            .lease
            .clone()
            .try_lock_owned()
            .context("pod lifecycle is busy during restoration")?;
        let connection = self.configure_pod_connection_ssh_agent(
            &PodName(pod.name.clone()),
            Path::new(&pod.repo_path),
            &host,
            &pod.token,
        )?;
        connection.restore_agent_processing();
        connection.enable_git_tunnel_supervision();
        self.connections.get_or_create_host(&host)?.request_probe();
        Ok(())
    }

    /// The unix socket that engine CLI invocations (builds, inspects)
    /// should target for this host, if any.  Localhost Docker pins the
    /// daemon-resolved socket; localhost Podman uses the client's own
    /// default resolution; SSH Podman goes through the per-connection
    /// `PodmanSshProxy`; SSH Docker uses its native `ssh://` transport.
    ///
    /// The proxy socket lives only as long as the connection, so
    /// callers must keep `conn` alive while they use the returned path.
    fn engine_cli_socket(&self, conn: &host_connection::HostConnection) -> Result<Option<PathBuf>> {
        match conn {
            host_connection::HostConnection::Localhost(local) => match local.engine() {
                ContainerEngine::Docker => Ok(Some(default_docker_socket())),
                ContainerEngine::Podman => Ok(None),
                ContainerEngine::Auto => {
                    panic!("container engine auto remained after resolve")
                }
            },
            host_connection::HostConnection::Ssh(ssh) => match ssh.engine() {
                ContainerEngine::Docker => Ok(None),
                ContainerEngine::Podman => {
                    Ok(Some(ssh.podman_proxy()?.socket_path().to_path_buf()))
                }
                ContainerEngine::Auto => {
                    panic!("container engine auto remained after resolve")
                }
            },
            host_connection::HostConnection::Kubernetes(_) => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_pod_server_route(
        &self,
        pod_connection: &Arc<PodConnection>,
        executor: &crate::executor::Executor,
        pod_id: &crate::executor::PodId,
        agent_container: Option<&str>,
        host: &Host,
        token: &str,
        container_repo_path: &Path,
        pod_name: &str,
        local_env_vars: &HashMap<String, String>,
        repair_server: bool,
    ) -> Result<(PodEndpoint, bool)> {
        let mut route_changed = false;
        if !pod_connection.has_alive_pod_server()
            || agent_container.is_some_and(|container| {
                pod_connection.pod_server_targets_different_container(container)
            })
        {
            pod_connection.remove_pod_server();
            route_changed = true;
        }

        let backend_container = agent_container.unwrap_or(pod_id.as_str());
        let start_proxy = || async {
            let serve_port = read_container_server_port_async(executor, backend_container)
                .await
                .context("reading server-port file for existing pod")?;
            let proxy = match agent_container {
                Some(container) => {
                    (crate::exec_proxy::start_pod_http_proxy_in_container(
                        executor.clone(),
                        container.to_string(),
                        serve_port,
                    ))
                    .await
                }
                None => {
                    (crate::exec_proxy::start_pod_http_proxy(
                        executor.clone(),
                        pod_id.clone(),
                        serve_port,
                    ))
                    .await
                }
            }
            .context("starting exec proxy for existing pod")?;
            pod_connection.set_pod_server(host.clone(), token.to_string(), proxy)
        };

        let mut endpoint = match pod_connection.endpoint() {
            Some(endpoint) => endpoint,
            None => {
                route_changed = true;
                match start_proxy().await {
                    Ok(endpoint) => endpoint,
                    Err(proxy_error) if repair_server => {
                        log::debug!(
                            "starting exec proxy for existing pod failed before server repair: {proxy_error:#}"
                        );
                        start_container_server_async(
                            executor,
                            backend_container,
                            container_repo_path,
                            pod_name,
                            local_env_vars,
                            token,
                            None,
                        )
                        .await?;
                        start_proxy().await?
                    }
                    Err(proxy_error) => return Err(proxy_error),
                }
            }
        };

        if repair_server {
            if let Err(e) = pod_connection.probe_async().await {
                log::debug!("existing pod server route failed its probe: {e:#}");
                pod_connection.remove_pod_server();
                start_container_server_async(
                    executor,
                    backend_container,
                    container_repo_path,
                    pod_name,
                    local_env_vars,
                    token,
                    None,
                )
                .await?;
                endpoint = start_proxy().await?;
                route_changed = true;
            }
        }

        Ok((endpoint, route_changed))
    }

    /// Reconnect to an existing pod that is recorded in the database.
    ///
    /// Only a backend-confirmed Gone status means the DB row is stale.
    /// Transport failures are preserved so temporary host outages do not
    /// make an existing pod disappear from `rumpel list`.
    #[allow(clippy::too_many_arguments)]
    async fn reconnect_pod_async(
        &self,
        pod_name: &PodName,
        repo_path: &Path,
        docker_host: &Host,
        devcontainer: &DevContainer,
        local_env_vars: &HashMap<String, String>,
        record: &db::PodRecord,
        options: ReconnectOptions,
    ) -> ReconnectPodResult {
        if record.protocol == db::PodProtocol::MultiClient
            && record.container_id.is_empty()
            && !matches!(docker_host, Host::Kubernetes { .. })
        {
            return ReconnectPodResult::Unavailable(anyhow::anyhow!(
                "pod creation did not record a container identity. Delete or recreate the pod"
            ));
        }
        if let Err(error) = self
            .configure_pod_connection_ssh_agent_async(
                pod_name,
                repo_path,
                docker_host,
                &record.token,
            )
            .await
        {
            return ReconnectPodResult::Unavailable(error.context("configuring SSH agent"));
        }

        if let Err(e) = gateway::install_host_hooks(repo_path) {
            return ReconnectPodResult::Unavailable(e);
        }

        let container_repo_path = devcontainer.container_repo_path(repo_path);
        match docker_host {
            Host::Kubernetes {
                context, namespace, ..
            } => {
                let pod_id = match compatibility::pod_id(record) {
                    Ok(id) => id,
                    Err(error) => return ReconnectPodResult::Unavailable(error),
                };
                let executor = match self.host_executor_async(docker_host).await {
                    Ok(executor) => executor,
                    Err(e) => return ReconnectPodResult::Unavailable(e),
                };
                let status = match executor.status_async(&pod_id).await {
                    Ok(status) => status,
                    Err(e) => return ReconnectPodResult::Unavailable(e),
                };
                match status {
                    PodStatus::Starting => {
                        panic!("container backend returned a daemon-only startup status")
                    }
                    PodStatus::Running => {}
                    PodStatus::Gone => {
                        return ReconnectPodResult::Gone(anyhow::anyhow!(
                            "k8s pod '{pod_id}' not found"
                        ));
                    }
                    PodStatus::Stopped
                    | PodStatus::Disconnected
                    | PodStatus::Stopping
                    | PodStatus::Deleting
                    | PodStatus::Broken => {
                        return ReconnectPodResult::Unavailable(anyhow::anyhow!(
                            "k8s pod is not running (status: {status:?})"
                        ));
                    }
                }
                let result = self
                    .reconnect_k8s(
                        pod_name,
                        repo_path,
                        docker_host,
                        context,
                        namespace,
                        &executor,
                        &pod_id,
                        &container_repo_path,
                        local_env_vars,
                        record,
                        options.repair_pod_server,
                    )
                    .await;
                let result = match result {
                    Ok(result) => result,
                    Err(e) => return ReconnectPodResult::Unavailable(e),
                };
                ReconnectPodResult::Connected(Box::new(result))
            }
            Host::Localhost { .. } | Host::Ssh { .. } => {
                // Keep the connection alive across the reconnect: a
                // podman ssh proxy socket dies with the connection.
                let host_conn = match self.connections.get_or_create_host(docker_host) {
                    Ok(conn) => conn,
                    Err(e) => return ReconnectPodResult::Unavailable(e),
                };
                let docker_socket = match self.engine_cli_socket(&host_conn) {
                    Ok(socket) => socket,
                    Err(e) => return ReconnectPodResult::Unavailable(e),
                };
                let executor = match crate::executor::Executor::new_async(&host_conn).await {
                    Ok(executor) => executor,
                    Err(e) => return ReconnectPodResult::Unavailable(e),
                };
                let pod_id = match compatibility::pod_id(record) {
                    Ok(id) => id,
                    Err(error) => return ReconnectPodResult::Unavailable(error),
                };
                let compose_project = match self.compose_project_from_record(record, docker_host) {
                    Ok(project) => project,
                    Err(error) => return ReconnectPodResult::Unavailable(error),
                };
                let agent_container = match compose_project.as_ref() {
                    Some(project) => match project
                        .service_containers_async(&record.agent_service)
                        .await
                    {
                        Ok(containers) => match containers.as_slice() {
                            [container] => container.clone(),
                            [] => {
                                return ReconnectPodResult::Gone(anyhow::anyhow!(
                                    "compose agent service '{}' has no container",
                                    record.agent_service
                                ));
                            }
                            _ => {
                                return ReconnectPodResult::Unavailable(anyhow::anyhow!(
                                    "compose agent service '{}' has {} containers; expected exactly one",
                                    record.agent_service,
                                    containers.len()
                                ));
                            }
                        },
                        Err(e) => return ReconnectPodResult::Unavailable(e),
                    },
                    None => {
                        if record.container_id.is_empty() {
                            pod_id.as_str().to_string()
                        } else {
                            record.container_id.clone()
                        }
                    }
                };
                let status = match executor.status_async(&agent_container).await {
                    Ok(status) => status,
                    Err(e) => return ReconnectPodResult::Unavailable(e),
                };
                if status == PodStatus::Gone {
                    return ReconnectPodResult::Gone(anyhow::anyhow!(
                        "container '{pod_id}' not found"
                    ));
                }
                let forward_ports = devcontainer.forward_ports.clone().unwrap_or_default();
                let ports_attributes = devcontainer.ports_attributes.clone().unwrap_or_default();
                let other_ports_attributes = devcontainer.other_ports_attributes.clone();
                match self
                    .reconnect_docker(
                        pod_name,
                        repo_path,
                        docker_host,
                        &executor,
                        &agent_container,
                        status,
                        docker_socket,
                        &container_repo_path,
                        local_env_vars,
                        &forward_ports,
                        &ports_attributes,
                        &other_ports_attributes,
                        compose_project.as_ref(),
                        record,
                        options,
                    )
                    .await
                {
                    Ok(result) => ReconnectPodResult::Connected(Box::new(result)),
                    Err(e) => ReconnectPodResult::Unavailable(e),
                }
            }
        }
    }

    fn validate_connect_status(
        pod_name: &str,
        status: db::PodStatus,
        protocol: db::PodProtocol,
    ) -> Result<()> {
        match status {
            db::PodStatus::Ready | db::PodStatus::Error => Ok(()),
            db::PodStatus::Initializing => match protocol {
                db::PodProtocol::Legacy => Ok(()),
                db::PodProtocol::MultiClient => Err(anyhow::anyhow!("pod '{pod_name}' is still initializing. Refresh with list --sync after creation finishes")),
            },
            db::PodStatus::Stopping => Err(anyhow::anyhow!("pod '{pod_name}' is stopping")),
            db::PodStatus::Deleting => Err(anyhow::anyhow!("pod '{pod_name}' is being deleted")),
            db::PodStatus::DeleteFailed => {
                Err(anyhow::anyhow!("pod '{pod_name}' could not be deleted"))
            }
        }
    }

    async fn connect_pod_impl_async(&self, request: ConnectPodRequest) -> Result<()> {
        let ConnectPodRequest {
            pod_name,
            repo_path,
            client_context,
        } = request;
        let pod_name = PodName::new(pod_name).map_err(anyhow::Error::msg)?;
        let record = {
            let conn = self.db.lock().unwrap();
            db::get_pod(&conn, &repo_path, &pod_name.0)?
                .with_context(|| format!("pod '{}' not found", pod_name.0))?
        };
        self.validate_pod_scope(&record, &repo_path, client_context.host)?;
        Self::validate_connect_status(&pod_name.0, record.status, record.protocol)?;
        let host: Host =
            serde_json::from_str(&record.host).context("parsing stored host for pod")?;
        let host = host
            .resolve_docker_engine()
            .context("resolving container engine for pod")?;
        self.configure_pod_connection_ssh_agent_async(&pod_name, &repo_path, &host, &record.token)
            .await
            .context("configuring SSH agent")?;

        let local_env_vars = deserialize_local_env(&record.local_env)?;
        let devcontainer = compatibility::parse_devcontainer(&record)?;

        let host_connection = self
            .connections
            .ensure_host_async(&host)
            .await
            .with_context(|| format!("establishing host connection for pod '{}'", pod_name.0))?;
        if let Some(connection) = self.connections.pod(&repo_path, &pod_name.0) {
            match connection.probe_async().await {
                Ok(()) if !record.compose_config.is_empty() => {}
                Ok(()) => {
                    connection.enable_git_tunnel_supervision();
                    self.connections.ensure_event_loop(&connection);
                    let needs_git_tunnel = !connection.git_tunnel_is_alive();
                    let needs_forwarded_ports = !connection.has_forwarded_ports();
                    if needs_git_tunnel || needs_forwarded_ports {
                        let executor = crate::executor::Executor::new_async(&host_connection)
                            .await
                            .context("opening host connection for pod resources")?;
                        let pod_id = compatibility::pod_id(&record)?;
                        let compose_project = self.compose_project_from_record(&record, &host)?;
                        let agent_container = match compose_project.as_ref() {
                            Some(project) => {
                                project
                                    .one_service_container_async(&record.agent_service)
                                    .await?
                            }
                            None => {
                                if record.container_id.is_empty() {
                                    pod_id.as_str().to_string()
                                } else {
                                    record.container_id.clone()
                                }
                            }
                        };
                        let agent_container = if record.protocol == db::PodProtocol::Legacy {
                            self.resolve_legacy_record(&record).await?.container_id
                        } else {
                            agent_container
                        };
                        if needs_git_tunnel {
                            self.ensure_git_tunnel_async(&connection, &executor, &agent_container)
                                .await
                                .context("restoring git tunnel")?;
                        }
                        if needs_forwarded_ports {
                            let forward_ports =
                                devcontainer.forward_ports.clone().unwrap_or_default();
                            let ports_attributes =
                                devcontainer.ports_attributes.clone().unwrap_or_default();
                            let other_ports_attributes =
                                devcontainer.other_ports_attributes.clone();

                            let handles = setup_port_forwarding_async(
                                &self.db,
                                &executor,
                                &agent_container,
                                record.id,
                                &forward_ports,
                                &ports_attributes,
                                &other_ports_attributes,
                                if record.agent_service.is_empty() {
                                    None
                                } else {
                                    Some(record.agent_service.as_str())
                                },
                                compose_project.as_ref().map(crate::compose::Project::model),
                                compose_project.as_ref(),
                            )
                            .await?;

                            connection.set_forwarded_ports(handles);
                        }
                    }
                    return Ok(());
                }
                Err(e) => {
                    log::warn!("pod probe for '{}' failed: {e:#}", pod_name.0);
                    self.connections.prepare_pod_server_repair(&connection);
                }
            }
        }

        let result = match self
            .reconnect_pod_async(
                &pod_name,
                &repo_path,
                &host,
                &devcontainer,
                &local_env_vars,
                &record,
                ReconnectOptions {
                    repair_pod_server: true,
                    start_stopped: false,
                },
            )
            .await
        {
            ReconnectPodResult::Connected(_) => Ok(()),
            ReconnectPodResult::Gone(e) => Err(e.context(format!("pod '{}' is gone", pod_name.0))),
            ReconnectPodResult::Unavailable(e) => {
                Err(e.context(format!("connecting to pod '{}' failed", pod_name.0)))
            }
        };
        drop(host_connection);
        result
    }

    /// Reconnect to an existing k8s pod.
    #[allow(clippy::too_many_arguments)]
    async fn reconnect_k8s(
        &self,
        pod_name: &PodName,
        repo_path: &Path,
        docker_host: &Host,
        _context: &str,
        _namespace: &str,
        executor: &crate::executor::Executor,
        pod_id: &crate::executor::PodId,
        container_repo_path: &Path,
        local_env_vars: &HashMap<String, String>,
        record: &db::PodRecord,
        repair_pod_server: bool,
    ) -> Result<LaunchResult> {
        let bound = self.resolve_legacy_record(record).await?;
        let record = &bound;
        let token = record.token.clone();
        let pod_connection = self
            .configure_pod_connection_ssh_agent_async(pod_name, repo_path, docker_host, &token)
            .await?;

        self.ensure_git_tunnel_async(&pod_connection, executor, pod_id.as_str())
            .await
            .context("starting tunnel to existing k8s pod")?;

        let (endpoint, pod_server_route_changed) = self
            .ensure_pod_server_route(
                &pod_connection,
                executor,
                pod_id,
                None,
                docker_host,
                &token,
                container_repo_path,
                &pod_name.0,
                local_env_vars,
                repair_pod_server,
            )
            .await?;
        let container_url = endpoint.url.clone();
        if pod_server_route_changed {
            self.cleanup_codex_runtime_async(repo_path, &pod_name.0)
                .await;
        }

        // Readiness check: PodClient::new polls /events.
        let _pod = PodClient::new_async(&container_url, &token).await?;

        {
            let conn = self.db.lock().unwrap();
            db::update_pod_status(&conn, record.id, db::PodStatus::Ready)?;
        }
        self.emit_status_changed(repo_path, &pod_name.0);

        // Re-establish forwarded ports from DB only if the daemon
        // doesn't already hold live forwards for this pod.  Replacing
        // the handles during repeated connection setup would break TCP
        // connections users have open against them.
        if !pod_connection.has_forwarded_ports() {
            let handles = setup_port_forwarding_async(
                &self.db,
                executor,
                pod_id.as_str(),
                record.id,
                &[],
                &std::collections::HashMap::new(),
                &None,
                None,
                None,
                None,
            )
            .await?;

            pod_connection.set_forwarded_ports(handles);
        }

        self.connections.ensure_event_loop(&pod_connection);

        Ok(LaunchResult {
            container_id: ContainerId(pod_id.as_str().to_string()),
            docker_socket: None,
            host: docker_host.clone(),
            image_built: false,
            container_url,
            container_token: token,
            container_repo_path: container_repo_path.to_path_buf(),
        })
    }

    /// Reconnect to an existing Docker container.
    #[allow(clippy::too_many_arguments)]
    async fn reconnect_docker(
        &self,
        pod_name: &PodName,
        repo_path: &Path,
        docker_host: &Host,
        executor: &crate::executor::Executor,
        agent_container: &str,
        status: PodStatus,
        docker_socket: Option<PathBuf>,
        container_repo_path: &Path,
        local_env_vars: &HashMap<String, String>,
        forward_ports: &[devcontainer::Port],
        ports_attributes: &HashMap<String, devcontainer::PortAttributes>,
        other_ports_attributes: &Option<devcontainer::PortAttributes>,
        compose_project: Option<&crate::compose::Project>,
        record: &db::PodRecord,
        options: ReconnectOptions,
    ) -> Result<LaunchResult> {
        let legacy_record;
        let agent_container = if record.protocol == db::PodProtocol::Legacy {
            legacy_record = self.resolve_legacy_record(record).await?;
            legacy_record.container_id.as_str()
        } else {
            agent_container
        };
        // A failed restart may leave a running container without its server.
        // The Git checkpoint is required regardless of the container's state.
        if record.protocol == db::PodProtocol::MultiClient && record.status == db::PodStatus::Error
        {
            let (metadata, _) = executor.read_manifest(agent_container).await?;
            metadata.validate(&record.repo_name, &record.name)?;
            if metadata.token != record.token || !metadata.git_initialized {
                return Err(anyhow::anyhow!(
                    "Initial Git setup did not finish. Recreate the pod before restarting it."
                ));
            }
        }
        let was_stopped = match status {
            PodStatus::Starting => {
                panic!("container backend returned a daemon-only startup status")
            }
            PodStatus::Running => false,
            PodStatus::Stopped if options.start_stopped => true,
            PodStatus::Stopped => {
                return Err(anyhow::anyhow!(
                    "pod '{}' is stopped. Use 'rumpel enter {}' to start it",
                    pod_name.0,
                    pod_name.0
                ));
            }
            PodStatus::Gone => {
                return Err(anyhow::anyhow!("container '{agent_container}' not found"));
            }
            PodStatus::Disconnected
            | PodStatus::Stopping
            | PodStatus::Deleting
            | PodStatus::Broken => {
                return Err(anyhow::anyhow!(
                    "pod '{}' is not available (status: {status:?})",
                    pod_name.0
                ));
            }
        };
        if was_stopped {
            match compose_project {
                Some(project) => project.start_async().await?,
                None => executor.start_async(agent_container).await?,
            }
            if executor.status_async(agent_container).await? != PodStatus::Running {
                if compose_project.is_some() {
                    return Err(anyhow::anyhow!(
                        "compose agent service '{}' exited instead of staying running; configure a long-running command or set overrideCommand to true",
                        record.agent_service
                    ));
                }
                return Err(anyhow::anyhow!(
                    "container did not remain running after start"
                ));
            }
        }
        if record.protocol == db::PodProtocol::MultiClient {
            if let Some(project) = compose_project {
                project
                    .inject_rumpel_into_sidecars_async(&record.agent_service)
                    .await?;
            }
        }

        let token = record.token.clone();
        let pod_connection = self
            .configure_pod_connection_ssh_agent_async(pod_name, repo_path, docker_host, &token)
            .await?;

        if was_stopped {
            pod_connection.remove_pod_server();
        }

        // Tunnel must come up before container-serve: the latter runs
        // git fetch during its startup and needs the host reachable.
        // If the container was stopped, the tunnel-server inside it is
        // gone even if the mux task hasn't noticed yet, so always start
        // fresh in that case.
        if was_stopped {
            pod_connection.remove_git_tunnel();
        }
        let server_missing = self
            .ensure_git_tunnel_async(&pod_connection, executor, agent_container)
            .await
            .context("starting tunnel to existing docker container")?;

        if was_stopped || server_missing {
            start_container_server_async(
                executor,
                agent_container,
                container_repo_path,
                &pod_name.0,
                local_env_vars,
                &token,
                None,
            )
            .await?;
        }

        let (endpoint, pod_server_route_changed) = self
            .ensure_pod_server_route(
                &pod_connection,
                executor,
                &compatibility::pod_id(record)?,
                Some(agent_container),
                docker_host,
                &token,
                container_repo_path,
                &pod_name.0,
                local_env_vars,
                record.status != db::PodStatus::Error
                    && (options.repair_pod_server || compose_project.is_some()),
            )
            .await?;
        let container_url = endpoint.url.clone();
        if pod_server_route_changed {
            self.cleanup_codex_runtime_async(repo_path, &pod_name.0)
                .await;
        }

        let _pod = PodClient::new_async(&container_url, &token).await?;

        {
            let conn = self.db.lock().unwrap();
            db::update_pod_status(&conn, record.id, db::PodStatus::Ready)?;
        }
        self.emit_status_changed(repo_path, &pod_name.0);

        // Set up port forwarding for an existing container.  Skip if
        // handles for this pod are already held; replacing them during
        // repeated connection setup would break live TCP connections.
        // Even when the devcontainer
        // declares no `forwardPorts`, the DB may carry rows from
        // `rumpel forward-port`, so let `setup_port_forwarding`
        // discover them.
        if let Some(project) = compose_project {
            let saved_ports = {
                let conn = self.db.lock().unwrap();
                db::list_forwarded_ports(&conn, record.id)?
            };
            let mut expected_containers = Vec::with_capacity(saved_ports.len());
            for saved in &saved_ports {
                expected_containers.push(
                    forwarding_container_async(
                        &saved.service,
                        agent_container,
                        Some(record.agent_service.as_str()),
                        Some(project),
                    )
                    .await?,
                );
            }
            if !pod_connection.forwarded_ports_target_containers_match(&expected_containers) {
                pod_connection.remove_forwarded_ports();
            }
        }
        if !pod_connection.has_forwarded_ports() {
            let handles = setup_port_forwarding_async(
                &self.db,
                executor,
                agent_container,
                record.id,
                forward_ports,
                ports_attributes,
                other_ports_attributes,
                if record.agent_service.is_empty() {
                    None
                } else {
                    Some(record.agent_service.as_str())
                },
                compose_project.map(crate::compose::Project::model),
                compose_project,
            )
            .await?;

            pod_connection.set_forwarded_ports(handles);
        }

        self.connections.ensure_event_loop(&pod_connection);

        Ok(LaunchResult {
            container_id: ContainerId(agent_container.to_string()),
            // Clients reuse this socket only for localhost Docker.  The
            // SSH Podman proxy socket is daemon-internal; clients dial
            // their own proxy.
            docker_socket: match docker_host {
                Host::Localhost { .. } => docker_socket,
                Host::Ssh { .. } | Host::Kubernetes { .. } => None,
            },
            host: docker_host.clone(),
            image_built: false,
            container_url,
            container_token: token,
            container_repo_path: container_repo_path.to_path_buf(),
        })
    }

    /// Launch a pod on Kubernetes, given an already-prepared image.
    ///
    /// Image resolution (`resolve_image` + `build_prepared_image`), the
    /// gateway setup, and the `GitSetupParams` are all decided by
    /// `launch_pod_impl` so the prebuilt/fork path can short-circuit
    /// them on both hosts.  This function only owns the k8s-specific
    /// pod creation: create the container, start the exec proxy, start
    /// the git tunnel, start container-serve, wait for readiness,
    /// upload bind mounts, mark ready, set up user-facing port
    /// forwards.  It mirrors the `do_create_and_setup` closure in the
    /// docker path of `launch_pod_impl` and must be kept in sync with
    /// it by hand.
    #[allow(clippy::too_many_arguments)]
    async fn launch_pod_k8s(
        &self,
        protocol: db::PodProtocol,
        pod_name: &PodName,
        repo_path: &Path,
        docker_host: &Host,
        devcontainer: &DevContainer,
        image: &str,
        image_built: bool,
        git_setup: &GitSetupParams,
        local_env_vars: &HashMap<String, String>,
        raw_devcontainer_json: &str,
        progress_tx: &std::sync::mpsc::Sender<crate::image::OutputLine>,
        restoration: Option<CreationRestore<'_>>,
    ) -> Result<LaunchResult> {
        let (node_selector, tolerations) = match docker_host {
            Host::Kubernetes {
                node_selector,
                tolerations,
                ..
            } => (node_selector.clone(), tolerations.clone()),
            _ => unreachable!("launch_pod_k8s called with non-Kubernetes host"),
        };

        let container_repo_path = devcontainer.container_repo_path(repo_path);

        let exec_pod_id = compatibility::creation_id(protocol, pod_name, repo_path)?;
        let executor = self.host_executor_async(docker_host).await?;

        let token = SharedGitServerState::generate_token();

        let mut stored = devcontainer.clone();
        stored.workspace_folder = Some(container_repo_path.display().to_string());
        let runtime_json = match protocol {
            db::PodProtocol::Legacy => raw_devcontainer_json.to_string(),
            db::PodProtocol::MultiClient => serde_json::to_string(&stored)?,
        };
        // Cancellation can arrive before the backend replies, so the initial
        // record must already identify the checkout authorized to delete it.
        let checkout_id = self.client_id(repo_path)?;
        let store_id = crate::pod_metadata::ref_store_id(repo_path)?;
        let local_env_json = serialize_local_env(local_env_vars);
        let pod_id = {
            let mut conn = self.db.lock().unwrap();
            let transaction = conn.transaction()?;
            let pod_id = db::create_pod_with_compose_protocol(
                &transaction,
                repo_path,
                &pod_name.0,
                docker_host,
                &token,
                image,
                &runtime_json,
                "",
                "",
                &local_env_json,
                protocol,
            )?;
            transaction.execute(
                "UPDATE pods SET checkout_id = ?, store_id = ? WHERE id = ?",
                rusqlite::params![checkout_id, store_id, i64::from(pod_id)],
            )?;
            transaction.commit()?;
            pod_id
        };

        self.emit_status_changed(repo_path.as_ref(), &pod_name.0);

        let mark_error = |e: anyhow::Error| -> anyhow::Error {
            if let Ok(conn) = self.db.lock() {
                let _ = db::update_pod_status(&conn, pod_id, db::PodStatus::Error);
            }
            self.emit_status_changed(repo_path.as_ref(), &pod_name.0);
            e
        };
        let pod_connection = self
            .configure_pod_connection_ssh_agent_async(pod_name, repo_path, docker_host, &token)
            .await
            .map_err(&mark_error)?;

        let mut bind_sources = Vec::new();
        let mut spec = build_k8s_pod_spec(
            pod_name,
            image,
            repo_path,
            devcontainer,
            node_selector,
            tolerations,
            &progress_tx.clone(),
            &mut bind_sources,
        )
        .map_err(&mark_error)?;

        progress_tx
            .send(OutputLine::Stderr("creating container...".into()))
            .ok();
        spec.labels
            .insert(crate::executor::LABEL_CREATION.into(), creation::id(&token));
        let intent = creation::CreateIntent::new(repo_path, &pod_name.0, docker_host, &token)?;
        let backend_container_id = executor
            .launch_async(&exec_pod_id, spec)
            .await
            .map_err(|e| mark_error(e.context("creating k8s pod")))?;
        intent.confirmed()?;
        self.container_ids.lock().unwrap().ids.insert(
            (repo_path.to_path_buf(), pod_name.0.clone()),
            backend_container_id,
        );

        if protocol == db::PodProtocol::Legacy {
            let record = db::get_pod_by_id_internal(&self.db.lock().unwrap(), pod_id)?
                .context("legacy pod record missing")?;
            self.bind_legacy_checkout(&record)?;
            crate::pod_metadata::claim_legacy_refs(
                repo_path,
                docker_host,
                &pod_name.0,
                &creation::id(&token),
            )?;
        }
        // Start exec tunnel so the container can reach the git HTTP
        // server on a loopback port.  Must be up before container-serve
        // starts, because container-serve clones the repo at startup.
        self.ensure_git_tunnel_async(&pod_connection, &executor, exec_pod_id.as_str())
            .await
            .map_err(|e| mark_error(e.context("starting tunnel to k8s pod")))?;

        // Setup reports progress before the state greeting, so slow git and
        // lifecycle commands remain observable while launch waits for readiness.
        progress_tx
            .send(OutputLine::Stderr("starting container server...".into()))
            .ok();
        start_container_server_async(
            &executor,
            exec_pod_id.as_str(),
            &container_repo_path,
            &pod_name.0,
            local_env_vars,
            &token,
            Some(git_setup),
        )
        .await
        .map_err(mark_error)?;

        // Container-serve picks its port at startup and writes it to
        // /opt/rumpelpod/server-port; read it before building the
        // exec proxy so the per-connection `rumpel tcp-proxy` targets
        // the right loopback port.
        let serve_port = read_container_server_port_async(&executor, exec_pod_id.as_str())
            .await
            .map_err(|e| mark_error(e.context("reading server-port file from new k8s pod")))?;
        let proxy = (crate::exec_proxy::start_pod_http_proxy(
            executor.clone(),
            exec_pod_id.clone(),
            serve_port,
        ))
        .await
        .map_err(|e| mark_error(e.context("starting exec proxy for container-serve")))?;
        let endpoint = pod_connection
            .set_pod_server(docker_host.clone(), token.clone(), proxy)
            .map_err(&mark_error)?;
        let container_url = endpoint.url.clone();

        let progress_for_wait = progress_tx.clone();
        let pod = PodClient::wait_and_connect(&container_url, &token, |msg| {
            let _ = progress_for_wait.send(OutputLine::Stderr(msg.to_string()));
        })
        .await
        .map_err(mark_error)?;

        // Populate bind mount volumes with data from the local machine.
        upload_bind_mounts(&pod, &bind_sources)
            .await
            .map_err(|e| mark_error(e.context("populating bind mount volumes")))?;

        if let Some(restoration) = restoration {
            restoration
                .restore(&pod, &executor, exec_pod_id.as_str(), &container_repo_path)
                .await
                .map_err(&mark_error)?;
        }

        {
            let conn = self.db.lock().unwrap();
            db::update_pod_status(&conn, pod_id, db::PodStatus::Ready)?;
        }
        self.emit_status_changed(repo_path, &pod_name.0);

        // Set up exec-proxy listeners for devcontainer forwardPorts.
        let forward_ports = devcontainer.forward_ports.as_deref().unwrap_or(&[]);
        let ports_attributes = devcontainer
            .ports_attributes
            .as_ref()
            .cloned()
            .unwrap_or_default();
        let other_ports_attributes = &devcontainer.other_ports_attributes;

        let handles = {
            setup_port_forwarding_async(
                &self.db,
                &executor,
                exec_pod_id.as_str(),
                pod_id,
                forward_ports,
                &ports_attributes,
                other_ports_attributes,
                None,
                None,
                None,
            )
            .await?
        };
        pod_connection.set_forwarded_ports(handles);
        self.connections.ensure_event_loop(&pod_connection);

        Ok(LaunchResult {
            container_id: ContainerId(exec_pod_id.as_str().to_string()),
            docker_socket: None,
            host: docker_host.clone(),
            image_built,
            container_url,
            container_token: token,
            container_repo_path: container_repo_path.to_path_buf(),
        })
    }

    async fn forget_gone_pod(&self, repo_path: &Path, pod_name: &str) -> Result<()> {
        self.connections.remove_pod(repo_path, pod_name);
        self.cleanup_codex_runtime_async(repo_path, pod_name).await;
        self.container_ids
            .lock()
            .unwrap()
            .ids
            .remove(&(repo_path.to_path_buf(), pod_name.to_string()));
        let conn = self.db.lock().unwrap();
        db::delete_pod(&conn, repo_path, pod_name)?;
        Ok(())
    }

    /// Fresh-pod launch path used by `rumpel enter` and `rumpel recreate`.
    ///
    /// Resolves the devcontainer + image + git_setup from the host repo,
    /// then dispatches to `create_pod_container` for the docker/k8s
    /// creation step.  Build output lines are sent to `build_tx`; the
    /// caller drives the `ServerLaunchProgress` iterator to forward them
    /// to the client.
    async fn launch_pod_impl(
        &self,
        params: PodLaunchParams,
        build_tx: std::sync::mpsc::Sender<crate::image::OutputLine>,
        initialize_mode: InitializeMode,
        checkpoint: Option<&RecreateCheckpoint>,
    ) -> Result<LaunchResult> {
        let PodLaunchParams {
            pod_name,
            repo_path,
            devcontainer_path,
            host_branch,
            host: docker_host,
            git_identity,
            claude_cli_path,
            codex_cli_path,
            pi_cli_path,
            grok_cli_path,
            inject_system_prompt,
            description_file,
            mut local_env_vars,
            client_env,
            client_context,
        } = params;
        let scope_host = client_context.host;
        let ssh_auth_sock = client_context.ssh_auth_sock;
        let requested_host = docker_host;

        // When re-entering an existing pod, use the host it was created on
        // rather than whatever the current config resolves to.  The pod is
        // already running somewhere; reconnect to it there.
        //
        // If the pod exists in the DB, skip image builds entirely and
        // reconnect.  If the pod turns out to be gone (k8s eviction,
        // Docker removal), clean up the stale DB record and fall through
        // to a fresh create.
        {
            let existing = {
                let conn = self.db.lock().unwrap();
                db::get_pod(&conn, &repo_path, &pod_name.0)?
            };
            if let Some(existing) = existing {
                Self::validate_connect_status(&pod_name.0, existing.status, existing.protocol)?;
                self.validate_pod_scope(&existing, &repo_path, scope_host.clone())?;
                let existing_host: Host = serde_json::from_str(&existing.host)
                    .context("parsing stored host for existing pod")?;
                // Pods stored by pre-Podman versions carry
                // ContainerEngine::Auto in the DB forever, since only a
                // fresh launch resolves it before storing the host.
                // Resolve here so the LaunchResult handed back to the
                // client (which matches on a concrete engine) never
                // sees Auto for a reconnected pod.
                let existing_host = existing_host
                    .resolve_docker_engine()
                    .context("resolving container engine for existing pod")?;
                let is_compose = !existing.compose_config.is_empty();
                let status = if is_compose {
                    PodStatus::Running
                } else {
                    let pod_id = compatibility::pod_id(&existing)?;
                    self.host_executor_async(&existing_host)
                        .await?
                        .status_async(if existing.container_id.is_empty() {
                            pod_id.as_str()
                        } else {
                            &existing.container_id
                        })
                        .await
                        .with_context(|| {
                            format!("checking existing pod '{}' before reconnect", pod_name.0)
                        })?
                };
                if status == PodStatus::Gone {
                    log::warn!("existing pod is gone, will recreate");
                    self.forget_gone_pod(&repo_path, &pod_name.0).await?;
                } else {
                    let reconnect_local_env = deserialize_local_env(&existing.local_env)?;
                    let devcontainer = compatibility::parse_devcontainer(&existing)?;
                    match self
                        .reconnect_pod_async(
                            &pod_name,
                            &repo_path,
                            &existing_host,
                            &devcontainer,
                            &reconnect_local_env,
                            &existing,
                            ReconnectOptions {
                                repair_pod_server: false,
                                start_stopped: true,
                            },
                        )
                        .await
                    {
                        ReconnectPodResult::Connected(result) => return Ok(*result),
                        ReconnectPodResult::Gone(e) => {
                            log::warn!("existing pod is gone, will recreate: {e:#}");
                            if is_compose {
                                self.delete_pod_impl_async(
                                    pod_name.clone(),
                                    repo_path.clone(),
                                    true,
                                    None,
                                    PodConnectionDisposition::Remove,
                                )
                                .await?;
                            } else {
                                self.forget_gone_pod(&repo_path, &pod_name.0).await?;
                            }
                        }
                        ReconnectPodResult::Unavailable(e) => {
                            return Err(e.context(format!(
                                "reconnecting existing pod '{}' failed",
                                pod_name.0
                            )));
                        }
                    }
                }
            }
        }

        let docker_host = requested_host.resolve_container_tools()?;
        self.configure_pod_connection_ssh_agent_async(&pod_name, &repo_path, &docker_host, "")
            .await
            .context("configuring SSH agent before pod creation")?;

        match initialize_mode {
            InitializeMode::IfCreating => {
                let docker_socket = initialize_docker_socket(&docker_host);
                crate::control::phase(
                    "host initializer",
                    crate::initialize::run_async(
                        &repo_path,
                        devcontainer_path.as_deref(),
                        &pod_name.0,
                        &docker_host,
                        docker_socket.as_deref(),
                        ssh_auth_sock.as_deref(),
                        &mut local_env_vars,
                        &build_tx,
                    ),
                )
                .await?;
            }
            InitializeMode::AlreadyRun => {}
        }
        let (mut devcontainer, devcontainer_dir, used_default_image) =
            load_and_resolve_devcontainer(
                &repo_path,
                devcontainer_path.as_deref(),
                &pod_name.0,
                &local_env_vars,
            )?;
        let raw_devcontainer_json =
            DevContainer::find_raw(&repo_path, devcontainer_path.as_deref())?
                .unwrap_or_else(|| "{}".to_string());

        if docker_host.is_remote() {
            validate_bind_mount_ownership(&devcontainer)?;
        }

        if let Some(ref requirements) = devcontainer.host_requirements {
            if let Some(msg) = host_requirements_message(requirements, &docker_host) {
                build_tx.send(OutputLine::Stderr(msg)).ok();
            }
        }

        for warning in devcontainer.unsupported_field_warnings() {
            build_tx.send(OutputLine::Stderr(warning)).ok();
        }

        // Stage the embedded Dockerfile only once we are certain we
        // will build.  The tempdir is held for the rest of the
        // function so `resolve_image` can walk and read from it; it
        // drops together with `launch_pod_impl` when we return.
        let _default_image_dir = if used_default_image {
            build_tx
                .send(OutputLine::Stderr(
                    "warning: no image or build configured, building default image".into(),
                ))
                .ok();
            Some(stage_default_image(&mut devcontainer)?)
        } else {
            None
        };

        let all_mounts = devcontainer.resolved_mounts()?;
        check_no_unresolved_mount_vars(&all_mounts)?;
        let devcontainer_has_bind_mount = all_mounts
            .iter()
            .any(|mount| mount.mount_type == MountType::Bind);
        let mount_targets: Vec<String> = all_mounts.iter().map(|m| m.target.clone()).collect();
        let (mounts, bind_sources) = split_bind_mounts(
            all_mounts,
            &docker_host,
            &pod_name.0,
            db::PodProtocol::MultiClient,
        );

        let container_repo_path = devcontainer.container_repo_path(&repo_path);
        let git_dir = fs::canonicalize(repo_path.join(".git")).context("resolving .git dir")?;

        // Keep the connection alive for the whole launch: a podman ssh
        // proxy socket returned here dies with the connection.
        let host_conn = self.connections.get_or_create_host(&docker_host)?;
        let docker_socket = self.engine_cli_socket(&host_conn)?;
        let executor = crate::executor::Executor::new_async(&host_conn).await?;

        gateway::setup_gateway(&repo_path).await?;

        build_tx
            .send(OutputLine::Stderr("resolving image...".into()))
            .ok();
        let compose_source = devcontainer
            .docker_compose_file
            .as_ref()
            .map(|files| crate::compose::Source::new(files, &devcontainer_dir))
            .transpose()?;
        let (base_image, base_built, compose_model, agent_service, compose_services) = if let Some(
            source,
        ) =
            compose_source.as_ref()
        {
            if devcontainer.image.is_some() || devcontainer.has_build() {
                return Err(anyhow::anyhow!(
                    "dockerComposeFile cannot be combined with image or build in devcontainer.json"
                ));
            }
            let service = devcontainer
                .service
                .clone()
                .context("devcontainer.json with dockerComposeFile must set the agent service")?;
            let project_id = crate::pod_metadata::pod_id(&pod_name, &repo_path)?;
            let mut model = source
                .render_async(
                    project_id.as_str(),
                    &docker_host,
                    docker_socket.as_deref(),
                    ssh_auth_sock.as_deref(),
                    &client_env,
                )
                .await?;
            if docker_host.is_remote() {
                model.validate_remote_bind_mounts()?;
            }
            let selected = crate::compose::selected_services(&devcontainer, &service);
            crate::compose::validate_selected_services(&model, &service, &selected)?;
            let started_services = devcontainer
                .run_services
                .as_ref()
                .map(|_| model.services_started_with(&selected))
                .transpose()?;
            validate_declared_forward_ports(
                devcontainer.forward_ports.as_deref().unwrap_or(&[]),
                Some(&service),
                Some(&model),
                started_services.as_ref(),
            )?;
            let mut build_services = Vec::new();
            for target in model.services() {
                if model.service_has_build(&target)? {
                    build_services.push(target);
                }
            }
            build_services.sort_unstable();
            let cache_tags = model.build_cache_tags()?;
            let cache_hit = match &cache_tags {
                Some(tags) => {
                    let mut present = true;
                    for target in &build_services {
                        if !crate::image::image_exists_async(
                            &tags[target],
                            &docker_host,
                            docker_socket.as_deref(),
                        )
                        .await
                        {
                            present = false;
                            break;
                        }
                    }
                    present
                }
                None => false,
            };
            if !build_services.is_empty() && !cache_hit {
                source
                    .build_async(
                        project_id.as_str(),
                        &docker_host,
                        docker_socket.as_deref(),
                        ssh_auth_sock.as_deref(),
                        &model,
                        &repo_path,
                        &client_env,
                        &build_tx,
                    )
                    .await?;
            }
            let mut built_images = Vec::new();
            for built_service in &build_services {
                let image_hint = if cache_hit {
                    cache_tags
                        .as_ref()
                        .and_then(|tags| tags.get(built_service))
                        .map(String::as_str)
                } else {
                    model.service_image_optional(built_service)?
                };
                let image = source
                    .service_image_id_async(
                        project_id.as_str(),
                        &docker_host,
                        docker_socket.as_deref(),
                        built_service,
                        image_hint,
                    )
                    .await?;
                if !cache_hit {
                    if let Some(tag) = cache_tags.as_ref().and_then(|tags| tags.get(built_service))
                    {
                        source
                            .tag_service_image_async(
                                &docker_host,
                                docker_socket.as_deref(),
                                built_service,
                                &image,
                                tag,
                            )
                            .await?;
                    }
                }
                built_images.push((built_service.clone(), image));
            }
            for (built_service, image) in built_images {
                model.set_built_service_image(&built_service, image)?;
            }
            for published_service in model.published_port_services() {
                build_tx
                        .send(OutputLine::Stderr(format!(
                            "warning: compose service '{published_service}' publishes host ports; rumpelpod removes them, use forwardPorts instead"
                        )))
                        .ok();
            }
            let image = model.service_image(&service)?.to_string();
            (
                Image(image),
                !build_services.is_empty() && !cache_hit,
                Some(model),
                Some(service),
                selected,
            )
        } else {
            if devcontainer.service.is_some() {
                return Err(anyhow::anyhow!(
                    "devcontainer service requires dockerComposeFile"
                ));
            }
            if devcontainer.run_services.is_some() {
                return Err(anyhow::anyhow!(
                    "devcontainer runServices requires dockerComposeFile"
                ));
            }
            validate_declared_forward_ports(
                devcontainer.forward_ports.as_deref().unwrap_or(&[]),
                None,
                None,
                None,
            )?;
            // The default image is staged into a moving tempdir, so its tag
            // must ignore the context path; every real context is at the
            // stable repo root and folds its path into the tag so distinct
            // repos do not collide on one cached image.
            let path_tagging = if used_default_image {
                crate::image::ContextPathTagging::Ignore
            } else {
                crate::image::ContextPathTagging::Include
            };
            let build_result = crate::image::resolve_image_async(
                &devcontainer,
                &docker_host,
                &repo_path,
                &crate::image::BuildFlags::default(),
                path_tagging,
                make_build_output(&build_tx),
                docker_socket.as_deref(),
                ssh_auth_sock.as_deref(),
            )
            .await?;
            (
                build_result.image,
                build_result.built,
                None,
                None,
                Vec::new(),
            )
        };
        let host_remotes = crate::git::get_remotes(&repo_path)?;
        let build_options = devcontainer.build_options();
        let workspace_clone = load_json_config(&repo_path)?.build.workspace_clone.mode;
        let compose_agent_has_bind_mount = match (&compose_model, &agent_service) {
            (Some(model), Some(service)) => model.service_has_bind_mount(service)?,
            (None, None) => false,
            (Some(_), None) | (None, Some(_)) => {
                return Err(anyhow::anyhow!(
                    "compose bind detection is missing its agent service or rendered model"
                ));
            }
        };
        let has_bind_mount = devcontainer_has_bind_mount || compose_agent_has_bind_mount;
        let user_id_update = match remote_user_id_update_decision(
            devcontainer.update_remote_user_uid,
            &docker_host,
            has_bind_mount,
        ) {
            RemoteUserIdUpdateDecision::Disabled => None,
            RemoteUserIdUpdateDecision::Enabled => {
                Some(crate::prepared_image::RemoteUserIdUpdate {
                    uid: nix::unistd::getuid().as_raw(),
                    gid: nix::unistd::getgid().as_raw(),
                })
            }
            RemoteUserIdUpdateDecision::Unsupported => {
                build_tx
                    .send(OutputLine::Stderr(
                        "warning: updateRemoteUserUID has no effect unless rumpelpod uses a localhost container engine on Linux".into(),
                    ))
                    .ok();
                None
            }
        };
        let compose_service_user = match (&compose_model, &agent_service) {
            (Some(model), Some(service)) => model.service_user_optional(service)?,
            (None, None) => None,
            (Some(_), None) | (None, Some(_)) => {
                return Err(anyhow::anyhow!(
                    "compose image preparation is missing its agent service or rendered model"
                ));
            }
        };
        let compose_service_user = compose_service_user
            .and_then(|user| user.split(':').next())
            .filter(|user| !user.is_empty());
        let prepared_user = devcontainer.user().or(compose_service_user);
        build_tx
            .send(OutputLine::Stderr("preparing image...".into()))
            .ok();
        let container_env_keys = container_env_keys_sorted(&devcontainer);
        let prepared = crate::prepared_image::build_prepared_image_async(
            &base_image,
            &repo_path,
            &docker_host,
            &git_dir,
            workspace_clone,
            &container_repo_path,
            prepared_user,
            user_id_update,
            &mount_targets,
            claude_cli_path.as_deref(),
            codex_cli_path.as_deref(),
            pi_cli_path.as_deref(),
            grok_cli_path.as_deref(),
            docker_socket.as_deref(),
            inject_system_prompt,
            description_file.as_deref(),
            &raw_devcontainer_json,
            &container_env_keys,
            &build_options,
            ssh_auth_sock.as_deref(),
            make_build_output(&build_tx),
        )
        .await?;
        let image = prepared.image;
        let image_built = base_built || prepared.built;

        gateway::install_host_hooks(&repo_path)?;

        let git_setup = fresh_pod_git_setup(
            &pod_name.0,
            host_branch.as_deref(),
            git_identity,
            host_remotes,
            description_file,
        );

        self.create_pod_container(
            ResolvedLaunch {
                restoration: checkpoint.map(CreationRestore::Recreate),
                protocol: db::PodProtocol::MultiClient,
                pod_name,
                repo_path,
                docker_host,
                devcontainer,
                raw_devcontainer_json,
                image,
                image_built,
                compose_model,
                agent_service,
                compose_services,
                git_setup,
                local_env_vars,
                client_env,
                mounts,
                bind_sources,
                container_repo_path,
                executor,
                docker_socket,
            },
            build_tx,
        )
        .await
    }

    /// Fork-mode launch path: the caller (only `fork_pod_impl`) supplies
    /// the source pod's image, devcontainer snapshots, container-env
    /// snapshot, and a fork-aware `GitSetupParams` directly.  This
    /// skips image resolution, host-disk reads, and the reentry check
    /// (the new pod name has already been validated as unused).
    #[allow(clippy::too_many_arguments)]
    async fn launch_pod_from_source(
        &self,
        protocol: db::PodProtocol,
        pod_name: PodName,
        repo_path: PathBuf,
        docker_host: Host,
        local_env_vars: HashMap<String, String>,
        client_env: HashMap<String, String>,
        source_image: String,
        source_devcontainer_json: String,
        source_raw_devcontainer_json: String,
        source_agent_service: String,
        source_compose_config: String,
        source_env: HashMap<String, String>,
        git_setup: GitSetupParams,
        snapshot: &ForkSnapshot,
        build_tx: std::sync::mpsc::Sender<crate::image::OutputLine>,
    ) -> Result<LaunchResult> {
        // Parse the source pod's stored devcontainer.json instead of
        // reading it from the host repo (which may have changed).  The
        // source pod's `/container-env` snapshot is overlaid onto
        // `dc.container_env` here so the executor passes the source's
        // actual values (including `--env-file` contents as the source
        // saw them) into the new container.  Without this, env-file-
        // derived vars would silently disappear because the stored raw
        // devcontainer.json keeps `--env-file` in `runArgs` and we no
        // longer re-read it from disk.
        let mut devcontainer = compatibility::parse_runtime_config(
            protocol,
            &source_devcontainer_json,
            &repo_path,
            &pod_name.0,
            &local_env_vars,
        )?;
        if !source_env.is_empty() {
            let env_map = devcontainer.container_env.get_or_insert_with(HashMap::new);
            for (k, v) in source_env {
                env_map.insert(k, v);
            }
        }

        if docker_host.is_remote() {
            validate_bind_mount_ownership(&devcontainer)?;
        }

        if let Some(ref requirements) = devcontainer.host_requirements {
            if let Some(msg) = host_requirements_message(requirements, &docker_host) {
                build_tx.send(OutputLine::Stderr(msg)).ok();
            }
        }

        for warning in devcontainer.unsupported_field_warnings() {
            build_tx.send(OutputLine::Stderr(warning)).ok();
        }

        let all_mounts = devcontainer.resolved_mounts()?;
        check_no_unresolved_mount_vars(&all_mounts)?;
        let (mounts, bind_sources) =
            split_bind_mounts(all_mounts, &docker_host, &pod_name.0, protocol);
        let container_repo_path = devcontainer.container_repo_path(&repo_path);
        let compose_model = if source_compose_config.is_empty() {
            None
        } else {
            Some(crate::compose::Model::parse(source_compose_config)?)
        };
        if docker_host.is_remote() {
            if let Some(model) = compose_model.as_ref() {
                model.validate_remote_bind_mounts()?;
            }
        }
        let agent_service = if source_agent_service.is_empty() {
            None
        } else {
            Some(source_agent_service)
        };
        let compose_services = match (&compose_model, &agent_service) {
            (Some(model), Some(service)) => {
                let selected = crate::compose::selected_services(&devcontainer, service);
                crate::compose::validate_selected_services(model, service, &selected)?;
                let started_services = devcontainer
                    .run_services
                    .as_ref()
                    .map(|_| model.services_started_with(&selected))
                    .transpose()?;
                validate_declared_forward_ports(
                    devcontainer.forward_ports.as_deref().unwrap_or(&[]),
                    Some(service),
                    Some(model),
                    started_services.as_ref(),
                )?;
                selected
            }
            (None, None) => {
                if devcontainer.service.is_some() {
                    return Err(anyhow::anyhow!(
                        "devcontainer service requires dockerComposeFile"
                    ));
                }
                if devcontainer.run_services.is_some() {
                    return Err(anyhow::anyhow!(
                        "devcontainer runServices requires dockerComposeFile"
                    ));
                }
                validate_declared_forward_ports(
                    devcontainer.forward_ports.as_deref().unwrap_or(&[]),
                    None,
                    None,
                    None,
                )?;
                Vec::new()
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(anyhow::anyhow!(
                    "stored compose configuration is missing its agent service or rendered model"
                ));
            }
        };

        // Keep the connection alive for the whole launch: a podman ssh
        // proxy socket returned here dies with the connection.
        let host_conn = self.connections.get_or_create_host(&docker_host)?;
        let docker_socket = self.engine_cli_socket(&host_conn)?;
        let executor = crate::executor::Executor::new_async(&host_conn).await?;

        gateway::setup_gateway(&repo_path).await?;
        preflight_image_present_async(&executor, &source_image).await?;
        gateway::install_host_hooks(&repo_path)?;

        self.create_pod_container(
            ResolvedLaunch {
                restoration: Some(CreationRestore::Fork(snapshot)),
                protocol,
                pod_name,
                repo_path,
                docker_host,
                devcontainer,
                raw_devcontainer_json: source_raw_devcontainer_json,
                image: Image(source_image),
                image_built: false,
                compose_model,
                agent_service,
                compose_services,
                git_setup,
                local_env_vars,
                client_env,
                mounts,
                bind_sources,
                container_repo_path,
                executor,
                docker_socket,
            },
            build_tx,
        )
        .await
    }

    /// Create the container from already-resolved inputs.
    ///
    /// Both the fresh-pod and fork-mode paths converge here once they
    /// have an image, devcontainer, and git_setup in hand.  The docker
    /// startup flow lives inside `do_create_and_setup` below and is
    /// mirrored by `launch_pod_k8s` for the k8s path.  The two are
    /// duplicated today and must be kept in sync by hand: any change
    /// to the shape of the startup sequence (exec-proxy vs tunnel
    /// ordering, when container-serve starts, readiness waiting,
    /// bind-mount upload) should be reflected in both.
    async fn create_pod_container(
        &self,
        resolved: ResolvedLaunch<'_>,
        progress_tx: std::sync::mpsc::Sender<crate::image::OutputLine>,
    ) -> Result<LaunchResult> {
        let ResolvedLaunch {
            restoration,
            protocol,
            pod_name,
            repo_path,
            docker_host,
            devcontainer,
            raw_devcontainer_json,
            image,
            image_built,
            compose_model,
            agent_service,
            compose_services,
            git_setup,
            local_env_vars,
            client_env,
            mounts,
            bind_sources,
            container_repo_path,
            executor,
            docker_socket,
        } = resolved;

        let forward_ports = devcontainer.forward_ports.clone().unwrap_or_default();
        let ports_attributes = devcontainer.ports_attributes.clone().unwrap_or_default();
        let other_ports_attributes = devcontainer.other_ports_attributes.clone();

        if matches!(&docker_host, Host::Kubernetes { .. }) {
            let result = self
                .launch_pod_k8s(
                    protocol,
                    &pod_name,
                    &repo_path,
                    &docker_host,
                    &devcontainer,
                    &image.0,
                    image_built,
                    &git_setup,
                    &local_env_vars,
                    &raw_devcontainer_json,
                    &progress_tx,
                    restoration,
                )
                .await?;
            return Ok(result);
        }

        let exec_pod_id = compatibility::creation_id(protocol, &pod_name, &repo_path)?;
        let token = SharedGitServerState::generate_token();
        let compose_name = compatibility::compose_project_name(protocol, &exec_pod_id, &token);
        let repo_name = match protocol {
            db::PodProtocol::Legacy => String::new(),
            db::PodProtocol::MultiClient => crate::pod_metadata::repo_name(&repo_path)?,
        };
        let workspace_identity = match protocol {
            db::PodProtocol::Legacy => None,
            db::PodProtocol::MultiClient => Some(crate::compose::WorkspaceIdentity {
                name: &exec_pod_id,
                repo_name: &repo_name,
            }),
        };
        let compose_project = match (&compose_model, &agent_service) {
            (Some(model), Some(service)) => Some(crate::compose::Project::new(
                &compose_name,
                model.clone(),
                service,
                &pod_name.0,
                &image.0,
                &repo_path,
                &container_repo_path,
                &devcontainer,
                &mounts,
                &docker_host,
                docker_socket.as_deref(),
                &client_env,
                &creation::id(&token),
                workspace_identity,
            )?),
            (None, None) => None,
            (Some(_), None) | (None, Some(_)) => {
                return Err(anyhow::anyhow!(
                    "compose launch is missing its agent service or rendered model"
                ));
            }
        };

        let mut stored_devcontainer = devcontainer.clone();
        stored_devcontainer.workspace_folder = Some(container_repo_path.display().to_string());
        let stored_json = match protocol {
            db::PodProtocol::Legacy => raw_devcontainer_json.clone(),
            db::PodProtocol::MultiClient => serde_json::to_string(&stored_devcontainer)?,
        };
        // Cancellation can arrive before the backend replies, so the initial
        // record must already identify the checkout authorized to delete it.
        let checkout_id = self.client_id(&repo_path)?;
        let store_id = crate::pod_metadata::ref_store_id(&repo_path)?;
        let manifest = match protocol {
            db::PodProtocol::Legacy => None,
            db::PodProtocol::MultiClient => Some(crate::pod_metadata::Manifest {
                schema: 1,
                initialized: false,
                git_initialized: false,
                creator_client: checkout_id.clone(),
                repo_name: repo_name.clone(),
                pod_name: pod_name.0.clone(),
                instance: creation::id(&token),
                created_at: chrono::Utc::now().to_rfc3339(),
                creator_version: env!("CARGO_PKG_VERSION").into(),
                source_repo_path: repo_path.clone(),
                image: image.0.clone(),
                raw_devcontainer: raw_devcontainer_json.clone(),
                devcontainer: stored_devcontainer,
                workspace: container_repo_path.clone(),
                local_env: local_env_vars.clone(),
                token: token.clone(),
                agent_service: agent_service.clone().unwrap_or_default(),
                compose_project: if compose_project.is_some() {
                    compose_name
                } else {
                    String::new()
                },
                compose_override: compose_project
                    .as_ref()
                    .map(|p| p.override_yaml().to_string())
                    .unwrap_or_default(),
                compose_config: compose_project
                    .as_ref()
                    .map(|p| p.model())
                    .as_ref()
                    .map(|m| m.json().to_string())
                    .unwrap_or_default(),
            }),
        };
        let local_env_json = serialize_local_env(&local_env_vars);
        let pod_id = {
            let mut conn = self.db.lock().unwrap();
            let transaction = conn.transaction()?;
            let pod_id = db::create_pod_with_compose_protocol(
                &transaction,
                &repo_path,
                &pod_name.0,
                &docker_host,
                &token,
                &image.0,
                &stored_json,
                agent_service.as_deref().unwrap_or(""),
                compose_model
                    .as_ref()
                    .map(crate::compose::Model::json)
                    .unwrap_or(""),
                &local_env_json,
                protocol,
            )?;
            transaction.execute(
                "UPDATE pods SET checkout_id = ?, store_id = ? WHERE id = ?",
                rusqlite::params![checkout_id, store_id, i64::from(pod_id)],
            )?;
            transaction.commit()?;
            pod_id
        };

        self.emit_status_changed(repo_path.as_ref(), &pod_name.0);

        let mark_error = |e: anyhow::Error| -> anyhow::Error {
            if let Ok(conn) = self.db.lock() {
                let _ = db::update_pod_status(&conn, pod_id, db::PodStatus::Error);
            }
            self.emit_status_changed(repo_path.as_ref(), &pod_name.0);
            e
        };
        let pod_connection = self
            .configure_pod_connection_ssh_agent_async(&pod_name, &repo_path, &docker_host, &token)
            .await
            .map_err(&mark_error)?;

        // forwardPorts are served via exec-proxy after the container
        // is up, not via `-p` publish at create time; pass an empty
        // map so the spec contains no port bindings.
        let publish_ports: HashMap<u16, u16> = HashMap::new();

        // Create container and run initial git setup.  Closure used so we
        // can retry once on overlay2 filesystem errors (see below).
        let do_create_and_setup = || async {
            let intent =
                creation::CreateIntent::new(&repo_path, &pod_name.0, &docker_host, &token)?;
            progress_tx
                .send(OutputLine::Stderr("creating container...".into()))
                .ok();
            let agent_container = if let Some(project) = compose_project.as_ref() {
                project
                    .up_async(
                        &compose_services,
                        &progress_tx,
                        manifest.as_ref().map(|_| &exec_pod_id),
                    )
                    .await?;
                let service = agent_service
                    .as_deref()
                    .expect("compose project always has an agent service");
                let container = project.one_service_container_async(service).await?;
                if executor.status_async(container.as_str()).await? != PodStatus::Running {
                    return Err(anyhow::anyhow!(
                        "compose agent service '{service}' exited instead of staying running; configure a long-running command or set overrideCommand to true"
                    ));
                }
                // New sidecars need the TCP forwarding utility. The agent's
                // control runtime still comes from its inherited image.
                project.inject_rumpel_into_sidecars_async(service).await?;
                if let Some(manifest) = manifest.as_ref() {
                    executor.write_manifest(&container, manifest).await?;
                }
                container
            } else {
                let mut spec = build_docker_pod_spec(
                    &pod_name,
                    &image,
                    &repo_path,
                    &container_repo_path,
                    docker_host
                        .container_engine()
                        .expect("kubernetes hosts are handled before docker launch"),
                    &devcontainer,
                    &mounts,
                    &publish_ports,
                    &progress_tx,
                )?;
                spec.labels
                    .insert(crate::executor::LABEL_CREATION.into(), creation::id(&token));
                match manifest.as_ref() {
                    Some(manifest) => {
                        executor
                            .launch_with_manifest(&exec_pod_id, spec, manifest)
                            .await?
                    }
                    None => {
                        spec.labels.remove(crate::pod_metadata::LABEL_REPO);
                        spec.labels.remove(crate::pod_metadata::LABEL_SCHEMA);
                        executor.launch_async(&exec_pod_id, spec).await?
                    }
                }
            };
            intent.confirmed()?;
            if let Some(manifest) = manifest.as_ref() {
                self.save_pod_metadata(
                    pod_id,
                    &agent_container,
                    manifest,
                    &crate::pod_metadata::source_token(&repo_path, &manifest.instance)?,
                )?;
            } else {
                self.db.lock().unwrap().execute(
                    "UPDATE pods SET container_id = ? WHERE id = ?",
                    rusqlite::params![agent_container, i64::from(pod_id)],
                )?;
                let record = db::get_pod_by_id_internal(&self.db.lock().unwrap(), pod_id)?
                    .context("legacy pod record missing")?;
                self.bind_legacy_checkout(&record)?;
                crate::pod_metadata::claim_legacy_refs(
                    &repo_path,
                    &docker_host,
                    &pod_name.0,
                    &creation::id(&token),
                )?;
            }
            self.container_ids.lock().unwrap().ids.insert(
                (repo_path.clone(), pod_name.0.clone()),
                agent_container.clone(),
            );
            let container_id = ContainerId(agent_container.clone());
            let backend_container = match compose_project.as_ref() {
                Some(_) => agent_container.as_str(),
                None => agent_container.as_str(),
            };

            // Start exec tunnel so the container can reach the git HTTP
            // server on a loopback port.  Must be up before container-serve
            // starts, because container-serve clones the repo at startup.
            self.ensure_git_tunnel_async(&pod_connection, &executor, backend_container)
                .await
                .context("starting tunnel to docker container")?;

            // Setup reports progress before the state greeting, so slow git and
            // lifecycle commands remain observable while launch waits for readiness.
            progress_tx
                .send(OutputLine::Stderr("starting container server...".into()))
                .ok();
            start_container_server_async(
                &executor,
                backend_container,
                &container_repo_path,
                &pod_name.0,
                &local_env_vars,
                &token,
                Some(&git_setup),
            )
            .await?;

            // Route container-serve access through an exec proxy so we
            // don't need bridge IPs or SSH port forwards.
            let serve_port = read_container_server_port_async(&executor, backend_container)
                .await
                .context("reading server-port file for new container")?;
            let proxy = (crate::exec_proxy::start_pod_http_proxy_in_container(
                executor.clone(),
                backend_container.to_string(),
                serve_port,
            ))
            .await
            .context("starting exec proxy for container-serve")?;
            let endpoint =
                pod_connection.set_pod_server(docker_host.clone(), token.clone(), proxy)?;
            let container_url_inner = endpoint.url;

            let progress_for_wait = progress_tx.clone();
            let pod_inner = PodClient::wait_and_connect(&container_url_inner, &token, |msg| {
                let _ = progress_for_wait.send(OutputLine::Stderr(msg.to_string()));
            })
            .await?;

            // Populate bind mount volumes with data from the local machine.
            upload_bind_mounts(&pod_inner, &bind_sources)
                .await
                .context("populating bind mount volumes")?;

            // Other clients can attach after creation completes. Restore pod
            // work before publishing that state so they cannot edit a partial
            // replacement that might still need recovery.
            if let Some(restoration) = restoration {
                restoration
                    .restore(
                        &pod_inner,
                        &executor,
                        backend_container,
                        &container_repo_path,
                    )
                    .await?;
            }

            if let Some(manifest) = manifest.as_ref() {
                pod_inner
                    .complete_creation()
                    .await
                    .context("finalizing pod creation after uploads")?;
                let mut ready_manifest = manifest.clone();
                ready_manifest.initialized = true;
                ready_manifest.git_initialized = true;
                self.save_pod_metadata(
                    pod_id,
                    backend_container,
                    &ready_manifest,
                    &crate::pod_metadata::source_token(&repo_path, &ready_manifest.instance)?,
                )?;
            }
            Ok((container_id, container_url_inner))
        };

        // Docker's overlay2 storage driver occasionally fails to make the
        // container filesystem visible right after creation.  Retry once
        // after removing the broken container.
        let (container_id, container_url) = match do_create_and_setup().await {
            Ok(pair) => pair,
            Err(first_err) if is_overlay2_setup_error(&first_err) => {
                error!(
                    "overlay2 setup error, removing container and retrying: {:#}",
                    first_err
                );
                if let Some(project) = compose_project.as_ref() {
                    project.down_async().await.map_err(&mark_error)?;
                }
                // Another client can replace the failed pod before recovery.
                // Its reused name must never authorize deleting that replacement.
                executor
                    .delete_creation_async(&creation::id(&token))
                    .await
                    .context("removing failed creation before retry")
                    .map_err(&mark_error)?;
                self.container_ids
                    .lock()
                    .unwrap()
                    .ids
                    .remove(&(repo_path.clone(), pod_name.0.clone()));
                do_create_and_setup().await.map_err(|e| {
                    mark_error(e.context(
                        "container setup failed again after retry; this is a known \
                         Docker/overlay2 limitation -- please retry",
                    ))
                })?
            }
            Err(e) if e.downcast_ref::<crate::executor::NameConflict>().is_some() => {
                let failed_compose_creation =
                    compose_project.is_some() && protocol == db::PodProtocol::MultiClient;
                if !failed_compose_creation {
                    creation::forget(&repo_path, &pod_name.0)?;
                }
                if protocol == db::PodProtocol::Legacy {
                    db::delete_pod(&self.db.lock().unwrap(), &repo_path, &pod_name.0)?;
                    return Err(anyhow::anyhow!("A legacy container already uses pod name '{}'. Its original database is needed to reconnect.", pod_name.0));
                }
                let imported = self
                    .import_pod(&repo_path, &docker_host, exec_pod_id.as_str(), &pod_name.0)
                    .await;
                let error = match imported {
                    Ok(()) => anyhow::anyhow!(
                        "pod '{}' already exists and was imported. Retry the command to connect",
                        pod_name.0
                    ),
                    Err(error) => {
                        db::delete_pod(&self.db.lock().unwrap(), &repo_path, &pod_name.0)?;
                        if !failed_compose_creation {
                            creation::forget(&repo_path, &pod_name.0)?;
                        }
                        error.context("pod name already exists, but importing it failed. Run rumpel list --sync")
                    }
                };
                if failed_compose_creation {
                    // Compose can create dependencies before encountering the
                    // workspace name conflict. Keep the intent for late arrivals.
                    // The winning project's resources have a different identity.
                    if let Err(cleanup) =
                        executor.delete_creation_async(&creation::id(&token)).await
                    {
                        return Err(error.context(format!(
                            "Cleaning up the failed Compose creation failed: {cleanup:#}"
                        )));
                    }
                }
                return Err(error);
            }
            Err(e) => return Err(mark_error(e)),
        };

        {
            let conn = self.db.lock().unwrap();
            db::update_pod_status(&conn, pod_id, db::PodStatus::Ready)?;
        }
        self.emit_status_changed(&repo_path, &pod_name.0);

        // The database snapshot is already visible, so publish its
        // invalidation before optional listener setup can fail.
        let port_forward_handles = {
            if forward_ports.is_empty() {
                Vec::new()
            } else {
                progress_tx
                    .send(OutputLine::Stderr("setting up port forwarding...".into()))
                    .ok();
                setup_port_forwarding_async(
                    &self.db,
                    &executor,
                    &container_id.0,
                    pod_id,
                    &forward_ports,
                    &ports_attributes,
                    &other_ports_attributes,
                    agent_service.as_deref(),
                    compose_model.as_ref(),
                    compose_project.as_ref(),
                )
                .await
                .map_err(|e| {
                    error!("port forwarding setup failed: {e}");
                    e
                })?
            }
        };
        pod_connection.set_forwarded_ports(port_forward_handles);
        self.connections.ensure_event_loop(&pod_connection);

        Ok(LaunchResult {
            container_id,
            // Clients reuse this socket only for localhost Docker.  The
            // SSH Podman proxy socket is daemon-internal; clients dial
            // their own proxy.
            docker_socket: match &docker_host {
                Host::Localhost { .. } => docker_socket,
                Host::Ssh { .. } | Host::Kubernetes { .. } => None,
            },
            host: docker_host,
            image_built,
            container_url,
            container_token: token,
            container_repo_path,
        })
    }

    /// Capture the source before launch so it can disconnect while its child
    /// starts. Restore before publishing creation completion to other clients.
    async fn fork_pod_impl(
        &self,
        request: ForkPodRequest,
        build_tx: std::sync::mpsc::Sender<crate::image::OutputLine>,
    ) -> Result<LaunchResult> {
        let ForkPodRequest {
            source,
            new_name,
            repo_path,
            allow_processing,
            client_env,
            client_context: _,
        } = request;

        crate::cli::validate_pod_name(&new_name)
            .map_err(|e| anyhow::anyhow!("invalid new pod name '{new_name}': {e}"))?;

        let (source_record, new_exists) = {
            let conn = self.db.lock().unwrap();
            let src = db::get_pod(&conn, &repo_path, &source)?
                .with_context(|| format!("source pod '{source}' does not exist"))?;
            let dst = db::get_pod(&conn, &repo_path, &new_name)?.is_some();
            (src, dst)
        };
        if source == new_name {
            return Err(anyhow::anyhow!("source and new name must differ"));
        }
        if new_exists {
            return Err(anyhow::anyhow!("pod '{new_name}' already exists"));
        }
        if source_record.status != db::PodStatus::Ready {
            return Err(anyhow::anyhow!(
                "source pod '{source}' is not running (status: {:?}), start it first",
                source_record.status
            ));
        }

        // v1 lock: fork on the source's host, ignore any explicit --host.
        let docker_host: Host = serde_json::from_str(&source_record.host)
            .context("parsing source pod's stored host")?;
        // Pods stored by pre-Podman versions carry ContainerEngine::Auto
        // in the DB forever, since only a fresh launch resolves it before
        // storing the host.  Resolve here so the forked pod's stored host,
        // and the LaunchResult handed back to the client, never carry Auto.
        let docker_host = docker_host
            .resolve_docker_engine()
            .context("resolving container engine for source pod")?;

        // Bail mid-turn unless the user opted in.  TTY confirmation
        // happens client-side; the daemon only enforces the policy.
        let claude_state = self.connections.claude_state(&repo_path, &source);
        let codex_state = self.connections.codex_state(&repo_path, &source);
        let claude_processing = matches!(claude_state, Some(ClaudeState::Processing));
        let codex_processing = matches!(codex_state, Some(CodexState::Processing));
        if (claude_processing || codex_processing) && !allow_processing {
            let agents = match (claude_processing, codex_processing) {
                (true, true) => "claude and codex",
                (true, false) => "claude",
                (false, true) => "codex",
                (false, false) => unreachable!(),
            };
            return Err(anyhow::anyhow!(
                "source pod '{source}' is processing ({agents}); \
                 pass --allow-processing to fork anyway"
            ));
        }

        // Connect to the source pod via its existing exec proxy.
        let source_url = self
            .connections
            .pod_endpoint(&repo_path, &source)
            .map(|endpoint| endpoint.url)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "source pod '{source}' has no live exec proxy; restart the daemon \
                     or re-enter the pod and try again"
                )
            })?;
        let source_pod = PodClient::new_async(&source_url, &source_record.token).await?;

        // Flush any local-only branches to the host before fetching.
        let _ = build_tx.send(OutputLine::Stderr(
            "pushing source pod's branches to the host...".into(),
        ));
        match source_record.protocol {
            db::PodProtocol::Legacy => source_pod.git_push_legacy_async().await,
            db::PodProtocol::MultiClient => {
                gateway::install_host_hooks(&repo_path)?;
                let capabilities = crate::pod_metadata::ClientCapabilities::capture(&repo_path)?;
                source_pod.git_push_async(&capabilities).await
            }
        }
        .context("git push on source pod")?;

        let _ = build_tx.send(OutputLine::Stderr("reading source pod state...".into()));
        let state = source_pod
            .get_state_async()
            .await
            .context("GET /state on source pod")?;
        let source_env = source_pod
            .get_container_env_async()
            .await
            .context("GET /container-env on source pod")?;

        let dirty_patch = if state.dirty {
            let _ = build_tx.send(OutputLine::Stderr(
                "capturing source pod's dirty working tree...".into(),
            ));
            let p = source_pod
                .git_patch_get_async()
                .await
                .context("GET /git/patch on source pod")?;
            if p.is_empty() {
                None
            } else {
                Some(p)
            }
        } else {
            None
        };

        // The source may disconnect while the child is being created.
        let mut agent_buffers: Vec<(&'static str, Vec<u8>)> = Vec::new();
        if state.has_claude_state {
            if let Some(buf) = snapshot_agent_files(&source_pod, "claude")
                .await
                .context("downloading claude state from source")?
            {
                agent_buffers.push(("claude", buf));
            }
        }
        if state.has_codex_state {
            if let Some(buf) = snapshot_agent_files(&source_pod, "codex")
                .await
                .context("downloading codex state from source")?
            {
                agent_buffers.push(("codex", buf));
            }
        }
        if state.has_pi_state {
            if let Some(buf) = snapshot_agent_files(&source_pod, "pi")
                .await
                .context("downloading pi state from source")?
            {
                agent_buffers.push(("pi", buf));
            }
        }
        if state.has_grok_state {
            if let Some(buf) = snapshot_agent_files(&source_pod, "grok")
                .await
                .context("downloading grok state from source")?
            {
                agent_buffers.push(("grok", buf));
            }
        }

        // Build the new pod's branch list from the source's branches,
        // applying the upstream-rewriting rules in `rewrite_upstream`.
        let branch_set: std::collections::HashSet<String> =
            state.branches.iter().map(|b| b.name.clone()).collect();
        let mut branches: Vec<crate::pod::git_setup::GitSetupBranch> = Vec::new();
        for src_branch in &state.branches {
            // Primary branch is renamed S -> N; secondaries keep their names.
            let new_name_for_branch = if src_branch.name == state.primary {
                new_name.clone()
            } else {
                src_branch.name.clone()
            };
            let base = format!("source-pod/{}", src_branch.name);
            let upstream = rewrite_upstream(
                src_branch.upstream.as_deref(),
                &state.primary,
                &new_name,
                &branch_set,
            );
            branches.push(crate::pod::git_setup::GitSetupBranch {
                name: new_name_for_branch,
                base,
                upstream,
            });
        }

        let extra_host_fetch = vec![format!(
            "+refs/rumpelpod/*@{source}:refs/remotes/source-pod/*"
        )];

        let local_env_vars = deserialize_local_env(&source_record.local_env)?;

        let git_identity = crate::git::get_git_user_config(&repo_path);
        let git_setup = crate::pod::types::GitSetupParams {
            branches,
            primary: new_name.clone(),
            extra_host_fetch,
            git_identity: Some(git_identity),
            remotes: state.remotes,
            description_file: state.description_file,
        };

        let source_raw_devcontainer_json = match source_record.protocol {
            db::PodProtocol::Legacy => source_record.devcontainer_json.clone(),
            db::PodProtocol::MultiClient => match &docker_host {
                Host::Localhost { .. } | Host::Ssh { .. } => {
                    serde_json::from_str::<crate::pod_metadata::Manifest>(&source_record.manifest)?
                        .raw_devcontainer
                }
                Host::Kubernetes { .. } => source_record.devcontainer_json.clone(),
            },
        };
        let new_pod_name = PodName(new_name.clone());
        self.configure_pod_connection_ssh_agent_async(&new_pod_name, &repo_path, &docker_host, "")
            .await
            .context("configuring SSH agent before pod creation")?;
        let snapshot = ForkSnapshot {
            patch: dirty_patch,
            agents: agent_buffers
                .into_iter()
                .map(|(agent, bytes)| (agent, Arc::from(bytes)))
                .collect(),
        };
        let result = match self
            .launch_pod_from_source(
                source_record.protocol,
                new_pod_name,
                repo_path.clone(),
                docker_host,
                local_env_vars,
                client_env,
                source_record.image.clone(),
                source_record.devcontainer_json.clone(),
                source_raw_devcontainer_json,
                source_record.agent_service.clone(),
                source_record.compose_config.clone(),
                source_env,
                git_setup,
                &snapshot,
                build_tx,
            )
            .await
        {
            Ok(result) => result,
            Err(error) => {
                self.connections.remove_pod(&repo_path, &new_name);
                return Err(error);
            }
        };

        let restored_agent_names: Vec<_> =
            snapshot.agents.iter().map(|(agent, _)| *agent).collect();

        let conn = self.db.lock().unwrap();
        let copied_configs = copied_agent_configs(&conn, source_record.id)?;
        if !restored_agent_names.is_empty() {
            let new_record = db::get_pod(&conn, &repo_path, &new_name)?
                .context("new pod row missing right after creation")?;
            mark_restored_agent_configs(
                &conn,
                new_record.id,
                copied_configs,
                &restored_agent_names,
            )?;
        }

        Ok(result)
    }

    /// Snapshot, replacement, and restoration share one startup task so
    /// deletion cancels every phase before acquiring the lifecycle lock.
    async fn recreate_pod_impl(
        &self,
        mut params: PodLaunchParams,
        build_tx: std::sync::mpsc::Sender<crate::image::OutputLine>,
    ) -> Result<LaunchResult> {
        params.host = params.host.resolve_container_tools()?;
        let pod_name = params.pod_name.clone();
        let repo_path = params.repo_path.clone();
        RecreateCheckpoint::require_resolved(&repo_path, &pod_name.0)?;
        let record = db::get_pod(&self.db.lock().unwrap(), &repo_path, &pod_name.0)?
            .with_context(|| format!("pod '{}' does not exist", pod_name.0))?;
        self.validate_pod_scope(&record, &repo_path, params.client_context.host.clone())?;
        let record = self.resolve_legacy_record(&record).await?;
        let host: Host = serde_json::from_str(&record.host)?;
        let host = host.resolve_docker_engine()?;
        let executor = self.host_executor_async(&host).await?;
        self.configure_pod_connection_ssh_agent_async(&pod_name, &repo_path, &host, &record.token)
            .await
            .context("configuring SSH agent before pod recreation")?;
        let existing_id = compatibility::pod_id(&record)?;
        if record.protocol == db::PodProtocol::Legacy {
            let replacement = crate::pod_metadata::pod_id(&pod_name, &repo_path)?;
            if replacement != existing_id
                && executor.status_async(&replacement).await? != PodStatus::Gone
            {
                return Err(anyhow::anyhow!("A current pod named '{}' already exists on this host. The legacy pod was not changed.", pod_name.0));
            }
        }
        let container = match self.compose_project_from_record(&record, &host)? {
            Some(project) => {
                let containers = project
                    .service_containers_async(&record.agent_service)
                    .await?;
                match containers.as_slice() {
                    [container] => container.clone(),
                    [] => record.container_id.clone(),
                    _ => {
                        return Err(anyhow::anyhow!(
                            "The Compose agent service has multiple containers."
                        ))
                    }
                }
            }
            None if record.container_id.is_empty() => existing_id.to_string(),
            None => record.container_id.clone(),
        };
        let mut status = if container.is_empty() {
            PodStatus::Gone
        } else {
            executor.status_async(&container).await?
        };
        let copied_configs = copied_agent_configs(&self.db.lock().unwrap(), record.id)?;
        let devcontainer = compatibility::parse_devcontainer(&record)?;
        let workspace = devcontainer.container_repo_path(&repo_path);
        if status == PodStatus::Stopped && record.protocol == db::PodProtocol::MultiClient {
            // The existing instance must serve its files before replacement.
            // Restart with its saved settings, not the requested new image's.
            let local_env = deserialize_local_env(&record.local_env)?;
            match self
                .reconnect_pod_async(
                    &pod_name,
                    &repo_path,
                    &host,
                    &devcontainer,
                    &local_env,
                    &record,
                    ReconnectOptions {
                        repair_pod_server: false,
                        start_stopped: true,
                    },
                )
                .await
            {
                ReconnectPodResult::Connected(_) => status = PodStatus::Running,
                ReconnectPodResult::Gone(error) | ReconnectPodResult::Unavailable(error) => {
                    return Err(error.context(
                        "Cannot restart the pod to save its files. The pod was not deleted.",
                    ));
                }
            }
        }
        let checkpoint = match status {
            PodStatus::Running => Some(
                RecreateCheckpoint::capture(
                    &executor,
                    &container,
                    &record.token,
                    &workspace,
                    &repo_path,
                    &pod_name.0,
                )
                .await?,
            ),
            PodStatus::Gone => None,
            PodStatus::Starting
            | PodStatus::Stopped
            | PodStatus::Disconnected
            | PodStatus::Stopping
            | PodStatus::Deleting
            | PodStatus::Broken => {
                return Err(anyhow::anyhow!("Pod '{}' must be running before recreation so its files and credentials can be saved.", pod_name.0));
            }
        };
        let result = async {
            let docker_socket = initialize_docker_socket(&params.host);
            let ssh_auth_sock = params.client_context.ssh_auth_sock.clone();
            crate::initialize::run_async(
                &repo_path,
                params.devcontainer_path.as_deref(),
                &pod_name.0,
                &params.host,
                docker_socket.as_deref(),
                ssh_auth_sock.as_deref(),
                &mut params.local_env_vars,
                &build_tx,
            )
            .await?;
            self.delete_pod_impl_async(
                pod_name.clone(),
                repo_path.clone(),
                true,
                None,
                PodConnectionDisposition::Preserve,
            )
            .await?;
            let result = self
                .launch_pod_impl(
                    params,
                    build_tx,
                    InitializeMode::AlreadyRun,
                    checkpoint.as_ref(),
                )
                .await?;
            if let Some(checkpoint) = &checkpoint {
                let conn = self.db.lock().unwrap();
                let new_record = db::get_pod(&conn, &repo_path, &pod_name.0)?
                    .context("Restored pod is missing from the local database.")?;
                mark_restored_agent_configs(
                    &conn,
                    new_record.id,
                    copied_configs,
                    &checkpoint.agents,
                )?;
            }
            Ok::<_, anyhow::Error>(result)
        }
        .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                return Err(match checkpoint.as_ref() {
                    Some(checkpoint) => checkpoint.failure(error),
                    None => error,
                })
            }
        };
        if let Some(checkpoint) = checkpoint {
            checkpoint.finish()?;
        }
        Ok(result)
    }

    /// Reference to the daemon's screen-session registry, exposed
    /// for the codex WS handler.
    pub(crate) fn pty_sessions(&self) -> crate::pty_session::PtySessions {
        self.pty_sessions.clone()
    }

    /// Return the Codex inputs owned by a live pod connection without
    /// contacting its backend or probing the pod again.
    pub(crate) fn connected_codex_pod(
        &self,
        repo_path: &Path,
        pod_name: &str,
    ) -> Option<(String, String, Option<CodexState>)> {
        let connection = self.connections.pod(repo_path, pod_name)?;
        match connection.status() {
            PodConnectionStatus::Connected | PodConnectionStatus::Connecting => {}
            PodConnectionStatus::HostDisconnected
            | PodConnectionStatus::PodDisconnected
            | PodConnectionStatus::Stopped => return None,
        }
        let endpoint = connection.endpoint()?;
        Some((endpoint.url, endpoint.token, connection.codex_state()))
    }

    pub(crate) fn frontend_reconnect_demand(
        &self,
        repo_path: &Path,
        pod_name: &str,
    ) -> Option<tokio::sync::broadcast::Receiver<reconnect::ReconnectEvent>> {
        self.connections
            .pod(repo_path, pod_name)
            .map(|pod| pod.subscribe())
    }

    fn cleanup_codex_runtime(&self, repo_path: &Path, pod_name: &str) {
        crate::async_runtime::block_on(self.cleanup_codex_runtime_async(repo_path, pod_name))
    }

    async fn cleanup_codex_runtime_async(&self, repo_path: &Path, pod_name: &str) {
        let connections = self.connections.clone();
        let repo_path = repo_path.to_path_buf();
        let pod_name = pod_name.to_string();
        let session_name = crate::codex::codex_session_name(&repo_path, &pod_name);
        let result = self
            .pty_sessions
            .terminate_with_cleanup(&session_name, move || {
                if let Some(connection) = connections.pod(&repo_path, &pod_name) {
                    connection.remove_codex_proxy();
                }
            })
            .await;
        if let Err(e) = result {
            error!("{e:#}");
        }
    }

    /// Idempotently bind a per-pod loopback TCP listener that
    /// proxies WebSocket traffic to the pod server's /codex endpoint.
    /// Returns the listener port and local capability token.  The codex
    /// TUI process gets the token in its environment and dials the port
    /// via `--remote ws://127.0.0.1:{port}`.
    pub(crate) fn ensure_codex_proxy(
        &self,
        repo_path: &Path,
        pod_name: &str,
        container_url: String,
        container_token: String,
        bypass: bool,
    ) -> Result<CodexProxyEndpoint> {
        let connection = self
            .connections
            .pod(repo_path, pod_name)
            .with_context(|| format!("no pod connection for pod '{pod_name}'"))?;
        connection.ensure_codex_proxy(container_url, container_token, bypass)
    }

    fn delete_pod_impl(
        &self,
        pod_name: PodName,
        repo_path: PathBuf,
        wait: bool,
        lifecycle_guard: Option<PodLifecycleGuard>,
        connection_disposition: PodConnectionDisposition,
    ) -> Result<()> {
        crate::async_runtime::block_on(self.delete_pod_impl_async(
            pod_name,
            repo_path,
            wait,
            lifecycle_guard,
            connection_disposition,
        ))
    }

    async fn delete_pod_impl_async(
        &self,
        pod_name: PodName,
        repo_path: PathBuf,
        wait: bool,
        lifecycle_guard: Option<PodLifecycleGuard>,
        connection_disposition: PodConnectionDisposition,
    ) -> Result<()> {
        let pod_record = {
            let conn = self.db.lock().unwrap();
            db::get_pod(&conn, &repo_path, &pod_name.0)?
        };
        if pod_record.is_none() {
            self.connections.remove_pod(&repo_path, &pod_name.0);
            self.cleanup_codex_runtime_async(&repo_path, &pod_name.0)
                .await;
            self.emit_status_changed(&repo_path, &pod_name.0);
            return Ok(());
        }
        let mut legacy_creation_only = false;
        let pod_record = match pod_record {
            Some(record) if record.protocol == db::PodProtocol::Legacy => {
                if matches!(
                    record.status,
                    db::PodStatus::Initializing | db::PodStatus::Error
                ) {
                    legacy_creation_only = true;
                    Some(record)
                } else {
                    match self.resolve_legacy_record(&record).await {
                        Ok(record) => Some(record),
                        Err(error)
                            if error
                                .downcast_ref::<compatibility::MissingLegacyPod>()
                                .is_some() =>
                        {
                            legacy_creation_only = true;
                            Some(record)
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            record => record,
        };
        let host = match pod_record.as_ref() {
            Some(record) => serde_json::from_str::<Host>(&record.host)?,
            None => Host::Localhost {
                engine: ContainerEngine::Auto,
            }
            .resolve_container_tools()?,
        };

        let logical_id = compatibility::pod_id(
            pod_record
                .as_ref()
                .context("pod disappeared during delete")?,
        )?;
        let identity_missing = legacy_creation_only
            || pod_record.as_ref().is_some_and(|record| {
                record.protocol == db::PodProtocol::MultiClient && record.container_id.is_empty()
            });
        let instance = creation::id(
            &pod_record
                .as_ref()
                .context("pod disappeared during delete")?
                .token,
        );
        let pod_id = pod_record
            .as_ref()
            .filter(|record| !record.container_id.is_empty())
            .map(|record| record.container_id.clone())
            .unwrap_or_else(|| logical_id.to_string());
        let is_k8s = matches!(host, Host::Kubernetes { .. });
        let executor = self.host_executor_async(&host).await?;
        let compose_project = if legacy_creation_only {
            None
        } else {
            pod_record
                .as_ref()
                .map(|record| self.compose_project_from_record(record, &host))
                .transpose()?
                .flatten()
        };

        if let Some(ref record) = pod_record {
            let conn = self.db.lock().unwrap();
            db::update_pod_status(&conn, record.id, db::PodStatus::Deleting)?;
        }

        self.emit_status_changed(&repo_path, &pod_name.0);
        match connection_disposition {
            PodConnectionDisposition::Remove => {
                self.connections.remove_pod(&repo_path, &pod_name.0);
            }
            PodConnectionDisposition::Preserve => {
                if let Some(connection) = self.connections.pod(&repo_path, &pod_name.0) {
                    connection.reset_for_recreate();
                }
            }
        }
        self.cleanup_codex_runtime_async(&repo_path, &pod_name.0)
            .await;

        // Drop the backend-specific handles up-front so any exec
        // sessions inside the container are cleaned up before we try
        // to remove it.  The docker overlay unmount only finishes
        // once exec sessions have gone away.
        // K8s delete is a quick API call, so wait inline.  Docker
        // overlay unmounts are sometimes slow and unreliable, so the
        // non-wait path runs deletion in a background task with
        // retries and only marks the DB record removed on success.
        if is_k8s || wait {
            let result = match compose_project.as_ref() {
                Some(project) => project.delete_instance(&executor, &instance).await,
                None => {
                    if identity_missing {
                        executor.delete_creation_async(&instance).await
                    } else {
                        executor.delete_async(&pod_id).await
                    }
                }
            };
            if result.is_ok() {
                self.container_ids
                    .lock()
                    .unwrap()
                    .ids
                    .remove(&(repo_path.clone(), pod_name.0.clone()));
                self.cleanup_local_pod_refs(&repo_path, &pod_name)?;
                let conn = self.db.lock().unwrap();
                db::delete_pod(&conn, &repo_path, &pod_name.0)?;
                drop(conn);
                self.emit_status_changed(&repo_path, &pod_name.0);
            }
            result?;
        } else {
            let daemon = self.handle();
            let repo_path = repo_path.clone();
            let pod_name = pod_name.clone();
            crate::async_runtime::RUNTIME.spawn(async move {
                let _lifecycle_guard = lifecycle_guard;
                let delays_secs = [0, 10, 60];
                for (attempt, &delay) in delays_secs.iter().enumerate() {
                    if delay > 0 {
                        tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                    }
                    let result = match compose_project.as_ref() {
                        Some(project) => project.delete_instance(&executor, &instance).await,
                        None => {
                            if identity_missing {
                                executor.delete_creation_async(&instance).await
                            } else {
                                executor.delete_async(&pod_id).await
                            }
                        }
                    };
                    match result {
                        Ok(()) => {
                            daemon
                                .container_ids
                                .lock()
                                .unwrap()
                                .ids
                                .remove(&(repo_path.clone(), pod_name.0.clone()));
                            if let Err(error) = daemon.cleanup_local_pod_refs(&repo_path, &pod_name)
                            {
                                error!("cleaning deleted pod refs: {error:#}");
                            }
                            let conn = daemon.db.lock().unwrap();
                            let _ = db::delete_pod(&conn, &repo_path, &pod_name.0);
                            drop(conn);
                            let _ = daemon.events_tx.send(DaemonEvent::PodStatusChanged {
                                repository: repo_path.to_string_lossy().into_owned(),
                                pod: pod_name.0.clone(),
                            });
                            return;
                        }
                        Err(e) => {
                            error!(
                                "delete attempt {} for pod '{}' failed: {}",
                                attempt + 1,
                                pod_name.0,
                                e
                            );
                        }
                    }
                }
                let name = &pod_name.0;
                error!("all delete attempts failed for pod '{name}'");
                let conn = daemon.db.lock().unwrap();
                if let Ok(Some(record)) = db::get_pod(&conn, &repo_path, &pod_name.0) {
                    let _ = db::update_pod_status(&conn, record.id, db::PodStatus::DeleteFailed);
                }
                drop(conn);
                let _ = daemon.events_tx.send(DaemonEvent::PodStatusChanged {
                    repository: repo_path.to_string_lossy().into_owned(),
                    pod: pod_name.0,
                });
            });
        }

        Ok(())
    }

    fn sync_list_pod_refs(&self, repo_path: &Path, pods: &[db::PodRecord]) -> Result<()> {
        for pod in pods {
            match pod.status {
                db::PodStatus::Ready => {}
                db::PodStatus::Initializing
                | db::PodStatus::Error
                | db::PodStatus::Stopping
                | db::PodStatus::Deleting
                | db::PodStatus::DeleteFailed => continue,
            }

            let connection_status = self.connections.pod_status(repo_path, &pod.name);
            match connection_status {
                Some(PodConnectionStatus::Connected) | Some(PodConnectionStatus::Connecting) => {}
                Some(PodConnectionStatus::HostDisconnected)
                | Some(PodConnectionStatus::PodDisconnected)
                | Some(PodConnectionStatus::Stopped)
                | None => continue,
            }

            let Some(endpoint) = self.connections.pod_endpoint(repo_path, &pod.name) else {
                continue;
            };
            let client = PodClient::new_with_timeout(
                &endpoint.url,
                &endpoint.token,
                Duration::from_secs(10),
            )
            .with_context(|| {
                let name = &pod.name;
                format!("creating sync client for pod '{name}'")
            })?;
            match pod.protocol {
                db::PodProtocol::Legacy => client.git_push_legacy(),
                db::PodProtocol::MultiClient => {
                    gateway::install_host_hooks(repo_path)?;
                    let capabilities = crate::pod_metadata::ClientCapabilities::capture(repo_path)?;
                    client.git_push(&capabilities)
                }
            }
            .with_context(|| {
                let name = &pod.name;
                format!("syncing refs from pod '{name}'")
            })?;
        }

        Ok(())
    }

    fn startup_resources(&self, repo_path: &Path, pod_name: &str) -> Result<StartupResources> {
        let conn = self.db.lock().unwrap();
        Ok(StartupResources {
            connections: self.connections.clone(),
            db: self.db.clone(),
            repo_path: repo_path.to_path_buf(),
            pod_name: pod_name.to_string(),
            retain: db::get_pod(&conn, repo_path, pod_name)?.is_some(),
        })
    }

    fn configure_pod_connection_ssh_agent(
        &self,
        pod_name: &PodName,
        repo_path: &Path,
        host: &Host,
        token: &str,
    ) -> Result<Arc<PodConnection>> {
        crate::async_runtime::block_on(
            self.configure_pod_connection_ssh_agent_async(pod_name, repo_path, host, token),
        )
    }

    async fn configure_pod_connection_ssh_agent_async(
        &self,
        pod_name: &PodName,
        repo_path: &Path,
        host: &Host,
        token: &str,
    ) -> Result<Arc<PodConnection>> {
        let config = load_json_config(repo_path)?;
        let keys = match config.ssh_agent.ambient {
            true => None,
            false => Some(crate::ssh_agent::resolve_ssh_key_paths(
                repo_path,
                config.ssh_agent.keys.as_deref().unwrap_or_default(),
            )?),
        };
        let connection = self
            .connections
            .get_or_create_pod_async(
                repo_path,
                &pod_name.0,
                host.clone(),
                token.to_string(),
                keys.as_deref(),
            )
            .await?;
        let database = self.db.clone();
        let token = token.to_owned();
        connection.set_activity_observer(Arc::new(move |key, processing| {
            db::record_agent_activity(
                &database.lock().unwrap(),
                key.repo_path(),
                key.pod_name(),
                &token,
                processing,
            )
            .expect("persisting observed pod activity");
        }));
        Ok(connection)
    }
}

pub(crate) fn generate_codex_proxy_token() -> String {
    let bytes: [u8; 32] = rand::random();
    hex::encode(bytes)
}

impl Daemon for DaemonServer {
    type Progress = ServerLaunchProgress;

    fn launch_pod(&self, params: PodLaunchParams) -> Result<ServerLaunchProgress> {
        self.remember_client_context(&params.repo_path, &params.client_context);
        let (tx, rx) = std::sync::mpsc::channel();
        let this = self.handle();
        let lock = self
            .lifecycle_locks
            .for_pod(&params.repo_path, &params.pod_name.0);
        let handle = lock.spawn(
            params.host.to_string(),
            "enter",
            params.pod_name.0.clone(),
            Some(tx.clone()),
            async move {
                let mut resources =
                    this.startup_resources(&params.repo_path, &params.pod_name.0)?;
                let result = this
                    .launch_pod_impl(params, tx, InitializeMode::IfCreating, None)
                    .await;
                resources.retain |= result.is_ok();
                result
            },
        )?;
        Ok(ServerLaunchProgress {
            rx: Some(rx),
            handle: Some(handle),
        })
    }

    fn recreate_pod(&self, mut params: PodLaunchParams) -> Result<ServerLaunchProgress> {
        self.remember_client_context(&params.repo_path, &params.client_context);
        self.validate_named_scope(
            &params.repo_path,
            &params.pod_name.0,
            params.client_context.host.clone(),
        )?;
        if let Some(record) = db::get_pod(
            &self.db.lock().unwrap(),
            &params.repo_path,
            &params.pod_name.0,
        )? {
            params.host = serde_json::from_str(&record.host)?;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let this = self.handle();
        let lock = self
            .lifecycle_locks
            .for_pod(&params.repo_path, &params.pod_name.0);
        let handle = lock.spawn(
            params.host.to_string(),
            "recreate",
            params.pod_name.0.clone(),
            Some(tx.clone()),
            async move {
                let mut resources =
                    this.startup_resources(&params.repo_path, &params.pod_name.0)?;
                let result = this.recreate_pod_impl(params, tx).await;
                resources.retain |= result.is_ok();
                result
            },
        )?;
        Ok(ServerLaunchProgress {
            rx: Some(rx),
            handle: Some(handle),
        })
    }

    fn fork_pod(&self, request: ForkPodRequest) -> Result<ServerLaunchProgress> {
        self.remember_client_context(&request.repo_path, &request.client_context);
        self.validate_named_scope(&request.repo_path, &request.source, None)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let this = self.handle();
        let lock = self
            .lifecycle_locks
            .for_pod(&request.repo_path, &request.new_name);
        let host = {
            let conn = self.db.lock().unwrap();
            let source = db::get_pod(&conn, &request.repo_path, &request.source)?
                .context("source pod not found")?;
            serde_json::from_str::<Host>(&source.host)?.to_string()
        };
        let handle = lock.spawn(
            host,
            "fork",
            request.new_name.clone(),
            Some(tx.clone()),
            async move {
                let mut resources =
                    this.startup_resources(&request.repo_path, &request.new_name)?;
                let result = this.fork_pod_impl(request, tx).await;
                resources.retain |= result.is_ok();
                result
            },
        )?;
        Ok(ServerLaunchProgress {
            rx: Some(rx),
            handle: Some(handle),
        })
    }

    fn stop_pod(&self, pod_name: PodName, repo_path: PathBuf, wait: bool) -> Result<()> {
        let lifecycle_lock = self.lifecycle_locks.for_pod(&repo_path, &pod_name.0);
        let lifecycle_guard = lifecycle_lock.queue()?.acquire(|| {})?;
        let pod_record = {
            let conn = self.db.lock().unwrap();
            db::get_pod(&conn, &repo_path, &pod_name.0)?
        };

        let record = pod_record
            .as_ref()
            .with_context(|| format!("pod '{pod_name}' is not known locally"))?;
        self.validate_pod_scope(record, &repo_path, None)?;
        let bound = block_on(self.resolve_legacy_record(record))?;
        let pod_record = Some(bound);
        let record = pod_record.as_ref().context("pod disappeared during stop")?;
        if record.protocol == db::PodProtocol::MultiClient
            && record.container_id.is_empty()
            && !matches!(
                serde_json::from_str::<Host>(&record.host)?,
                Host::Kubernetes { .. }
            )
        {
            return Err(anyhow::anyhow!(
                "pod creation has not recorded a container identity. Use delete to cancel creation"
            ));
        }
        // Reject k8s pods up-front so the error names this command's
        // alternative rather than the executor's generic "stop not
        // supported on kubernetes".
        let host = match pod_record.as_ref() {
            Some(record) => serde_json::from_str::<Host>(&record.host)?,
            None => Host::Localhost {
                engine: ContainerEngine::Auto,
            }
            .resolve_container_tools()?,
        };
        if let Host::Kubernetes { .. } = &host {
            return Err(anyhow::anyhow!(
                "Kubernetes pods cannot be stopped. \
                 Use 'rumpel delete {}' instead.",
                pod_name.0
            ));
        }
        let logical_id = compatibility::pod_id(record)?;
        let pod_id = pod_record
            .as_ref()
            .filter(|record| !record.container_id.is_empty())
            .map(|record| record.container_id.clone())
            .unwrap_or_else(|| logical_id.to_string());
        let executor = self.host_executor(&host)?;
        let compose_project = pod_record
            .as_ref()
            .map(|record| self.compose_project_from_record(record, &host))
            .transpose()?
            .flatten();

        if let Some(ref record) = pod_record {
            let conn = self.db.lock().unwrap();
            db::update_pod_status(&conn, record.id, db::PodStatus::Stopping)?;
        }

        self.emit_status_changed(&repo_path, &pod_name.0);
        self.connections.stop_pod_events(&repo_path, &pod_name.0);
        self.cleanup_codex_runtime(&repo_path, &pod_name.0);

        if wait {
            let result = match compose_project.as_ref() {
                Some(project) => project.stop(),
                None => executor.stop(&pod_id),
            };
            let conn = self.db.lock().unwrap();
            if let Ok(Some(record)) = db::get_pod(&conn, &repo_path, &pod_name.0) {
                let _ = db::update_pod_status(&conn, record.id, db::PodStatus::Ready);
            }
            drop(conn);
            self.emit_status_changed(&repo_path, &pod_name.0);
            result?;
        } else {
            let db = self.db.clone();
            let events_tx = self.events_tx.clone();
            let repo_path = repo_path.clone();
            let pod_name = pod_name.clone();
            std::thread::spawn(move || {
                let _lifecycle_guard = lifecycle_guard;
                let result = match compose_project {
                    Some(project) => project.stop(),
                    None => executor.stop(&pod_id),
                };
                if let Err(e) = result {
                    let name = &pod_name.0;
                    error!("failed to stop pod '{name}': {e}");
                }
                let conn = db.lock().unwrap();
                if let Ok(Some(record)) = db::get_pod(&conn, &repo_path, &pod_name.0) {
                    let _ = db::update_pod_status(&conn, record.id, db::PodStatus::Ready);
                }
                drop(conn);
                let _ = events_tx.send(DaemonEvent::PodStatusChanged {
                    repository: repo_path.to_string_lossy().into_owned(),
                    pod: pod_name.0,
                });
            });
        }

        Ok(())
    }

    fn delete_pod(
        &self,
        pod_name: PodName,
        repo_path: PathBuf,
        wait: bool,
        forget: bool,
    ) -> Result<()> {
        if forget && wait {
            return Err(anyhow::anyhow!("--forget cannot be combined with --wait"));
        }
        let lifecycle_lock = self.lifecycle_locks.for_pod(&repo_path, &pod_name.0);
        let lifecycle_guard = lifecycle_lock.acquire_for_delete();
        if forget {
            creation::forget(&repo_path, &pod_name.0)?;
            // Do not resolve the stored host: its kubeconfig or SSH setup may
            // have disappeared along with the infrastructure being forgotten.
            self.connections.remove_pod(&repo_path, &pod_name.0);
            self.cleanup_codex_runtime(&repo_path, &pod_name.0);
            self.container_ids
                .lock()
                .unwrap()
                .ids
                .remove(&(repo_path.clone(), pod_name.0.clone()));
            self.cleanup_local_pod_refs(&repo_path, &pod_name)?;
            let conn = self.db.lock().unwrap();
            db::delete_pod(&conn, &repo_path, &pod_name.0)?;
            drop(conn);
            self.emit_status_changed(&repo_path, &pod_name.0);
            return Ok(());
        }
        self.validate_named_scope(&repo_path, &pod_name.0, None)?;
        self.delete_pod_impl(
            pod_name,
            repo_path,
            wait,
            Some(lifecycle_guard),
            PodConnectionDisposition::Remove,
        )
    }

    fn list_pods(
        &self,
        repo_path: PathBuf,
        mode: PodListMode,
        sync_refs: bool,
    ) -> Result<Vec<PodInfo>> {
        self.list_pods_on_host(repo_path, mode, sync_refs, None)
    }

    fn list_pods_on_host(
        &self,
        repo_path: PathBuf,
        mode: PodListMode,
        sync_refs: bool,
        host: Option<Host>,
    ) -> Result<Vec<PodInfo>> {
        let (sync, offline) = match mode {
            PodListMode::Cached => (false, false),
            PodListMode::Sync => (true, false),
            PodListMode::Offline => (false, true),
        };
        if offline && sync_refs {
            return Err(anyhow::anyhow!("offline listing cannot sync Git refs"));
        }
        let filter_host = host.clone();
        let selected_host = if sync {
            Some(crate::enter::determine_host(&repo_path, host)?.resolve_docker_engine()?)
        } else {
            None
        };
        let inventory = match selected_host.as_ref() {
            Some(host) => Some(self.sync_inventory(&repo_path, host)?),
            None => None,
        };
        let conn = self.db.lock().unwrap();
        let mut db_pods = Vec::new();
        for pod in db::list_pods(&conn, &repo_path)? {
            if let Some(selected) = filter_host.as_ref() {
                let stored: Host = serde_json::from_str(&pod.host)?;
                if !inventory::matches_host(selected, &stored) {
                    continue;
                }
            }
            db_pods.push(pod);
        }
        drop(conn);

        if sync_refs {
            let sync_pods: Vec<_> = db_pods
                .iter()
                .filter(|pod| {
                    inventory.as_ref().is_none_or(|items| {
                        items
                            .get(&pod.name)
                            .is_some_and(|info| info.status == PodStatus::Running)
                    })
                })
                .cloned()
                .collect();
            self.sync_list_pod_refs(&repo_path, &sync_pods)?;
        }

        let mut status_maps: HashMap<String, Option<HashMap<String, PodBackendInfo>>> =
            HashMap::new();
        if let Some(inventory) = inventory {
            status_maps.insert(
                serde_json::to_string(
                    selected_host
                        .as_ref()
                        .context("sync has no selected host")?,
                )?,
                Some(inventory),
            );
        }

        // A successful backend query is authoritative for all of that
        // host's pods: record ids for containers that exist, drop ids
        // for containers that are gone, and mark the host warmed so
        // gone containers do not trigger a re-query on every list.
        {
            let mut cache = self.container_ids.lock().unwrap();
            for pod in &db_pods {
                let Some(Some(status_map)) = status_maps.get(&pod.host) else {
                    continue;
                };
                match status_map.get(&pod.name) {
                    Some(info) => {
                        cache.ids.insert(
                            (repo_path.clone(), pod.name.clone()),
                            info.container_id.clone(),
                        );
                    }
                    None => {
                        cache.ids.remove(&(repo_path.clone(), pod.name.clone()));
                    }
                }
                cache
                    .warmed_hosts
                    .insert((repo_path.clone(), pod.host.clone()));
            }
        }

        let mut pods = Vec::new();
        for pod in db_pods {
            let host = serde_json::from_str::<Host>(&pod.host).ok();
            let is_remote = host.as_ref().is_some_and(|h| h.is_remote());

            let status = if sync && status_maps.contains_key(&pod.host) {
                let container_info = status_maps
                    .get(&pod.host)
                    .and_then(|m| m.as_ref())
                    .and_then(|status_map| status_map.get(&pod.name));

                match pod.status {
                    db::PodStatus::Ready => match container_info {
                        Some(info) => info.status.clone(),
                        None => {
                            if is_remote && status_maps.get(&pod.host).is_none_or(|m| m.is_none()) {
                                PodStatus::Disconnected
                            } else {
                                PodStatus::Gone
                            }
                        }
                    },
                    db::PodStatus::Initializing => PodStatus::Starting,
                    db::PodStatus::Error => match container_info {
                        Some(info) => info.status.clone(),
                        None => {
                            if is_remote && status_maps.get(&pod.host).is_none_or(|m| m.is_none()) {
                                PodStatus::Disconnected
                            } else {
                                PodStatus::Stopped
                            }
                        }
                    },
                    db::PodStatus::Stopping => PodStatus::Stopping,
                    db::PodStatus::Deleting => PodStatus::Deleting,
                    db::PodStatus::DeleteFailed => PodStatus::Broken,
                }
            } else {
                let connection_status = self.connections.pod_status(&repo_path, &pod.name);
                cached_pod_status(pod.status, connection_status)
            };

            let container_id = {
                let cache = self.container_ids.lock().unwrap();
                cache
                    .ids
                    .get(&(repo_path.clone(), pod.name.clone()))
                    .cloned()
                    .or_else(|| {
                        if !cache
                            .warmed_hosts
                            .contains(&(repo_path.clone(), pod.host.clone()))
                            && !pod.container_id.is_empty()
                        {
                            Some(pod.container_id.clone())
                        } else {
                            None
                        }
                    })
            };

            let git_info = compute_git_info(&repo_path, &pod.name);

            let display_host = host
                .map(|h| h.to_string())
                .unwrap_or_else(|| pod.host.clone());

            let (claude_state, codex_state) = if status == PodStatus::Running {
                (
                    self.connections.claude_state(&repo_path, &pod.name),
                    self.connections.codex_state(&repo_path, &pod.name),
                )
            } else {
                (None, None)
            };

            pods.push(PodInfo {
                name: pod.name,
                status,
                created: pod.created_at.format("%Y-%m-%d %H:%M").to_string(),
                host: display_host,
                repo_state: git_info.as_ref().map(|g| g.repo_state.clone()),
                container_id,
                last_commit_time: git_info.map(|g| g.last_commit_time),
                claude_state,
                codex_state,
            });
        }

        for (host, inventory) in &status_maps {
            if let Some(inventory) = inventory {
                for (name, info) in inventory {
                    if pods.iter().any(|pod| &pod.name == name) {
                        continue;
                    }
                    pods.push(PodInfo {
                        name: name.clone(),
                        status: info.status.clone(),
                        created: String::new(),
                        host: serde_json::from_str::<Host>(host)?.to_string(),
                        repo_state: None,
                        container_id: Some(info.container_id.clone()),
                        last_commit_time: None,
                        claude_state: None,
                        codex_state: None,
                    });
                }
            }
        }
        let locks = self.lifecycle_locks.locks.lock().unwrap();
        for ((repository, name), lock) in locks.iter() {
            if repository != &repo_path || pods.iter().any(|pod| &pod.name == name) {
                continue;
            }
            let Some(lock) = lock.upgrade() else { continue };
            let state = lock.state.lock().unwrap();
            if state.tasks.is_empty() {
                continue;
            }
            pods.push(PodInfo {
                name: name.clone(),
                status: PodStatus::Starting,
                created: String::new(),
                host: state.host.clone(),
                repo_state: None,
                container_id: None,
                last_commit_time: None,
                claude_state: None,
                codex_state: None,
            });
        }
        Ok(pods)
    }

    fn review_plan(
        &self,
        repo_path: PathBuf,
        pod_name: PodName,
        paths: Vec<String>,
    ) -> Result<crate::review::ReviewPlan> {
        let conn = self.db.lock().unwrap();
        let pod = db::get_pod(&conn, &repo_path, &pod_name.0)?;
        drop(conn);
        if pod.is_none() {
            return Err(anyhow::anyhow!("pod '{pod_name}' does not exist"));
        }
        crate::review::build_review_plan(&repo_path, &pod_name.0, &paths)
    }

    fn delete_all_pods(&self) -> Result<u32> {
        let conn = self.db.lock().unwrap();
        let all_pods = db::list_all_pods(&conn)?;
        drop(conn);

        let mut deleted = 0u32;
        for pod in &all_pods {
            let repo_path = Path::new(&pod.repo_path);
            let pod_name = &pod.name;
            let host = match serde_json::from_str::<Host>(&pod.host) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("warning: pod '{pod_name}' has invalid host record: {e}");
                    continue;
                }
            };
            let result = match self.compose_project_from_record(pod, &host) {
                Ok(Some(project)) => self.host_executor(&host).and_then(|executor| {
                    block_on(project.delete_instance(&executor, &creation::id(&pod.token)))
                }),
                Ok(None) => self.host_executor(&host).and_then(|e| {
                    if pod.container_id.is_empty() {
                        block_on(e.delete_creation_async(&creation::id(&pod.token)))
                    } else {
                        e.delete(&pod.container_id)
                    }
                }),
                Err(e) => Err(e),
            };
            match result {
                Ok(()) => {
                    self.container_ids
                        .lock()
                        .unwrap()
                        .ids
                        .remove(&(repo_path.to_path_buf(), pod.name.clone()));
                    deleted += 1;
                }
                Err(e) => eprintln!("warning: failed to delete pod '{pod_name}': {e}"),
            }
        }

        Ok(deleted)
    }

    fn list_ports(&self, pod_name: PodName, repo_path: PathBuf) -> Result<Vec<PortInfo>> {
        self.validate_named_scope(&repo_path, &pod_name.0, None)?;
        let (pod_rec, ports) = {
            let conn = self.db.lock().unwrap();
            let pod_rec = db::get_pod(&conn, &repo_path, &pod_name.0)?.context("pod not found")?;
            let ports = db::list_forwarded_ports(&conn, pod_rec.id)?;
            (pod_rec, ports)
        };
        let devcontainer = compatibility::parse_devcontainer(&pod_rec)?;
        let ports_attributes = devcontainer.ports_attributes.unwrap_or_default();
        let other_ports_attributes = devcontainer.other_ports_attributes;
        let agent_service = if pod_rec.agent_service.is_empty() {
            None
        } else {
            Some(pod_rec.agent_service.as_str())
        };
        Ok(ports
            .into_iter()
            .map(|port| {
                let attributes = forwarded_port_attributes(
                    &port.service,
                    port.container_port,
                    agent_service,
                    &ports_attributes,
                    &other_ports_attributes,
                );
                PortInfo {
                    service: port.service,
                    container_port: port.container_port,
                    local_port: port.local_port,
                    label: port.label,
                    protocol: attributes.and_then(|attributes| attributes.protocol),
                    on_auto_forward: attributes.and_then(|attributes| attributes.on_auto_forward),
                }
            })
            .collect())
    }

    fn add_forwarded_port(&self, request: AddForwardedPortRequest) -> Result<PortInfo> {
        let lifecycle = self
            .lifecycle_locks
            .for_pod(&request.repo_path, &request.pod_name.0);
        let _lease = lifecycle.queue()?.acquire(|| {})?;
        self.validate_named_scope(&request.repo_path, &request.pod_name.0, None)?;
        let AddForwardedPortRequest {
            pod_name,
            repo_path,
            service,
            container_port,
            local_port,
            label,
        } = request;

        let (pod_record, host, service) = {
            let conn = self.db.lock().unwrap();
            let pod_rec = db::get_pod(&conn, &repo_path, &pod_name.0)?
                .with_context(|| format!("pod '{}' not found", pod_name.0))?;
            let service = if pod_rec.compose_config.is_empty() {
                if let Some(service) = service.as_deref() {
                    return Err(anyhow::anyhow!(
                        "--service '{service}' is valid only for dockerComposeFile pods"
                    ));
                }
                String::new()
            } else {
                let service = service
                    .clone()
                    .unwrap_or_else(|| pod_rec.agent_service.clone());
                crate::compose::Model::parse(pod_rec.compose_config.clone())?
                    .validate_service(&service)?;
                service
            };
            let existing = db::list_forwarded_ports(&conn, pod_rec.id)?;
            if let Some(dup) = existing
                .iter()
                .find(|p| p.service == service && p.container_port == container_port)
            {
                let local = dup.local_port;
                let name = &pod_name.0;
                return Err(anyhow::anyhow!(
                    "container port {container_port} for service '{service}' is already forwarded on pod '{name}' (local port {local})"
                ));
            }
            let host: Host =
                serde_json::from_str(&pod_rec.host).context("parsing stored host for pod")?;
            (pod_rec, host, service)
        };
        let pod_record = block_on(self.resolve_legacy_record(&pod_record))?;
        let db_pod_id = pod_record.id;
        let pod_connection = self.configure_pod_connection_ssh_agent(
            &pod_name,
            &repo_path,
            &host,
            &pod_record.token,
        )?;

        let executor = self.host_executor(&host)?;
        let exec_pod_id = compatibility::pod_id(&pod_record)?;
        let compose_project = self.compose_project_from_record(&pod_record, &host)?;
        let agent_container = match compose_project.as_ref() {
            Some(project) => project.one_service_container(&pod_record.agent_service)?,
            None => {
                if pod_record.container_id.is_empty() {
                    exec_pod_id.as_str().to_string()
                } else {
                    pod_record.container_id.clone()
                }
            }
        };
        if pod_record.protocol == db::PodProtocol::MultiClient {
            if let Some(project) = compose_project.as_ref() {
                project.inject_rumpel_into_sidecars(&pod_record.agent_service)?;
            }
        }
        let target_container = forwarding_container(
            &service,
            &agent_container,
            if pod_record.agent_service.is_empty() {
                None
            } else {
                Some(&pod_record.agent_service)
            },
            compose_project.as_ref(),
        )?;
        let status = executor.status(&target_container)?;
        if status != PodStatus::Running {
            let name = &pod_name.0;
            return Err(anyhow::anyhow!(
                "pod '{name}' is not running (status: {status:?})"
            ));
        }

        // Reserve every host port already promised to any pod so we
        // never hand out a duplicate, even when the saved listener is
        // currently down.
        let allocated: std::collections::HashSet<u16> = {
            let conn = self.db.lock().unwrap();
            db::get_all_allocated_local_ports(&conn)?
                .into_iter()
                .collect()
        };

        let listener = match local_port {
            Some(requested) => {
                if allocated.contains(&requested) {
                    return Err(anyhow::anyhow!(
                        "local port {requested} is already used by another forward"
                    ));
                }
                block_on(tokio::net::TcpListener::bind(format!(
                    "127.0.0.1:{requested}"
                )))
                .with_context(|| format!("binding local port {requested}"))?
            }
            None => block_on(bind_near(container_port, &allocated))
                .context("binding host listener for forward-port")?,
        };
        let actual_local_port = listener.local_addr()?.port();

        {
            let conn = self.db.lock().unwrap();
            db::insert_forwarded_port(
                &conn,
                db_pod_id,
                &service,
                container_port,
                actual_local_port,
                &label,
            )?;
        }

        let handle = crate::exec_proxy::start_exec_proxy_on_listener_in_container(
            listener,
            executor,
            target_container,
            container_port,
        )?;
        pod_connection.add_forwarded_port(handle);

        Ok(PortInfo {
            service,
            container_port,
            local_port: actual_local_port,
            label,
            protocol: None,
            on_auto_forward: None,
        })
    }

    fn connect_pod(&self, request: ConnectPodRequest) -> Result<()> {
        self.remember_client_context(&request.repo_path, &request.client_context);
        // A known stop must fail connect immediately; waiting for its lease
        // would hide the status until that operation finishes.
        let host = {
            let conn = self.db.lock().unwrap();
            let record = db::get_pod(&conn, &request.repo_path, &request.pod_name)?
                .with_context(|| format!("pod '{}' not found", request.pod_name))?;
            Self::validate_connect_status(&request.pod_name, record.status, record.protocol)?;
            serde_json::from_str::<Host>(&record.host)?.to_string()
        };
        let lock = self
            .lifecycle_locks
            .for_pod(&request.repo_path, &request.pod_name);
        let this = self.handle();
        let handle = lock.spawn(
            host,
            "connect",
            request.pod_name.clone(),
            None,
            async move { this.connect_pod_impl_async(request).await },
        )?;
        block_on(handle).map_err(startup_join_error)?
    }

    fn inspect_pod(&self, request: ConnectPodRequest) -> Result<serde_json::Value> {
        let record = db::get_pod(
            &self.db.lock().unwrap(),
            &request.repo_path,
            &request.pod_name,
        )?
        .context("pod is not known locally. Use list --sync to discover it")?;
        self.validate_pod_scope(&record, &request.repo_path, request.client_context.host)?;
        if record.manifest.is_empty() {
            return Err(anyhow::anyhow!("this pod has no creation manifest"));
        }
        let mut value: serde_json::Value = serde_json::from_str(&record.manifest)?;
        let object = value
            .as_object_mut()
            .context("invalid stored pod metadata")?;
        object.remove("token");
        object.insert("container_id".into(), record.container_id.into());
        object.insert("host".into(), serde_json::from_str(&record.host)?);
        Ok(value)
    }

    fn prepared_pod_connection(
        &self,
        request: ConnectPodRequest,
    ) -> Result<Option<PreparedPodConnection>> {
        self.prepared_connection(request, false)
    }

    fn claude_connection(&self, request: ConnectPodRequest) -> Result<Option<ClaudeConnection>> {
        Ok(self
            .prepared_connection(request, true)?
            .map(|connection| ClaudeConnection {
                container_url: connection.container_url,
                container_token: connection.container_token,
                container_repo_path: connection.container_repo_path,
            }))
    }

    fn ensure_claude_config(&self, request: EnsureClaudeConfigRequest) -> Result<()> {
        let pod_id = {
            let conn = self.db.lock().unwrap();
            let pod_rec = db::get_pod(&conn, &request.repo_path, &request.pod_name.0)?
                .context("pod not found")?;
            if db::has_claude_config_copied(&conn, pod_rec.id)? {
                return Ok(());
            }
            pod_rec.id
        };

        let pod = PodClient::new(&request.container_url, &request.container_token)?;

        copy_claude_config_via_pod(
            &pod,
            &request.repo_path,
            &request.container_repo_path,
            request.permission_hook,
            request.copy_sessions,
        )?;

        // Mark as copied only after the full copy succeeds.
        // If this DB write fails, the next invocation will redo the copy,
        // which is fine -- overwriting complete files is idempotent.
        let conn = self.db.lock().unwrap();
        db::mark_claude_config_copied(&conn, pod_id)?;

        Ok(())
    }

    fn ensure_pi_config(&self, request: EnsurePiConfigRequest) -> Result<()> {
        {
            let conn = self.db.lock().unwrap();
            db::get_pod(&conn, &request.repo_path, &request.pod_name.0)?
                .context("Pod not found")?;
        };

        let pod = PodClient::new(&request.container_url, &request.container_token)?;

        if pod
            .get_state()
            .context("checking existing pi state")?
            .has_pi_config
        {
            return Ok(());
        }

        copy_pi_config_via_pod(&pod, request.trust_workspace)?;

        Ok(())
    }

    fn ensure_ssh_agent(&self, pod_name: PodName, repo_path: PathBuf) -> Result<PathBuf> {
        let config = load_json_config(&repo_path)?;
        if config.ssh_agent.ambient {
            let pod_name = &pod_name.0;
            return Err(anyhow::anyhow!(
                "pod '{pod_name}' uses ambient SSH agent forwarding, which must be managed with ssh-add directly"
            ));
        }
        let record = {
            let conn = self.db.lock().unwrap();
            db::get_pod(&conn, &repo_path, &pod_name.0)?.context("pod not found")?
        };
        let host: Host =
            serde_json::from_str(&record.host).context("parsing stored host for pod")?;
        let host = host
            .resolve_docker_engine()
            .context("resolving container engine for pod")?;
        let connection =
            self.configure_pod_connection_ssh_agent(&pod_name, &repo_path, &host, &record.token)?;
        connection.ensure_ssh_agent()
    }

    fn subscribe_pod_reconnect(
        &self,
        repo_path: &Path,
        pod_name: &str,
        client_context: &ClientContext,
    ) -> Result<Option<tokio::sync::broadcast::Receiver<reconnect::ReconnectEvent>>> {
        self.remember_client_context(repo_path, client_context);
        let lifecycle = self.lifecycle_locks.for_pod(repo_path, pod_name);
        let _guard = lifecycle.queue()?.acquire(|| {})?;
        if let Some(connection) = self.connections.pod(repo_path, pod_name) {
            if connection.status() == PodConnectionStatus::Stopped {
                return Ok(None);
            }
            let receiver = connection.subscribe();
            if !connection.git_tunnel_supervision_enabled() {
                connection.enable_git_tunnel_supervision();
            }
            self.connections
                .get_or_create_host(&connection.host())?
                .request_probe();
            return Ok(Some(receiver));
        }
        let record = db::get_pod(&self.db.lock().unwrap(), repo_path, pod_name)?;
        let Some(record) = record else {
            return Ok(None);
        };
        match record.status {
            db::PodStatus::Ready => {}
            db::PodStatus::Initializing
            | db::PodStatus::Error
            | db::PodStatus::Stopping
            | db::PodStatus::Deleting
            | db::PodStatus::DeleteFailed => return Ok(None),
        }
        let host: Host = serde_json::from_str(&record.host)?;
        let host = host.resolve_docker_engine()?;
        let connection = self.configure_pod_connection_ssh_agent(
            &PodName(pod_name.into()),
            repo_path,
            &host,
            &record.token,
        )?;
        let receiver = connection.subscribe();
        connection.enable_git_tunnel_supervision();
        self.connections.get_or_create_host(&host)?.request_probe();
        Ok(Some(receiver))
    }

    fn subscribe_events(&self) -> Option<tokio::sync::broadcast::Receiver<DaemonEvent>> {
        Some(self.events_tx.subscribe())
    }

    fn notify_pod_review_changed(&self, repo_path: &Path, pod_name: &str) -> Result<()> {
        let conn = self.db.lock().unwrap();
        if db::get_pod(&conn, repo_path, pod_name)?.is_none() {
            return Err(anyhow::anyhow!("pod '{pod_name}' not found"));
        }
        drop(conn);
        self.emit_event(DaemonEvent::PodReviewChanged {
            repository: repo_path.to_string_lossy().into_owned(),
            pod: pod_name.to_string(),
        });
        Ok(())
    }
}

pub fn run_daemon() -> Result<()> {
    // Initialize database
    let db_path = db::db_path()?;
    let db_conn = db::open_db(&db_path)?;
    let db = Arc::new(Mutex::new(db_conn));

    // Enter the runtime context so UnixListener::bind can register with the reactor
    let _guard = crate::async_runtime::RUNTIME.enter();

    // Create shared state for the git HTTP server.  The server
    // validates tokens by querying the database directly.
    let ambient_ssh_agents = AmbientSshAgents::default();
    let git_server_state = SharedGitServerState::new(db.clone(), ambient_ssh_agents.clone());

    // When RUMPELPOD_TEST_LLM_OFFLINE is set (to any value), enable
    // the LLM cache proxy on the git HTTP server so containers can
    // route API requests through the tunnel for deterministic caching.
    let llm_cache_proxy = std::env::var("RUMPELPOD_TEST_LLM_OFFLINE").ok().map(|_| {
        let cache_base_dir =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../llm-cache");
        for subdir in ["claude-cli", "codex", "grok"] {
            let dir = cache_base_dir.join(subdir);
            std::fs::create_dir_all(dir.join("response")).expect("create llm-cache response dir");
            std::fs::create_dir_all(dir.join("request")).expect("create llm-cache request dir");
        }
        crate::llm::cache_proxy::LlmCacheProxyState { cache_base_dir }
    });

    // Git HTTP server on localhost, used as the tunnel target.
    // Containers reach it via the exec tunnel, not directly.
    let cache_proxy_enabled = llm_cache_proxy.is_some();
    let localhost_server =
        GitHttpServer::start("127.0.0.1", 0, git_server_state.clone(), llm_cache_proxy)
            .context("starting git HTTP server on localhost")?;

    // In test mode the cache proxy is reachable via the daemon's
    // localhost git HTTP server; write the port to a sibling of the
    // daemon socket so test code (running on the host) can discover
    // it without going through a pod.
    if cache_proxy_enabled {
        if let Ok(socket) = socket_path() {
            if let Some(parent) = socket.parent() {
                let port_path = parent.join("llm-cache-proxy-port");
                if let Err(e) = std::fs::write(&port_path, localhost_server.port.to_string()) {
                    eprintln!("warning: failed to write {}: {e}", port_path.display());
                }
            }
        }
    }

    let mut listenfd = ListenFd::from_env();
    let listener = if let Some(listener) = listenfd
        .take_unix_listener(0)
        .context("failed to take inherited unix listener")?
    {
        listener.set_nonblocking(true)?;
        UnixListener::from_std(listener)?
    } else {
        let socket = socket_path()?;

        // The fallback socket dir (/tmp/rumpelpod-<uid>/) may not exist yet
        if let Some(parent) = socket.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                let parent = parent.display();
                format!("failed to create {parent}")
            })?;
        }

        // Remove stale socket file if it exists
        if socket.exists() {
            std::fs::remove_file(&socket)?;
        }
        UnixListener::bind(&socket).with_context(|| {
            let socket = socket.display();
            format!("failed to bind to {socket}")
        })?
    };

    let (events_tx, _) = tokio::sync::broadcast::channel(256);
    let connections = Connections::new(events_tx.clone());

    let daemon = Arc::new_cyclic(|weak| DaemonServer {
        this: weak.clone(),
        db: db.clone(),
        localhost_server_port: localhost_server.port,
        connections,
        pty_sessions: crate::pty_session::PtySessions::new(),
        container_ids: Mutex::new(ContainerIdCache::default()),
        events_tx,
        lifecycle_locks: PodLifecycleLocks::default(),
        ambient_ssh_agents,
    });

    daemon.restore_processing_pods()?;
    daemon.connections.start();
    daemon.start_creation_cleanup();
    let git_daemon = daemon.clone();
    daemon
        .connections
        .start_git_supervisor(move |pod, host| git_daemon.try_repair_git_tunnel(pod, host));

    // Keep the server alive for the lifetime of the daemon.
    let _localhost_server = localhost_server;

    let extra_routes = crate::codex::daemon_routes(daemon.clone())
        .merge(crate::exec::daemon_routes(daemon.clone()));
    protocol::serve_daemon(daemon, listener, extra_routes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_upstream_preserves_host() {
        let set = std::collections::HashSet::new();
        assert_eq!(
            rewrite_upstream(Some("host/master"), "S", "N", &set).as_deref(),
            Some("host/master")
        );
    }

    #[test]
    fn rewrite_upstream_remaps_source_primary() {
        let set = std::collections::HashSet::new();
        assert_eq!(
            rewrite_upstream(Some("rumpelpod/S"), "S", "N", &set).as_deref(),
            Some("rumpelpod/N")
        );
        assert_eq!(
            rewrite_upstream(Some("rumpelpod/feature@S"), "S", "N", &set).as_deref(),
            Some("rumpelpod/feature@N")
        );
    }

    #[test]
    fn rewrite_upstream_preserves_other_pods() {
        let set = std::collections::HashSet::new();
        assert_eq!(
            rewrite_upstream(Some("rumpelpod/other"), "S", "N", &set).as_deref(),
            Some("rumpelpod/other")
        );
        assert_eq!(
            rewrite_upstream(Some("rumpelpod/x@other"), "S", "N", &set).as_deref(),
            Some("rumpelpod/x@other")
        );
    }

    #[test]
    fn rewrite_upstream_local_primary_renamed() {
        let set = std::collections::HashSet::new();
        assert_eq!(
            rewrite_upstream(Some("S"), "S", "N", &set).as_deref(),
            Some("N")
        );
    }

    #[test]
    fn rewrite_upstream_local_secondary_kept_when_present() {
        let mut set = std::collections::HashSet::new();
        set.insert("feature".to_string());
        assert_eq!(
            rewrite_upstream(Some("feature"), "S", "N", &set).as_deref(),
            Some("feature")
        );
    }

    #[test]
    fn rewrite_upstream_local_unknown_dropped() {
        let set = std::collections::HashSet::new();
        assert_eq!(rewrite_upstream(Some("ghost"), "S", "N", &set), None);
    }

    #[test]
    fn local_env_round_trips() {
        let mut env = HashMap::new();
        env.insert("A".to_string(), "1".to_string());
        env.insert("B".to_string(), "two=2".to_string());
        let json = serialize_local_env(&env);
        let back = deserialize_local_env(&json).unwrap();
        assert_eq!(back, env);
    }
}
