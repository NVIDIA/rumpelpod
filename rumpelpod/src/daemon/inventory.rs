// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use log::debug;
use tokio::sync::Mutex as AsyncMutex;

use super::host_connection::{HostConnection, HostKey, HostStatus};
use super::{db, DaemonServer};
use crate::config::{ContainerEngine, Host};
use crate::daemon::protocol::{PodInfo, PodName, PodStatus};
use crate::executor::{Executor, HostContainers, PodBackendInfo};
use crate::pod_metadata::Manifest;

const DISCOVERY_INTERVAL: Duration = Duration::from_secs(5);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);

type Checkout = (PathBuf, String);

#[derive(Clone)]
struct Snapshot {
    containers: HostContainers,
}

impl Snapshot {
    fn includes_instance(&self, name: &str, creation: &str) -> bool {
        self.containers
            .values()
            .filter_map(|ns| ns.as_ref().ok())
            .any(|ns| ns.get(name).is_some_and(|pod| pod.creation == creation))
    }

    fn remove_instance(&mut self, name: &str, creation: &str) {
        for pods in self
            .containers
            .values_mut()
            .filter_map(|ns| ns.as_mut().ok())
        {
            if pods.get(name).is_some_and(|pod| pod.creation == creation) {
                pods.remove(name);
            }
        }
    }

    fn namespace(&self, namespace: &str) -> Result<Option<&HashMap<String, PodBackendInfo>>> {
        self.containers
            .get(namespace)
            .map(|pods| {
                pods.as_ref()
                    .map_err(|message| anyhow::anyhow!("{namespace}: {message}"))
            })
            .transpose()
    }
}

#[derive(Default)]
struct InventoryState {
    generation: u64,
    last_attempt: Option<Instant>,
    snapshot: Option<Arc<Snapshot>>,
    // An engine reply may already be in flight when a deletion succeeds.
    removals_during_scan: Option<HashSet<(String, String)>>,
}

impl InventoryState {
    fn due(&self) -> bool {
        self.last_attempt
            .is_none_or(|last| last.elapsed() >= DISCOVERY_INTERVAL)
    }
}

#[derive(Default)]
struct CheckoutImport {
    // Sync and discovery share this gate; a named lifecycle operation keeps
    // its own pod lease and never has to wait for an unrelated scan.
    applied: Arc<AsyncMutex<Weak<Snapshot>>>,
    // Keep concurrent initial lists together until their binding is visible,
    // including the gap after the shared host scan has already completed.
    initial_lists: AtomicUsize,
}

#[derive(Default)]
pub(super) struct HostInventory {
    state: Mutex<InventoryState>,
    scan: AsyncMutex<()>,
    checkouts: Mutex<HashMap<Checkout, Arc<CheckoutImport>>>,
}

impl HostInventory {
    fn checkout(&self, scope: &Checkout) -> Arc<CheckoutImport> {
        self.checkouts
            .lock()
            .unwrap()
            .entry(scope.clone())
            .or_default()
            .clone()
    }

    pub(super) fn connection_changed(&self) {
        let mut state = self.state.lock().unwrap();
        state.generation += 1;
        state.last_attempt = None;
        state.snapshot = None;
        state.removals_during_scan = None;
    }

    fn remove_instance(&self, name: &str, creation: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(removals) = state.removals_during_scan.as_mut() {
            removals.insert((name.to_owned(), creation.to_owned()));
        }
        if let Some(snapshot) = state.snapshot.as_mut() {
            if snapshot.includes_instance(name, creation) {
                Arc::make_mut(snapshot).remove_instance(name, creation);
            }
        }
    }

    pub(super) async fn on_connect(&self, conn: &HostConnection) -> Result<()> {
        let _scan = self.scan.lock().await;
        if *conn.subscribe().borrow() == HostStatus::Connected
            && self.state.lock().unwrap().last_attempt.is_none()
        {
            self.refresh(conn, false).await?;
        }
        Ok(())
    }

    // The caller holds the scan lock. An empty successful listing warms the host
    // just as a populated one does. Failed attempts also back off while offline.
    async fn refresh(&self, conn: &HostConnection, force: bool) -> Result<Arc<Snapshot>> {
        let mut generation = {
            let state = self.state.lock().unwrap();
            if !force && !state.due() {
                return state.snapshot.clone().context("host inventory unavailable");
            }
            state.generation
        };
        let scan = async {
            if force || *conn.subscribe().borrow() == HostStatus::Disconnected {
                conn.ensure_connected_async().await?;
            }
            {
                let mut state = self.state.lock().unwrap();
                generation = state.generation;
                state.removals_during_scan = Some(HashSet::new());
            }
            let mut status = conn.subscribe();
            if *status.borrow_and_update() == HostStatus::Disconnected {
                return Err(anyhow::anyhow!("host disconnected before discovery"));
            }
            let executor = Executor::connected_engine(conn)?;
            // A stalled command on the old transport must release the scan
            // lock so a reconnected host can publish its own inventory.
            tokio::select! {
                result = executor.list_host_containers() => result,
                change = status.changed() => {
                    change.context("host monitor stopped during discovery")?;
                    Err(anyhow::anyhow!("host connection changed during discovery"))
                }
            }
        };
        let result = if force {
            scan.await
        } else {
            tokio::time::timeout(DISCOVERY_TIMEOUT, scan)
                .await
                .context("host discovery timed out")
                .and_then(|result| result)
        };
        let mut state = self.state.lock().unwrap();
        if generation == state.generation {
            state.last_attempt = Some(Instant::now());
        }
        let removals = state.removals_during_scan.take();
        let containers = result?;
        if generation != state.generation {
            return Err(anyhow::anyhow!("host connection changed during discovery"));
        }
        let mut snapshot = Snapshot { containers };
        for (name, creation) in removals.into_iter().flatten() {
            snapshot.remove_instance(&name, &creation);
        }
        let snapshot = Arc::new(snapshot);
        state.snapshot = Some(snapshot.clone());
        Ok(snapshot)
    }

    async fn snapshot(&self, conn: &HostConnection, force: bool) -> Result<Arc<Snapshot>> {
        let _scan = if force {
            self.scan.lock().await
        } else {
            tokio::time::timeout(DISCOVERY_TIMEOUT, self.scan.lock())
                .await
                .context("waiting for host inventory")?
        };
        self.refresh(conn, force).await
    }
}

pub(super) fn matches_host(selected: &Host, stored: &Host) -> bool {
    let selected = if let (Some(ContainerEngine::Auto), Some(engine)) =
        (selected.container_engine(), stored.container_engine())
    {
        selected.clone().with_container_engine(engine)
    } else {
        selected.clone()
    };
    HostKey::from_host(&selected) == HostKey::from_host(stored)
}

impl DaemonServer {
    pub(super) fn cleanup_local_pod_refs(&self, repo: &Path, name: &PodName) -> Result<()> {
        let record = db::get_pod(&self.db.lock().unwrap(), repo, &name.0)?;
        if let Some(record) = record {
            if record.protocol == db::PodProtocol::Legacy {
                self.bind_legacy_checkout(&record)?;
                crate::pod_metadata::claim_refs(
                    repo,
                    &serde_json::from_str(&record.host)?,
                    &name.0,
                    &super::creation::id(&record.token),
                    &None,
                )?;
            }
            crate::pod_metadata::clean_owned_refs(
                repo,
                &name.0,
                &super::creation::id(&record.token),
                || super::cleanup_pod_refs(repo, name),
            )?;
        }
        Ok(())
    }

    pub(crate) fn validate_named_scope(
        &self,
        repo: &Path,
        name: &str,
        host: Option<Host>,
    ) -> Result<()> {
        let record = db::get_pod(&self.db.lock().unwrap(), repo, name)?;
        if let Some(record) = record {
            self.validate_pod_scope(&record, repo, host)?;
        }
        Ok(())
    }

    pub(crate) fn validate_pod_scope(
        &self,
        record: &db::PodRecord,
        repo: &Path,
        host: Option<Host>,
    ) -> Result<()> {
        if record.protocol == db::PodProtocol::Legacy {
            self.bind_legacy_checkout(record)?;
        } else {
            super::checkouts::validate_identity(record, repo)?;
        }
        if let Some(selected) = host {
            let stored: Host = serde_json::from_str(&record.host)?;
            if !matches_host(&selected, &stored) {
                return Err(anyhow::anyhow!("pod '{}' is bound to {stored}. The explicit host is {selected}. Choose another pod name for a different host", record.name));
            }
        }
        if !record.repo_name.is_empty() && record.repo_name != crate::pod_metadata::repo_name(repo)?
        {
            return Err(anyhow::anyhow!("pod '{}' belongs to repository namespace '{}'. Select that namespace or choose another pod name", record.name, record.repo_name));
        }
        if !record.manifest.is_empty() {
            let manifest: Manifest = serde_json::from_str(&record.manifest)?;
            manifest.validate(&crate::pod_metadata::repo_name(repo)?, &record.name)?;
        }
        Ok(())
    }

    pub(super) fn client_id(&self, repo: &Path) -> Result<String> {
        Ok(crate::pod_metadata::client_identity(repo, false)?.id)
    }

    pub(super) fn client_route(
        &self,
        repo: &Path,
        name: &str,
    ) -> Result<crate::tunnel::TunnelConfiguration> {
        let record = db::get_pod(&self.db.lock().unwrap(), repo, name)?
            .context("pod is not known locally")?;
        if record.protocol == db::PodProtocol::Legacy {
            self.bind_legacy_checkout(&record)?;
            return Ok(crate::tunnel::TunnelConfiguration::Legacy);
        }
        if record.checkout_id.is_empty() && record.status == db::PodStatus::Initializing {
            self.reconcile_checkout(repo, name)?;
        } else {
            super::checkouts::validate_identity(&record, repo)?;
        }
        let capabilities = crate::pod_metadata::ClientCapabilities::capture(repo)?;
        let id = capabilities.id;
        let primary = if record.manifest.is_empty() {
            true
        } else {
            let manifest: Manifest = serde_json::from_str(&record.manifest)?;
            manifest.creator_client == id
        };
        let source_token = if record.git_token.is_empty() {
            record.token
        } else {
            record.git_token
        };
        Ok(crate::tunnel::TunnelConfiguration::MultiClient(
            crate::pod_metadata::ClientRoute {
                id,
                store_id: capabilities.store_id,
                submodule_stores: capabilities.submodule_stores,
                token: crate::pod_metadata::delivery_token(&source_token),
                source_token: primary.then_some(source_token),
                primary,
                generation: capabilities.generation,
                capabilities_generation: capabilities.generation,
            },
        ))
    }

    pub(super) fn save_pod_metadata(
        &self,
        id: db::PodId,
        container: &str,
        manifest: &Manifest,
        git_token: &str,
    ) -> Result<()> {
        let record = db::get_pod_by_id_internal(&self.db.lock().unwrap(), id)?
            .context("pod record disappeared")?;
        let identity = crate::pod_metadata::client_identity(Path::new(&record.repo_path), false)?;
        if identity.id != manifest.creator_client {
            return Err(anyhow::anyhow!(
                "The checkout changed during pod creation. Run rumpel list --sync before retrying."
            ));
        }
        let (checkout_id, store_id) =
            self.reconcile_checkout(Path::new(&record.repo_path), &record.name)?;
        let _guard = crate::pod_metadata::lock_owned_refs(
            Path::new(&record.repo_path),
            &record.name,
            &manifest.instance,
        )?;
        self.db.lock().unwrap().execute(
            "UPDATE pods SET manifest = ?, container_id = ?, git_token = ?, delivery_token = ?, checkout_id = ?, store_id = ? WHERE id = ?",
            rusqlite::params![
                serde_json::to_string(manifest)?,
                container,
                git_token,
                crate::pod_metadata::delivery_token(git_token),
                checkout_id,
                store_id,
                i64::from(id)
            ],
        )?;
        Ok(())
    }

    pub(super) async fn import_pod(
        &self,
        executor: &Executor,
        repo: &Path,
        host: &Host,
        container: &str,
        expected_name: &str,
        discovered_creation: Option<&str>,
    ) -> Result<()> {
        let name = PodName::new(expected_name.to_string()).map_err(anyhow::Error::msg)?;
        if db::get_pod(&self.db.lock().unwrap(), repo, expected_name)?.is_some_and(|record| {
            matches!(
                record.status,
                db::PodStatus::Deleting | db::PodStatus::DeleteFailed
            )
        }) {
            return Ok(());
        }
        let owner = crate::pod_metadata::ref_owner_snapshot(repo, expected_name)?;
        let (manifest, container_id) = executor.read_manifest(container).await?;
        let repo_name = crate::pod_metadata::repo_name(repo)?;
        if let Some(creation) = discovered_creation {
            if !crate::pod_metadata::refs_allow_discovery(
                owner.as_deref(),
                &repo_name,
                host,
                creation,
            )? {
                return Ok(());
            }
        }
        manifest.validate(&repo_name, expected_name)?;
        let daemon = self.handle();
        let checkout = repo.to_path_buf();
        let pod = name.0.clone();
        let (checkout_id, store_id) =
            tokio::task::spawn_blocking(move || daemon.reconcile_checkout(&checkout, &pod))
                .await
                .context("reconciling checkout identity")??;
        let previous = db::get_pod(&self.db.lock().unwrap(), repo, &name.0)?;
        if let Some(previous) = previous.as_ref() {
            if previous.protocol == db::PodProtocol::Legacy {
                return Err(anyhow::anyhow!("Pod '{}' is bound to a 0.16 pod. Use another name or an independent checkout for the shared pod.", name.0));
            }
            let previous_host: Host = serde_json::from_str(&previous.host)?;
            if previous_host != *host {
                return Err(anyhow::anyhow!(
                    "pod '{}' is already bound to a different host in this checkout",
                    name.0
                ));
            }
            if !previous.repo_name.is_empty() && previous.repo_name != manifest.repo_name {
                return Err(anyhow::anyhow!("pod name '{}' is already bound to another repository namespace in this checkout", name.0));
            }
        }
        crate::pod_metadata::claim_scoped_refs(
            repo,
            &manifest.repo_name,
            host,
            &manifest.pod_name,
            &manifest.instance,
            &owner,
        )?;
        let replaced = {
            let mut conn = self.db.lock().unwrap();
            let tx = conn.transaction()?;
            let existing = db::get_pod(&tx, repo, &name.0)?;
            if let Some(existing) = existing.as_ref() {
                let existing_host: Host = serde_json::from_str(&existing.host)?;
                if existing_host != *host {
                    return Err(anyhow::anyhow!(
                        "pod '{}' is already bound to a different host in this checkout",
                        name.0
                    ));
                }
                if existing.token == manifest.token && existing.container_id == container_id {
                    let initialized =
                        existing.status == db::PodStatus::Initializing && manifest.initialized;
                    if initialized {
                        db::update_pod_status(&tx, existing.id, db::PodStatus::Ready)?;
                        tx.execute(
                            "UPDATE pods SET manifest = ? WHERE id = ?",
                            rusqlite::params![
                                serde_json::to_string(&manifest)?,
                                i64::from(existing.id)
                            ],
                        )?;
                    }
                    tx.commit()?;
                    drop(conn);
                    if initialized {
                        self.emit_status_changed(repo, &name.0);
                    }
                    return Ok(());
                }
            }
            let config = serde_json::to_string(&manifest.devcontainer)?;
            let local_env = super::serialize_local_env(&manifest.local_env);
            let replaced = existing
                .as_ref()
                .is_some_and(|record| record.token != manifest.token);
            let id = match existing {
                Some(record) => record.id,
                None => db::create_pod_with_compose(
                    &tx,
                    repo,
                    &manifest.repo_name,
                    &name.0,
                    host,
                    &manifest.token,
                    &manifest.image,
                    &config,
                    &manifest.agent_service,
                    &manifest.compose_config,
                    &local_env,
                )?,
            };
            if replaced {
                tx.execute(
                    "DELETE FROM forwarded_ports WHERE pod_id = ?",
                    [i64::from(id)],
                )?;
            }
            let git_token = crate::pod_metadata::source_token(repo, &manifest.instance)?;
            tx.execute(
                "UPDATE pods SET token = ?, git_token = ?, delivery_token = ?, image = ?, devcontainer_json = ?,
             agent_service = ?, compose_config = ?, local_env = ?, manifest = ?,
             container_id = ?, created_at = ?, claude_config_copied = 0, checkout_id = ?, store_id = ? WHERE id = ?",
                rusqlite::params![
                    manifest.token,
                    git_token,
                    crate::pod_metadata::delivery_token(&git_token),
                    manifest.image,
                    config,
                    manifest.agent_service,
                    manifest.compose_config,
                    local_env,
                    serde_json::to_string(&manifest)?,
                    container_id,
                    manifest.created_at,
                    checkout_id,
                    store_id,
                    i64::from(id)
                ],
            )?;
            db::update_pod_status(
                &tx,
                id,
                if manifest.initialized {
                    db::PodStatus::Ready
                } else {
                    db::PodStatus::Initializing
                },
            )?;
            tx.commit()?;
            replaced
        };
        if replaced {
            self.connections.remove_pod(repo, &name.0);
            self.cleanup_codex_runtime_async(repo, &name.0).await;
        }
        self.container_ids
            .lock()
            .unwrap()
            .ids
            .insert((repo.to_path_buf(), name.0.clone()), container_id);
        self.emit_status_changed(repo, &name.0);
        Ok(())
    }

    pub(super) fn record_backend_removal(&self, host: &Host, name: &str, creation: &str) {
        if let Some(conn) = self.connections.host(host) {
            if let Some(inventory) = conn.inventory() {
                inventory.remove_instance(name, creation);
            }
        }
    }

    pub(super) fn discover_for_list(
        &self,
        repo: &Path,
        override_host: Option<Host>,
    ) -> Result<Vec<PodInfo>> {
        let host = crate::enter::determine_host(repo, override_host)?.resolve_docker_engine()?;
        if matches!(host, Host::Kubernetes { .. }) {
            return Ok(Vec::new());
        }
        let scope = (repo.to_owned(), crate::pod_metadata::repo_name(repo)?);
        let (conn, opening) = self.connections.register_host(&host)?;
        let inventory = conn.inventory().context("missing engine inventory")?;
        let checkout = inventory.checkout(&scope);
        let disconnected = *conn.subscribe().borrow() == HostStatus::Disconnected;
        let (cached, due, first) = {
            let state = inventory.state.lock().unwrap();
            (
                state.snapshot.clone(),
                state.due(),
                state.last_attempt.is_none(),
            )
        };
        if opening
            || first
            || (disconnected && due)
            || checkout.initial_lists.load(Ordering::Acquire) != 0
        {
            checkout.initial_lists.fetch_add(1, Ordering::AcqRel);
            let result = crate::async_runtime::block_on(async {
                let mut applied = tokio::time::timeout(DISCOVERY_TIMEOUT, checkout.applied.lock())
                    .await
                    .context("waiting for initial checkout discovery")?;
                self.refresh_checkout(&conn, &host, &scope, &mut applied)
                    .await
            });
            checkout.initial_lists.fetch_sub(1, Ordering::AcqRel);
            result?;
            return Ok(Vec::new());
        }
        let mut show_candidates = true;
        if let Ok(mut applied) = checkout.applied.clone().try_lock_owned() {
            show_candidates = cached.as_ref().is_some_and(|snapshot| {
                !applied.ptr_eq(&Arc::downgrade(snapshot))
                    && snapshot.containers.contains_key(&scope.1)
            });
            if due || show_candidates {
                let daemon = self.handle();
                let target = host.clone();
                let scope = scope.clone();
                crate::async_runtime::RUNTIME.spawn(async move {
                    if let Err(error) = daemon
                        .refresh_checkout(&conn, &target, &scope, &mut applied)
                        .await
                    {
                        debug!("Discovering pods on {target}: {error:#}");
                    }
                });
            }
        }
        // Labels can answer a new checkout immediately. Only a validated
        // binding grants named operations access to the pod or its Git refs.
        if let Some(snapshot) = cached.filter(|_| show_candidates) {
            if let Some(pods) = snapshot.namespace(&scope.1)? {
                return self.discovered_rows(repo, &scope.1, &host, pods);
            }
        }
        Ok(Vec::new())
    }

    fn discovered_rows(
        &self,
        repo: &Path,
        namespace: &str,
        host: &Host,
        pods: &HashMap<String, PodBackendInfo>,
    ) -> Result<Vec<PodInfo>> {
        let stored_host = serde_json::to_string(host)?;
        let known: HashSet<_> = db::list_pods(&self.db.lock().unwrap(), repo)?
            .into_iter()
            .map(|pod| pod.name)
            .collect();
        let mut rows = Vec::new();
        for (name, info) in pods {
            if known.contains(name)
                || info.creation.is_empty()
                || PodName::new(name.as_str()).is_err()
            {
                continue;
            }
            if db::is_forgotten(
                &self.db.lock().unwrap(),
                repo,
                &stored_host,
                name,
                &info.creation,
            )? {
                continue;
            }
            let owner = crate::pod_metadata::ref_owner_snapshot(repo, name)?;
            if !crate::pod_metadata::refs_allow_discovery(
                owner.as_deref(),
                namespace,
                host,
                &info.creation,
            )? {
                continue;
            }
            rows.push(PodInfo {
                name: name.clone(),
                status: PodStatus::Discovered,
                created: String::new(),
                host: host.to_string(),
                repo_state: None,
                container_id: Some(info.container_id.clone()),
                last_commit_time: None,
                claude_state: None,
                codex_state: None,
            });
        }
        Ok(rows)
    }

    async fn refresh_checkout(
        &self,
        conn: &HostConnection,
        host: &Host,
        scope: &Checkout,
        applied: &mut Weak<Snapshot>,
    ) -> Result<()> {
        let inventory = conn.inventory().context("missing engine inventory")?;
        let snapshot = inventory.snapshot(conn, false).await?;
        let generation = Arc::downgrade(&snapshot);
        if !applied.ptr_eq(&generation) {
            if let Some(pods) = snapshot.namespace(&scope.1)? {
                let executor = Executor::connected_engine(conn)?;
                self.bind_discovered(&scope.0, host, &executor, pods)
                    .await?;
            }
            *applied = generation;
        }
        Ok(())
    }

    async fn bind_discovered(
        &self,
        repo: &Path,
        host: &Host,
        executor: &Executor,
        inventory: &HashMap<String, PodBackendInfo>,
    ) -> Result<()> {
        let records: HashMap<_, _> = db::list_pods(&self.db.lock().unwrap(), repo)?
            .into_iter()
            .map(|record| (record.name.clone(), record))
            .collect();
        let stored_host = serde_json::to_string(host)?;
        for (name, info) in inventory {
            if info.creation.is_empty()
                || !can_discover(records.get(name), host, &info.container_id)?
            {
                continue;
            }
            let lifecycle = self.lifecycle_locks.for_pod(repo, name);
            let Ok(_lease) = lifecycle.lease.clone().try_lock_owned() else {
                continue;
            };
            // A named operation may have changed the binding since the scan.
            let current = {
                let conn = self.db.lock().unwrap();
                let current = db::get_pod(&conn, repo, name)?;
                if current.is_none()
                    && db::is_forgotten(&conn, repo, &stored_host, name, &info.creation)?
                {
                    continue;
                }
                current
            };
            if can_discover(current.as_ref(), host, &info.container_id)? {
                let import = self.import_pod(
                    executor,
                    repo,
                    host,
                    &info.container_id,
                    name,
                    Some(&info.creation),
                );
                if let Err(error) = tokio::time::timeout(DISCOVERY_TIMEOUT, import)
                    .await
                    .context("validating discovered pod timed out")?
                {
                    debug!("Discovering pod '{name}' on {host}: {error:#}");
                }
            }
        }
        Ok(())
    }

    pub(super) fn sync_inventory(
        &self,
        repo: &Path,
        host: &Host,
    ) -> Result<HashMap<String, PodBackendInfo>> {
        crate::async_runtime::block_on(self.sync_inventory_inner(repo, host))
    }

    async fn sync_inventory_inner(
        &self,
        repo: &Path,
        host: &Host,
    ) -> Result<HashMap<String, PodBackendInfo>> {
        let conn = self.connections.get_or_create_host(host)?;
        let (executor, mut inventory, _checkout_guard) = if let Some(inventory) = conn.inventory() {
            let scope = (repo.to_owned(), crate::pod_metadata::repo_name(repo)?);
            let guard = inventory
                .checkout(&scope)
                .applied
                .clone()
                .lock_owned()
                .await;
            let snapshot = inventory.snapshot(&conn, true).await?;
            let pods = snapshot.namespace(&scope.1)?.cloned().unwrap_or_default();
            (Executor::connected_engine(&conn)?, pods, Some(guard))
        } else {
            let executor = Executor::new_async(&conn).await?;
            let pods = executor.list_k8s_by_repo(repo).await?;
            (executor, pods, None)
        };
        let legacy = db::list_pods(&self.db.lock().unwrap(), repo)?
            .into_iter()
            .filter(|pod| pod.protocol == db::PodProtocol::Legacy)
            .collect::<Vec<_>>();
        for record in &legacy {
            inventory.remove(&record.name);
        }
        let mut failures = Vec::new();
        for (name, info) in &mut inventory {
            if matches!(host, Host::Kubernetes { .. }) {
                continue;
            }
            let lifecycle = self.lifecycle_locks.for_pod(repo, name);
            let Ok(_lease) = lifecycle.lease.clone().try_lock_owned() else {
                continue;
            };
            if let Err(error) = self
                .import_pod(&executor, repo, host, &info.container_id, name, None)
                .await
            {
                failures.push(format!("Pod '{name}': {error:#}"));
                info.status = PodStatus::Broken;
                continue;
            }
        }
        for record in legacy {
            if !matches_host(host, &serde_json::from_str(&record.host)?) {
                continue;
            }
            let lifecycle = self.lifecycle_locks.for_pod(repo, &record.name);
            let Ok(_lease) = lifecycle.lease.clone().try_lock_owned() else {
                continue;
            };
            match self.resolve_legacy_record(&record).await {
                Ok(bound) => {
                    inventory.insert(
                        record.name,
                        PodBackendInfo {
                            status: executor.status_async(&bound.container_id).await?,
                            container_id: bound.container_id,
                            creation: String::new(),
                        },
                    );
                }
                Err(error)
                    if error
                        .downcast_ref::<super::compatibility::MissingLegacyPod>()
                        .is_some() => {}
                Err(error) => failures.push(format!("Pod '{}': {error:#}", record.name)),
            }
        }
        if !failures.is_empty() {
            return Err(anyhow::anyhow!(
                "Some pods could not be imported. Their containers were left unchanged.\n{}",
                failures.join("\n")
            ));
        }
        Ok(inventory)
    }
}

// An explicit sync can revalidate or replace an existing binding. Discovery
// only adds bindings and picks up initialization that finished in place.
fn can_discover(record: Option<&db::PodRecord>, host: &Host, container: &str) -> Result<bool> {
    let Some(record) = record else {
        return Ok(true);
    };
    Ok(record.protocol == db::PodProtocol::MultiClient
        && record.status == db::PodStatus::Initializing
        && record.container_id == container
        && serde_json::from_str::<Host>(&record.host)? == *host)
}
