// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};

use super::host_connection::HostKey;
use super::{db, DaemonServer};
use crate::config::{ContainerEngine, Host};
use crate::daemon::protocol::PodName;
use crate::executor::PodBackendInfo;
use crate::pod_metadata::Manifest;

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
                crate::pod_metadata::clean_owned_refs(
                    repo,
                    &name.0,
                    &super::creation::id(&record.token),
                    || super::cleanup_pod_refs(repo, name),
                )?;
            } else if record.manifest.is_empty() {
                super::cleanup_pod_refs(repo, name)?;
            } else {
                crate::pod_metadata::clean_owned_refs(
                    repo,
                    &name.0,
                    &super::creation::id(&record.token),
                    || super::cleanup_pod_refs(repo, name),
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn validate_named_scope(
        &self,
        repo: &Path,
        name: &str,
        host: Option<Host>,
    ) -> Result<()> {
        if let Some(record) = db::get_pod(&self.db.lock().unwrap(), repo, name)? {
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
        super::checkouts::validate_identity(record, repo)?;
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
        let host = serde_json::from_str(&record.host)?;
        crate::pod_metadata::claim_refs(Path::new(&record.repo_path), &host, manifest)?;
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
        repo: &Path,
        host: &Host,
        container: &str,
        expected_name: &str,
    ) -> Result<()> {
        let executor = self.host_executor_async(host).await?;
        let (manifest, mut container_id) = executor.read_manifest(container).await?;
        if !manifest.compose_config.is_empty() && manifest.initialized {
            let connection = self.connections.get_or_create_host(host)?;
            let project = crate::compose::Project::from_manifest(
                &manifest,
                host,
                self.engine_cli_socket(&connection)?.as_deref(),
            )?;
            container_id = project
                .one_service_container_async(&manifest.agent_service)
                .await?;
        }
        let repo_name = crate::pod_metadata::repo_name(repo)?;
        let name = PodName::new(manifest.pod_name.clone()).map_err(anyhow::Error::msg)?;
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
                return Err(anyhow::anyhow!("Pod '{}' is already bound to an older pod in this checkout. Use another checkout to connect to the pod found on this host.", name.0));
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
        crate::pod_metadata::claim_refs(repo, host, &manifest)?;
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
                    if existing.status == db::PodStatus::Initializing && manifest.initialized {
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

    pub(super) fn sync_inventory(
        &self,
        repo: &Path,
        host: &Host,
    ) -> Result<HashMap<String, PodBackendInfo>> {
        let executor = self.host_executor(host)?;
        let legacy = db::list_pods(&self.db.lock().unwrap(), repo)?
            .into_iter()
            .filter(|record| record.protocol == db::PodProtocol::Legacy)
            .map(|record| {
                let stored: Host = serde_json::from_str(&record.host)?;
                Ok(matches_host(host, &stored).then_some(record))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let mut inventory = executor.list_by_repo(repo)?;
        for record in &legacy {
            if !matches!(host, Host::Kubernetes { .. }) && inventory.remove(&record.name).is_some()
            {
                eprintln!("Another pod named '{}' exists on this host. This checkout remains connected to its original pod.", record.name);
            }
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
            if let Err(error) = crate::async_runtime::block_on(self.import_pod(
                repo,
                host,
                &info.container_id,
                name,
            )) {
                failures.push(format!("Pod '{name}': {error:#}"));
                info.status = crate::daemon::protocol::PodStatus::Broken;
                continue;
            }
            let record = db::get_pod(&self.db.lock().unwrap(), repo, name)?
                .context("imported pod missing")?;
            if !record.compose_config.is_empty() {
                info.container_id = record.container_id;
                info.status = if record.status == db::PodStatus::Initializing {
                    crate::daemon::protocol::PodStatus::Starting
                } else {
                    executor.status(&info.container_id)?
                };
            }
        }
        let backend_names = legacy
            .iter()
            .filter(|record| record.compose_config.is_empty())
            .map(|record| super::compatibility::pod_id(record).map(|id| id.to_string()))
            .collect::<Result<Vec<_>>>()?;
        let mut legacy_inventory = if backend_names.is_empty() {
            HashMap::new()
        } else {
            executor.list_legacy_by_repo(repo, &backend_names)?
        };
        for record in legacy {
            let lifecycle = self.lifecycle_locks.for_pod(repo, &record.name);
            let Ok(_lease) = lifecycle.lease.clone().try_lock_owned() else {
                continue;
            };
            let info = if let Some(project) = self.compose_project_from_record(&record, host)? {
                let containers = crate::async_runtime::block_on(
                    project.service_containers_async(&record.agent_service),
                )?;
                match containers.as_slice() {
                    [] => None,
                    [container] => Some(PodBackendInfo {
                        container_id: container.clone(),
                        status: executor.status(container)?,
                    }),
                    _ => {
                        return Err(anyhow::anyhow!(
                            "Legacy pod '{}' has multiple agent containers.",
                            record.name
                        ))
                    }
                }
            } else {
                legacy_inventory.remove(&record.name)
            };
            if let Some(mut info) = info {
                let Some(container) =
                    crate::async_runtime::block_on(executor.resolve_instance_id_async(
                        &info.container_id,
                        &super::creation::id(&record.token),
                    ))?
                else {
                    inventory.remove(&record.name);
                    continue;
                };
                info.container_id = container;
                self.bind_legacy_checkout(&record)?;
                crate::pod_metadata::claim_legacy_refs(
                    repo,
                    host,
                    &record.name,
                    &super::creation::id(&record.token),
                )?;
                self.db.lock().unwrap().execute(
                    "UPDATE pods SET container_id = ? WHERE id = ?",
                    rusqlite::params![info.container_id, i64::from(record.id)],
                )?;
                inventory.insert(record.name, info);
            } else {
                inventory.remove(&record.name);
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
