// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Per-host connection objects.
//!
//! One `HostConnection` per `Host` (localhost, ssh remote, k8s
//! cluster).  The connection owns whatever state is needed to talk
//! to that host:
//!
//! * `Localhost`: direct container engine probes.
//! * `Ssh`: direct `ssh ... <engine> system dial-stdio` probes.  Docker
//!   clients create their own SSH-backed transports; podman clients go
//!   through a per-host `PodmanSshProxy` owned by the connection.
//! * `Kubernetes`: a cached `kube` client.
//!
//! Callers (typically `Executor::new`) can trigger a short liveness
//! probe before using a host.  Each connection also runs
//! a single background monitor that owns reconnection and liveness for
//! that host: one retry loop per host, not one per pod.  The monitor
//! publishes liveness on a `watch` channel that pod loops wait on, and
//! `request_probe` lets a waiter ask for an immediate check instead of
//! waiting out the heartbeat.
//!
//! Connections know nothing about pods or executors.  They publish
//! liveness on a per-connection `watch` channel and also emit
//! `HostConnectionEvent`s on a daemon-wide mpsc channel; `Connections`
//! is the single reader and decides what to do per pod on
//! `Connected`/`Disconnected` transitions.

use std::collections::HashMap;
use std::ffi::OsString;
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use log::{debug, info};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command as TokioCommand;
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::timeout;

use super::inventory::HostInventory;
use crate::async_command::ProcessGroup;
use crate::async_runtime::RUNTIME;
use crate::config::{ContainerEngine, Host};
use crate::executor::PodmanSshProxy;
use crate::k8s::K8sClient;

/// Identity of a host: collapses `Host::Kubernetes`'s extra fields
/// (registry, builder, node_selector, tolerations) down to what
/// actually determines which API server we are talking to.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub enum HostKey {
    Localhost {
        engine: ContainerEngine,
    },
    Ssh {
        destination: String,
        engine: ContainerEngine,
    },
    Kubernetes {
        context: String,
        namespace: String,
    },
}

impl HostKey {
    pub fn from_host(host: &Host) -> Self {
        match host {
            Host::Localhost { engine } => HostKey::Localhost { engine: *engine },
            Host::Ssh {
                ssh_destination,
                engine,
            } => HostKey::Ssh {
                destination: ssh_destination.clone(),
                engine: *engine,
            },
            Host::Kubernetes {
                context, namespace, ..
            } => HostKey::Kubernetes {
                context: context.clone(),
                namespace: namespace.clone(),
            },
        }
    }
}

impl std::fmt::Display for HostKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HostKey::Localhost { engine } => match engine {
                ContainerEngine::Auto | ContainerEngine::Docker => write!(f, "localhost"),
                ContainerEngine::Podman => write!(f, "localhost (podman)"),
            },
            HostKey::Ssh {
                destination,
                engine,
            } => match engine {
                ContainerEngine::Auto | ContainerEngine::Docker => write!(f, "ssh://{destination}"),
                ContainerEngine::Podman => write!(f, "ssh://{destination} (podman)"),
            },
            HostKey::Kubernetes { context, namespace } => {
                write!(f, "k8s:{context}/{namespace}")
            }
        }
    }
}

/// Liveness of a host connection, published on a per-connection
/// `watch` channel.  Pod loops subscribe and wait for `Connected`
/// before attempting their pod endpoint, so the single per-host
/// monitor owns reconnection and pods merely follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStatus {
    Connected,
    Disconnected,
}

/// Events emitted to the daemon when a connection's state flips.
///
/// `GaveUp` is reserved for a future eviction path (no producer
/// today) so the central reader can already match on it.
#[derive(Debug, Clone)]
pub enum HostConnectionEvent {
    Connected(HostKey),
    Disconnected(HostKey),
    #[allow(dead_code)]
    GaveUp(HostKey),
}

pub type HostConnectionEventTx = mpsc::UnboundedSender<HostConnectionEvent>;
pub type HostConnectionEventRx = mpsc::UnboundedReceiver<HostConnectionEvent>;

/// Daemon-wide registry of host connections, deduplicating live
/// connections by `HostKey`.  The registry holds strong references so
/// a host stays up for the daemon lifetime once used.
/// All connections share a single mpsc sender so `Connections` can
/// match host events to per-pod state.
pub struct HostConnectionRegistry {
    events_tx: HostConnectionEventTx,
    conns: Mutex<HashMap<HostKey, Arc<HostConnection>>>,
}

impl HostConnectionRegistry {
    pub fn new(events_tx: HostConnectionEventTx) -> Self {
        Self {
            events_tx,
            conns: Mutex::new(HashMap::new()),
        }
    }

    /// Look up an existing connection or build a new one for `host`.
    /// New connections start out down; their background monitor
    /// brings them up, and callers can also force an immediate probe
    /// via `HostConnection::ensure_connected` (e.g. `Executor::new`).
    pub fn get_or_create(&self, host: &Host) -> Result<Arc<HostConnection>> {
        Ok(self.register(host)?.0)
    }

    pub(super) fn register(&self, host: &Host) -> Result<(Arc<HostConnection>, bool)> {
        // Pods stored by pre-Podman versions carry `ContainerEngine::Auto`
        // in the database forever, since only a fresh launch resolves it
        // before storing the host.  Resolve here too so `Executor::new`,
        // which panics on an unresolved engine, always sees a concrete one.
        let host = host.clone().resolve_docker_engine()?;
        let host = &host;
        let key = HostKey::from_host(host);
        let mut conns = self.conns.lock().unwrap();
        if let Some(conn) = conns.get(&key) {
            return Ok((conn.clone(), false));
        }
        let conn = Arc::new(HostConnection::new(host, self.events_tx.clone())?);
        conns.insert(key, conn.clone());
        Ok((conn, true))
    }

    /// Return a live connection for `host` without creating one.  Used
    /// by paths like `list_pods` that should not implicitly start new
    /// connections.
    pub fn get(&self, host: &Host) -> Option<Arc<HostConnection>> {
        let host = host.clone().resolve_docker_engine().ok()?;
        let key = HostKey::from_host(&host);
        self.conns.lock().unwrap().get(&key).cloned()
    }

    pub(super) fn get_by_key(&self, key: &HostKey) -> Option<Arc<HostConnection>> {
        self.conns.lock().unwrap().get(key).cloned()
    }

    /// Remove the connection for `host` from the registry.  Used by
    /// the central reader on `GaveUp` events.
    pub fn remove(&self, key: &HostKey) -> Option<Arc<HostConnection>> {
        self.conns.lock().unwrap().remove(key)
    }
}

/// How often the background monitors verify liveness while connected.
const HEALTH_INTERVAL: Duration = Duration::from_secs(15);

const HOST_PROBE_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const HOST_PROBE_MAX_BACKOFF: Duration = Duration::from_secs(30);

struct HostProbeBackoff {
    delay: Duration,
}

impl HostProbeBackoff {
    fn new() -> Self {
        Self {
            delay: HOST_PROBE_INITIAL_BACKOFF,
        }
    }

    fn reset(&mut self) {
        self.delay = HOST_PROBE_INITIAL_BACKOFF;
    }

    fn next_delay(&mut self) -> Duration {
        let delay = crate::jitter(self.delay);
        self.delay = std::cmp::min(self.delay.saturating_mul(2), HOST_PROBE_MAX_BACKOFF);
        delay
    }
}

/// Per-host connection handle, behind `Arc` in the registry.
pub enum HostConnection {
    Localhost(Arc<LocalhostConnection>),
    Ssh(Arc<SshConnection>),
    Kubernetes(Arc<K8sConnection>),
}

impl HostConnection {
    // State-machine tests need stable liveness without a real container engine.
    #[cfg(test)]
    pub(super) fn connected_for_test() -> Self {
        let (status_tx, _) = watch::channel(HostStatus::Connected);
        HostConnection::Localhost(Arc::new(LocalhostConnection {
            inventory: HostInventory::default(),
            engine: ContainerEngine::Docker,
            events_tx: mpsc::unbounded_channel().0,
            status_tx,
            probe: Arc::new(Notify::new()),
            bring_up: tokio::sync::Mutex::new(()),
            _monitor: AbortOnDrop(RUNTIME.spawn(std::future::pending())),
        }))
    }

    /// Spawn a connection with one background liveness monitor for its host.
    pub fn new(host: &Host, events_tx: HostConnectionEventTx) -> Result<Self> {
        match host {
            Host::Localhost { engine } => Ok(HostConnection::Localhost(LocalhostConnection::new(
                *engine, events_tx,
            ))),
            Host::Ssh {
                ssh_destination,
                engine,
            } => Ok(HostConnection::Ssh(SshConnection::new(
                ssh_destination.clone(),
                *engine,
                events_tx,
            ))),
            Host::Kubernetes {
                context, namespace, ..
            } => Ok(HostConnection::Kubernetes(K8sConnection::new(
                context.clone(),
                namespace.clone(),
                events_tx,
            ))),
        }
    }

    pub fn key(&self) -> HostKey {
        match self {
            HostConnection::Localhost(c) => HostKey::Localhost { engine: c.engine() },
            HostConnection::Ssh(c) => c.key(),
            HostConnection::Kubernetes(c) => c.key(),
        }
    }

    pub(super) fn inventory(&self) -> Option<&HostInventory> {
        match self {
            HostConnection::Localhost(local) => Some(&local.inventory),
            HostConnection::Ssh(ssh) => Some(&ssh.inventory),
            HostConnection::Kubernetes(_) => None,
        }
    }

    /// Whether the connection currently has a live handle.  Cheap
    /// snapshot; does not attempt to bring the connection up.
    pub fn is_connected(&self) -> bool {
        self.status() == HostStatus::Connected
    }

    /// Current liveness snapshot.
    pub fn status(&self) -> HostStatus {
        match self {
            HostConnection::Localhost(_) => HostStatus::Connected,
            HostConnection::Ssh(c) => c.status(),
            HostConnection::Kubernetes(c) => c.status(),
        }
    }

    /// Subscribe to liveness transitions for this host.
    pub fn subscribe(&self) -> watch::Receiver<HostStatus> {
        match self {
            HostConnection::Localhost(c) => c.subscribe(),
            HostConnection::Ssh(c) => c.subscribe(),
            HostConnection::Kubernetes(c) => c.subscribe(),
        }
    }

    /// Ask the per-host monitor to probe now instead of waiting out its
    /// heartbeat.
    pub fn request_probe(&self) {
        match self {
            HostConnection::Localhost(c) => c.request_probe(),
            HostConnection::Ssh(c) => c.request_probe(),
            HostConnection::Kubernetes(c) => c.request_probe(),
        }
    }

    /// Verify the host connection. Localhost probes the engine, SSH runs
    /// a dial-stdio ping, and Kubernetes reuses a cached client when it
    /// still answers.
    pub fn ensure_connected(&self) -> Result<()> {
        crate::async_runtime::block_on(self.ensure_connected_async())
    }

    pub async fn ensure_connected_async(&self) -> Result<()> {
        match self {
            HostConnection::Localhost(c) => c.ensure_connected_async().await,
            HostConnection::Ssh(c) => c.ensure_connected_async().await,
            HostConnection::Kubernetes(c) => c.ensure_client_async().await.map(|_| ()),
        }
    }
}

/// Aborts the held tokio task on drop so monitors are torn down
/// when the connection is dropped from the registry.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// ============================================================
// Localhost
// ============================================================

pub struct LocalhostConnection {
    inventory: HostInventory,
    engine: ContainerEngine,
    events_tx: HostConnectionEventTx,
    status_tx: watch::Sender<HostStatus>,
    probe: Arc<Notify>,
    bring_up: tokio::sync::Mutex<()>,
    _monitor: AbortOnDrop,
}

impl LocalhostConnection {
    fn new(engine: ContainerEngine, events_tx: HostConnectionEventTx) -> Arc<Self> {
        let (status_tx, _) = watch::channel(HostStatus::Disconnected);
        let probe = Arc::new(Notify::new());
        Arc::new_cyclic(|weak: &Weak<LocalhostConnection>| {
            let task = RUNTIME.spawn(localhost_monitor(weak.clone(), probe.clone()));
            Self {
                inventory: HostInventory::default(),
                engine,
                events_tx,
                status_tx,
                probe,
                bring_up: tokio::sync::Mutex::new(()),
                _monitor: AbortOnDrop(task),
            }
        })
    }

    pub fn engine(&self) -> ContainerEngine {
        self.engine
    }

    fn subscribe(&self) -> watch::Receiver<HostStatus> {
        self.status_tx.subscribe()
    }

    fn request_probe(&self) {
        self.probe.notify_one();
    }

    fn set_status(&self, status: HostStatus) {
        let changed = self.status_tx.send_if_modified(|current| {
            if *current == status {
                false
            } else {
                self.inventory.connection_changed();
                *current = status;
                true
            }
        });
        if changed {
            let key = HostKey::Localhost {
                engine: self.engine,
            };
            let event = match status {
                HostStatus::Connected => HostConnectionEvent::Connected(key),
                HostStatus::Disconnected => HostConnectionEvent::Disconnected(key),
            };
            let _ = self.events_tx.send(event);
        }
    }

    pub fn ensure_connected(&self) -> Result<()> {
        crate::async_runtime::block_on(self.ensure_connected_async())
    }

    pub async fn ensure_connected_async(&self) -> Result<()> {
        // Queue delay is separate from the probe's own deadline. Many pods
        // reconnecting together must not accumulate one full probe per waiter.
        let _guard = timeout(ping_timeout(), self.bring_up.lock())
            .await
            .context("timed out waiting for another host probe; retry the connection")?;
        if ping_local_engine_async(self.engine).await {
            self.set_status(HostStatus::Connected);
            return Ok(());
        }

        self.set_status(HostStatus::Disconnected);
        let engine = self.engine.binary_name();
        Err(anyhow::anyhow!(
            "local {engine} engine failed to answer within {:?}",
            ping_timeout()
        ))
    }
}

async fn localhost_monitor(weak: Weak<LocalhostConnection>, probe: Arc<Notify>) {
    let mut backoff = HostProbeBackoff::new();
    let mut wait = HEALTH_INTERVAL;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = probe.notified() => {}
        }
        let Some(conn) = weak.upgrade() else { return };
        let key = HostKey::Localhost {
            engine: conn.engine,
        };
        let conn_for_probe = conn.clone();
        let connected =
            match tokio::task::spawn_blocking(move || conn_for_probe.ensure_connected()).await {
                Ok(Ok(())) => true,
                Ok(Err(e)) => {
                    debug!("{key}: local engine monitor probe failed: {e:#}");
                    false
                }
                Err(e) => {
                    debug!("{key}: local engine monitor task join error: {e}");
                    false
                }
            };
        drop(conn);

        wait = if connected {
            backoff.reset();
            HEALTH_INTERVAL
        } else {
            backoff.next_delay()
        };
    }
}

async fn ping_local_engine_async(engine: ContainerEngine) -> bool {
    match engine {
        ContainerEngine::Docker | ContainerEngine::Podman => {}
        ContainerEngine::Auto => {
            panic!("localhost connection has unresolved container engine auto")
        }
    }
    match timeout(ping_timeout(), async {
        TokioCommand::new(engine.binary_name())
            .arg("info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await
    })
    .await
    {
        Ok(Ok(status)) => status.success(),
        Ok(Err(e)) => {
            debug!("local engine probe failed: {e}");
            false
        }
        Err(_) => {
            debug!("local engine probe timed out after {:?}", ping_timeout());
            false
        }
    }
}

// ============================================================
// SSH
// ============================================================

pub struct SshConnection {
    inventory: HostInventory,
    destination: String,
    engine: ContainerEngine,
    events_tx: HostConnectionEventTx,
    /// Single source of truth for liveness; updated by `ensure_connected`
    /// and observed by pod loops waiting for the host to come back.
    status_tx: watch::Sender<HostStatus>,
    /// Wakes the background monitor for an immediate probe.
    probe: Arc<Notify>,
    /// Serializes probes so concurrent callers do not dial in parallel.
    bring_up: tokio::sync::Mutex<()>,
    /// Local proxy socket bridging the podman CLI to the remote API
    /// service.  Started on first use; lives as long as the connection.
    /// Always `None` for Docker hosts, which use `docker -H ssh://`.
    podman_proxy: Mutex<Option<Arc<PodmanSshProxy>>>,
    /// The single per-host retry/liveness loop.  Aborted on drop.
    _monitor: AbortOnDrop,
}

impl SshConnection {
    fn new(
        destination: String,
        engine: ContainerEngine,
        events_tx: HostConnectionEventTx,
    ) -> Arc<Self> {
        let (status_tx, _) = watch::channel(HostStatus::Disconnected);
        let probe = Arc::new(Notify::new());
        Arc::new_cyclic(|weak: &Weak<SshConnection>| {
            let task = RUNTIME.spawn(ssh_monitor(weak.clone(), probe.clone()));
            SshConnection {
                inventory: HostInventory::default(),
                destination,
                engine,
                events_tx,
                status_tx,
                probe,
                bring_up: tokio::sync::Mutex::new(()),
                podman_proxy: Mutex::new(None),
                _monitor: AbortOnDrop(task),
            }
        })
    }

    pub fn key(&self) -> HostKey {
        HostKey::Ssh {
            destination: self.destination.clone(),
            engine: self.engine,
        }
    }

    pub fn is_connected(&self) -> bool {
        *self.status_tx.borrow() == HostStatus::Connected
    }

    pub fn subscribe(&self) -> watch::Receiver<HostStatus> {
        self.status_tx.subscribe()
    }

    pub fn status(&self) -> HostStatus {
        *self.status_tx.borrow()
    }

    pub fn request_probe(&self) {
        self.probe.notify_one();
    }

    pub fn destination(&self) -> &str {
        &self.destination
    }

    pub fn engine(&self) -> ContainerEngine {
        self.engine
    }

    /// The local proxy socket through which the podman CLI reaches this
    /// host, starting the proxy on first use.
    /// Panics if called on a Docker host.
    pub fn podman_proxy(&self) -> Result<Arc<PodmanSshProxy>> {
        match self.engine {
            ContainerEngine::Docker => {
                panic!("podman_proxy() called on a Docker ssh host")
            }
            ContainerEngine::Podman => {}
            ContainerEngine::Auto => {
                panic!("container engine auto remained after resolve")
            }
        }
        let mut proxy = self.podman_proxy.lock().unwrap();
        if let Some(proxy) = proxy.as_ref() {
            return Ok(proxy.clone());
        }
        let started = Arc::new(PodmanSshProxy::start(&self.destination)?);
        *proxy = Some(started.clone());
        Ok(started)
    }

    /// Update liveness, emitting a host event only on a real transition.
    fn set_status(&self, status: HostStatus) {
        let changed = self.status_tx.send_if_modified(|current| {
            if *current != status {
                self.inventory.connection_changed();
                *current = status;
                true
            } else {
                false
            }
        });
        if changed {
            let key = self.key();
            match status {
                HostStatus::Connected => info!("{key}: host connection established"),
                HostStatus::Disconnected => info!("{key}: host connection lost; retrying"),
            }
            let event = match status {
                HostStatus::Connected => HostConnectionEvent::Connected(key),
                HostStatus::Disconnected => HostConnectionEvent::Disconnected(key),
            };
            let _ = self.events_tx.send(event);
        }
    }

    /// Verify that Docker answers through `ssh ... docker system
    /// dial-stdio` and record the result.  Both the demand-driven
    /// bring-up (`Executor::new`) and the background monitor go through
    /// here; `bring_up` serializes them so there is at most one dial in
    /// flight per host.
    pub fn ensure_connected(&self) -> Result<()> {
        crate::async_runtime::block_on(self.ensure_connected_async())
    }

    pub async fn ensure_connected_async(&self) -> Result<()> {
        // Queue delay is separate from the probe's own deadline. Many pods
        // reconnecting together must not accumulate one full probe per waiter.
        let _guard = timeout(ping_timeout(), self.bring_up.lock())
            .await
            .context("timed out waiting for another host probe; retry the connection")?;

        if ping_ssh_engine_async(&self.destination, self.engine).await {
            self.set_status(HostStatus::Connected);
            return Ok(());
        }

        self.set_status(HostStatus::Disconnected);
        let engine = self.engine.binary_name();
        Err(anyhow::anyhow!(
            "SSH {engine} transport to {} failed to answer /_ping within {:?}. \
             Check SSH configuration, remote {engine}, and API socket permissions.",
            self.key(),
            ping_timeout()
        ))
    }
}

/// Background monitor for an SSH connection: the single retry and
/// liveness loop per host.  Probes immediately, heartbeats while
/// connected, and backs off while down.  `request_probe` wakes it early
/// (e.g. when a pod loop sees its endpoint fail).  Holds only a `Weak`
/// so the connection can drop and abort it.
async fn ssh_monitor(weak: Weak<SshConnection>, probe: Arc<Notify>) {
    let mut backoff = HostProbeBackoff::new();
    loop {
        let Some(conn) = weak.upgrade() else { return };
        let key = conn.key();
        let conn_for_probe = conn.clone();
        let connected =
            match tokio::task::spawn_blocking(move || conn_for_probe.ensure_connected()).await {
                Ok(Ok(())) => true,
                Ok(Err(e)) => {
                    debug!("{key}: ssh monitor probe failed: {e:#}");
                    false
                }
                Err(e) => {
                    debug!("{key}: ssh monitor task join error: {e}");
                    false
                }
            };
        // Release the strong reference before sleeping so the connection
        // can be dropped (and this task aborted) while the monitor idles.
        drop(conn);

        let wait = if connected {
            backoff.reset();
            HEALTH_INTERVAL
        } else {
            backoff.next_delay()
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = probe.notified() => {}
        }
    }
}

fn ssh_dial_stdio_args(destination: &str, engine: ContainerEngine) -> Vec<OsString> {
    vec![
        OsString::from("-o"),
        OsString::from("BatchMode=yes"),
        OsString::from(destination),
        OsString::from(engine.binary_name()),
        OsString::from("system"),
        OsString::from("dial-stdio"),
    ]
}

/// Hard ceiling on the engine `/_ping` round-trip over SSH.
const PING_TIMEOUT: Duration = Duration::from_secs(30);

/// Tests can set `RUMPELPOD_HOST_PROBE_TIMEOUT_MS` so a dead SSH
/// transport fails in a few seconds instead of waiting out a laptop-
/// scale 30s hang.
fn ping_timeout() -> Duration {
    match std::env::var("RUMPELPOD_HOST_PROBE_TIMEOUT_MS") {
        Ok(raw) => match raw.parse::<u64>() {
            Ok(ms) if ms > 0 => Duration::from_millis(ms),
            Ok(_) | Err(_) => PING_TIMEOUT,
        },
        Err(_) => PING_TIMEOUT,
    }
}

async fn ping_ssh_engine_async(destination: &str, engine: ContainerEngine) -> bool {
    let destination = destination.to_string();
    let timeout_for = ping_timeout();
    match timeout(timeout_for, ping_ssh_engine_inner(destination, engine)).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            debug!("ssh engine ping failed: {e:#}");
            false
        }
        Err(_) => {
            debug!("ssh engine ping timed out after {timeout_for:?}");
            false
        }
    }
}

async fn ping_ssh_engine_inner(destination: String, engine: ContainerEngine) -> Result<()> {
    let mut child = TokioCommand::new("ssh")
        .args(ssh_dial_stdio_args(&destination, engine))
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("spawning ssh engine dial-stdio")?;
    let mut group = ProcessGroup::new(&child);

    let mut stdin = child.stdin.take().context("ssh child stdin missing")?;
    let mut stdout = child.stdout.take().context("ssh child stdout missing")?;

    let request = "GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    stdin
        .write_all(request.as_bytes())
        .await
        .context("writing engine ping request")?;
    stdin
        .shutdown()
        .await
        .context("closing engine ping request")?;

    let mut response = [0u8; 256];
    let n = stdout
        .read(&mut response)
        .await
        .context("reading engine ping response")?;
    let status = child.wait().await.context("waiting for ssh engine ping")?;
    group.completed(status);
    if !status.success() {
        return Err(anyhow::anyhow!(
            "ssh engine dial-stdio exited with {status}"
        ));
    }
    if n == 0 {
        return Err(anyhow::anyhow!("empty engine ping response"));
    }

    let response_str = String::from_utf8_lossy(&response[..n]);
    if response_str.starts_with("HTTP/1.1 200") || response_str.starts_with("HTTP/1.0 200") {
        Ok(())
    } else {
        Err(anyhow::anyhow!("unexpected engine ping response"))
    }
}

// ============================================================
// Kubernetes
// ============================================================

pub struct K8sConnection {
    context: String,
    namespace: String,
    events_tx: HostConnectionEventTx,
    state: Mutex<K8sState>,
    /// Single source of truth for liveness, mirroring `state.client`.
    status_tx: watch::Sender<HostStatus>,
    /// Wakes the background monitor for an immediate probe.
    probe: Arc<Notify>,
    bring_up: tokio::sync::Mutex<()>,
    _monitor: AbortOnDrop,
}

struct K8sState {
    client: Option<K8sClient>,
}

impl K8sConnection {
    fn new(context: String, namespace: String, events_tx: HostConnectionEventTx) -> Arc<Self> {
        let (status_tx, _) = watch::channel(HostStatus::Disconnected);
        let probe = Arc::new(Notify::new());
        Arc::new_cyclic(|weak: &Weak<K8sConnection>| {
            let task = RUNTIME.spawn(k8s_monitor(weak.clone(), probe.clone()));
            K8sConnection {
                context,
                namespace,
                events_tx,
                state: Mutex::new(K8sState { client: None }),
                status_tx,
                probe,
                bring_up: tokio::sync::Mutex::new(()),
                _monitor: AbortOnDrop(task),
            }
        })
    }

    pub fn key(&self) -> HostKey {
        HostKey::Kubernetes {
            context: self.context.clone(),
            namespace: self.namespace.clone(),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<HostStatus> {
        self.status_tx.subscribe()
    }

    pub fn status(&self) -> HostStatus {
        *self.status_tx.borrow()
    }

    pub fn request_probe(&self) {
        self.probe.notify_one();
    }

    /// Update liveness, emitting a host event only on a real transition.
    fn set_status(&self, status: HostStatus) {
        let changed = self.status_tx.send_if_modified(|current| {
            if *current != status {
                *current = status;
                true
            } else {
                false
            }
        });
        if changed {
            let event = match status {
                HostStatus::Connected => HostConnectionEvent::Connected(self.key()),
                HostStatus::Disconnected => HostConnectionEvent::Disconnected(self.key()),
            };
            let _ = self.events_tx.send(event);
        }
    }

    /// Return a usable `K8sClient`, building one if the connection
    /// is currently down or the cached client no longer answers
    /// the API server.  The returned client is a clone of the
    /// cached one (kube's `Client` is `Clone` and shares the
    /// underlying connection pool).
    pub fn ensure_client(&self) -> Result<K8sClient> {
        crate::async_runtime::block_on(self.ensure_client_async())
    }

    pub async fn ensure_client_async(&self) -> Result<K8sClient> {
        // Queue delay is separate from the probe's own deadline. Many pods
        // reconnecting together must not accumulate one full probe per waiter.
        let _guard = timeout(ping_timeout(), self.bring_up.lock())
            .await
            .context("timed out waiting for another host probe; retry the connection")?;

        let cached = {
            let state = self.state.lock().unwrap();
            state.client.clone()
        };

        if let Some(client) = cached {
            if check_k8s_alive_async(&client).await.is_ok() {
                self.set_status(HostStatus::Connected);
                return Ok(client);
            }
            // Stale client: clear and mark disconnected.
            self.state.lock().unwrap().client = None;
            self.set_status(HostStatus::Disconnected);
        }

        let client = match K8sClient::new_async(&self.context, &self.namespace).await {
            Ok(client) => client,
            Err(e) => {
                self.set_status(HostStatus::Disconnected);
                return Err(e).context("building kube client");
            }
        };
        // Cheap probe so we don't cache a client that fails on its
        // first real call.
        if let Err(e) = check_k8s_alive_async(&client).await {
            self.set_status(HostStatus::Disconnected);
            return Err(e);
        }
        {
            let mut state = self.state.lock().unwrap();
            state.client = Some(client.clone());
        }
        self.set_status(HostStatus::Connected);
        Ok(client)
    }
}

/// Background monitor for a k8s connection. `request_probe` wakes it early.
async fn k8s_monitor(weak: Weak<K8sConnection>, probe: Arc<Notify>) {
    let mut backoff = HostProbeBackoff::new();
    loop {
        let Some(conn) = weak.upgrade() else { return };
        let wait = if conn.status() == HostStatus::Connected {
            backoff.reset();
            HEALTH_INTERVAL
        } else {
            backoff.next_delay()
        };
        drop(conn);

        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = probe.notified() => {}
        }
        let Some(conn) = weak.upgrade() else { return };
        let key = conn.key();
        let conn_clone = conn.clone();
        match tokio::task::spawn_blocking(move || conn_clone.ensure_client()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => debug!("{key}: k8s monitor bring-up failed: {e:#}"),
            Err(e) => debug!("{key}: k8s monitor task join error: {e}"),
        }
    }
}

/// Cheap liveness check for a `K8sClient`.
async fn check_k8s_alive_async(client: &K8sClient) -> Result<()> {
    let fut = client.client().apiserver_version();
    timeout(Duration::from_secs(5), fut)
        .await
        .context("apiserver version timed out")?
        .context("apiserver version failed")?;
    Ok(())
}

#[cfg(test)]
fn args_to_strings(args: &[OsString]) -> Vec<String> {
    args.iter()
        .map(|arg| arg.to_string_lossy().to_string())
        .collect()
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    #[test]
    fn unavailable_host_probe_backoff_caps_at_thirty_seconds() {
        let mut backoff = HostProbeBackoff::new();

        for seconds in [1, 2, 4, 8, 16, 30, 30] {
            let upper = Duration::from_secs(seconds);
            let delay = backoff.next_delay();
            assert!(delay >= upper.div_f64(2.0));
            assert!(delay <= upper);
        }

        backoff.reset();
        let delay = backoff.next_delay();
        assert!(delay >= Duration::from_millis(500));
        assert!(delay <= HOST_PROBE_INITIAL_BACKOFF);
    }
}

#[cfg(test)]
mod ssh_tests {
    use super::*;

    fn assert_no_rumpelpod_ssh_policy(args: &[String]) {
        let joined = args.join(" ");
        for forbidden in [
            "ControlPath",
            "ControlMaster",
            "ControlPersist",
            "ServerAliveInterval",
            "ServerAliveCountMax",
        ] {
            assert!(
                !joined.contains(forbidden),
                "ssh args should not include {forbidden}: {joined}"
            );
        }
    }

    #[test]
    fn ssh_args_do_not_include_port() {
        let args = args_to_strings(&ssh_dial_stdio_args("dev", ContainerEngine::Docker));

        assert_eq!(
            args,
            vec![
                "-o",
                "BatchMode=yes",
                "dev",
                "docker",
                "system",
                "dial-stdio"
            ]
        );
        assert_no_rumpelpod_ssh_policy(&args);
        assert!(!args.iter().any(|arg| arg == "-p"));
    }

    #[test]
    fn ssh_args_use_podman_dial_stdio_for_podman_hosts() {
        let args = args_to_strings(&ssh_dial_stdio_args("dev", ContainerEngine::Podman));

        assert_eq!(
            args,
            vec![
                "-o",
                "BatchMode=yes",
                "dev",
                "podman",
                "system",
                "dial-stdio"
            ]
        );
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    fn localhost() -> Host {
        Host::Localhost {
            engine: ContainerEngine::Docker,
        }
    }

    #[test]
    fn registry_reuses_the_same_connection() {
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let registry = HostConnectionRegistry::new(events_tx);

        let conn = registry.get_or_create(&localhost()).unwrap();
        let same = registry.get_or_create(&localhost()).unwrap();
        assert!(Arc::ptr_eq(&conn, &same));
        drop(same);
        drop(conn);
        assert!(registry.get(&localhost()).is_some());
    }
}
