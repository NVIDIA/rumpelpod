// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use log::debug;
use tokio::sync::Mutex as AsyncMutex;

use super::host_connection::HostKey;
use super::{db, DaemonServer};
use crate::config::{ContainerEngine, Host};
use crate::daemon::protocol::{PodName, PodStatus};
use crate::executor::{Executor, PodBackendInfo};
use crate::pod_metadata::Manifest;

const DISCOVERY_INTERVAL: Duration = Duration::from_secs(5);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);

type Scan = Arc<AsyncMutex<Option<Instant>>>;

#[derive(Default)]
pub(super) struct InventoryScans(Mutex<HashMap<(PathBuf, HostKey), Scan>>);

impl InventoryScans {
    fn for_checkout(&self, repo: &Path, host: &Host) -> Scan {
        self.0
            .lock()
            .unwrap()
            .entry((repo.to_path_buf(), HostKey::from_host(host)))
            .or_default()
            .clone()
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
        crate::pod_metadata::claim_refs(
            repo,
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

    pub(super) fn discover_in_background(&self, repo: PathBuf, override_host: Option<Host>) {
        let host = match crate::enter::determine_host(&repo, override_host)
            .and_then(Host::resolve_docker_engine)
        {
            Ok(host) => host,
            Err(error) => {
                debug!("Selecting a host for pod discovery: {error:#}");
                return;
            }
        };
        if matches!(host, Host::Kubernetes { .. }) {
            return;
        }
        let Ok(mut last_scan) = self
            .inventory_scans
            .for_checkout(&repo, &host)
            .try_lock_owned()
        else {
            return;
        };
        if last_scan.is_some_and(|last| last.elapsed() < DISCOVERY_INTERVAL) {
            return;
        }
        let daemon = self.handle();
        crate::async_runtime::RUNTIME.spawn(async move {
            let result = tokio::time::timeout(DISCOVERY_TIMEOUT, daemon.discover(&repo, &host))
                .await
                .context("pod discovery timed out")
                .and_then(|result| result);
            *last_scan = Some(Instant::now());
            if let Err(error) = result {
                debug!(
                    "Discovering pods on {host} for {}: {error:#}",
                    repo.display()
                );
            }
        });
    }

    async fn discover(&self, repo: &Path, host: &Host) -> Result<()> {
        // The listing doubles as a connectivity check. Registering a Docker
        // host here would also start liveness probes for hosts with no pods.
        let executor = match host {
            Host::Localhost {
                engine: ContainerEngine::Docker,
            } => Executor::docker(&super::default_docker_socket(), ContainerEngine::Docker)?,
            Host::Ssh {
                ssh_destination,
                engine: ContainerEngine::Docker,
            } => Executor::docker_ssh(ssh_destination)?,
            Host::Localhost {
                engine: ContainerEngine::Podman,
            }
            | Host::Ssh {
                engine: ContainerEngine::Podman,
                ..
            } => self.host_executor_async(host).await?,
            Host::Localhost {
                engine: ContainerEngine::Auto,
            }
            | Host::Ssh {
                engine: ContainerEngine::Auto,
                ..
            }
            | Host::Kubernetes { .. } => unreachable!("expected a resolved container host"),
        };
        let inventory = executor.list_by_repo(repo).await?;
        let records: HashMap<_, _> = db::list_pods(&self.db.lock().unwrap(), repo)?
            .into_iter()
            .map(|record| (record.name.clone(), record))
            .collect();
        let stored_host = serde_json::to_string(host)?;
        for (name, info) in inventory {
            if info.creation.is_empty()
                || !can_discover(records.get(&name), host, &info.container_id)?
            {
                continue;
            }
            let lifecycle = self.lifecycle_locks.for_pod(repo, &name);
            let Ok(_lease) = lifecycle.lease.clone().try_lock_owned() else {
                continue;
            };
            // A named operation may have changed the binding since the scan.
            let current = {
                let conn = self.db.lock().unwrap();
                let current = db::get_pod(&conn, repo, &name)?;
                if current.is_none()
                    && db::is_forgotten(&conn, repo, &stored_host, &name, &info.creation)?
                {
                    continue;
                }
                current
            };
            if can_discover(current.as_ref(), host, &info.container_id)? {
                if let Err(error) = self
                    .import_pod(&executor, repo, host, &info.container_id, &name)
                    .await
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
        crate::async_runtime::block_on(async {
            let scan = self.inventory_scans.for_checkout(repo, host);
            let mut last_scan = scan.lock().await;
            let result = self.sync_inventory_inner(repo, host).await;
            *last_scan = Some(Instant::now());
            result
        })
    }

    async fn sync_inventory_inner(
        &self,
        repo: &Path,
        host: &Host,
    ) -> Result<HashMap<String, PodBackendInfo>> {
        let executor = self.host_executor_async(host).await?;
        let mut inventory = executor.list_by_repo(repo).await?;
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
                .import_pod(&executor, repo, host, &info.container_id, name)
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
