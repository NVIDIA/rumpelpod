// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Host adapters for pods whose in-container runtime predates shared checkouts.
//! Their resources and files remain unchanged until the user recreates them.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use sha2::{Digest, Sha256};

use super::db::{PodProtocol, PodRecord};
use super::protocol::PodName;
use crate::config::Host;
use crate::executor::PodId;

// This is the 0.16 identity algorithm. Keep it separate from current
// naming so upgrades continue to address the original Docker and K8s resources.
pub(super) fn legacy_pod_id(pod: &PodName, repo: &Path) -> PodId {
    let hash = Sha256::digest(repo.to_string_lossy().as_bytes());
    let hash = hex::encode(&hash[..4]);
    let mut basename = repo
        .file_name()
        .map(|name| crate::executor::sanitize_dns_label_fragment(&name.to_string_lossy(), 15))
        .unwrap_or_default();
    if !basename.is_empty() {
        basename.push('-');
    }
    let maximum = 63 - "rumpel-".len() - basename.len() - 1 - hash.len();
    let name: String = pod.0.chars().take(maximum).collect();
    let name = name.trim_end_matches('-');
    PodId::new(format!("rumpel-{basename}{name}-{hash}"))
        .expect("legacy pod identity satisfies DNS-1123")
}

#[derive(Debug, thiserror::Error)]
#[error("Legacy pod '{name}' no longer exists on its original host.")]
pub(super) struct MissingLegacyPod {
    pub name: String,
}

impl super::DaemonServer {
    pub(super) fn legacy_compose_project(
        &self,
        record: &PodRecord,
        host: &Host,
    ) -> Result<crate::compose::Project> {
        let repo = Path::new(&record.repo_path);
        let config = record.devcontainer()?;
        let mut mounts = config.resolved_mounts()?;
        super::check_no_unresolved_mount_vars(&mounts)?;
        if host.is_remote() {
            for mount in &mut mounts {
                if mount.mount_type == crate::devcontainer::MountType::Bind {
                    let digest =
                        Sha256::digest(format!("{}\0{}", record.name, mount.target).as_bytes());
                    mount.mount_type = crate::devcontainer::MountType::Volume;
                    mount.source = Some(format!("rumpelpod-bind-{}", hex::encode(&digest[..6])));
                    mount.read_only = Some(false);
                }
            }
        }
        let connection = self.connections.get_or_create_host(host)?;
        crate::compose::Project::new(
            record.pod_id()?.as_str(),
            crate::compose::Model::parse(record.compose_config.clone())?,
            &record.agent_service,
            &record.name,
            &record.image,
            repo,
            &config.container_repo_path(repo),
            &config,
            &mounts,
            host,
            self.engine_cli_socket(&connection)?.as_deref(),
            &HashMap::new(),
            &super::creation::id(&record.token),
            None,
        )
    }

    pub(super) fn bind_legacy_checkout(&self, record: &PodRecord) -> Result<(String, String)> {
        let repo = Path::new(&record.repo_path);
        if !record.checkout_id.is_empty() {
            super::checkouts::validate_identity(record, repo)?;
            return Ok((record.checkout_id.clone(), record.store_id.clone()));
        }
        let identity = crate::pod_metadata::client_identity(repo, false)?;
        let store = crate::pod_metadata::ref_store_id(repo)?;
        let changed = self.db.lock().unwrap().execute("UPDATE pods SET checkout_id = ?1, store_id = ?2 WHERE id = ?3 AND token = ?4 AND (checkout_id = '' OR (checkout_id = ?1 AND store_id = ?2)) AND protocol = 'legacy'",
            rusqlite::params![identity.id, store, i64::from(record.id), record.token])?;
        if changed != 1 {
            return Err(anyhow::anyhow!(
                "The legacy checkout binding changed. Retry the command."
            ));
        }
        Ok((identity.id, store))
    }

    /// The lifecycle owner binds a legacy name once. Subsequent Docker control
    /// operations use that immutable ID instead of whichever container has its name.
    pub(super) async fn resolve_legacy_record(&self, record: &PodRecord) -> Result<PodRecord> {
        if record.protocol == PodProtocol::MultiClient {
            return Ok(record.clone());
        }
        let (checkout_id, store_id) = self.bind_legacy_checkout(record)?;
        let host =
            serde_json::from_str::<crate::config::Host>(&record.host)?.resolve_docker_engine()?;
        let executor = self.host_executor_async(&host).await?;
        let candidate = if !record.container_id.is_empty() {
            record.container_id.clone()
        } else {
            match self.compose_project_from_record(record, &host)? {
                Some(project) => {
                    let containers = project
                        .service_containers_async(&record.agent_service)
                        .await?;
                    match containers.as_slice() {
                        [container] => container.clone(),
                        [] => {
                            return Err(MissingLegacyPod {
                                name: record.name.clone(),
                            }
                            .into())
                        }
                        _ => {
                            return Err(anyhow::anyhow!(
                                "Legacy pod '{}' has multiple agent containers.",
                                record.name
                            ))
                        }
                    }
                }
                None => record.pod_id()?.to_string(),
            }
        };
        let container = executor
            .resolve_instance_id_async(&candidate, &super::creation::id(&record.token))
            .await?
            .ok_or_else(|| MissingLegacyPod {
                name: record.name.clone(),
            })?;
        let changed = self.db.lock().unwrap().execute(
            "UPDATE pods SET container_id = ? WHERE id = ? AND token = ? AND protocol = 'legacy'",
            rusqlite::params![container, i64::from(record.id), record.token],
        )?;
        if changed != 1 {
            return Err(anyhow::anyhow!(
                "The pod binding changed while its legacy identity was checked."
            ));
        }
        crate::pod_metadata::claim_refs(
            Path::new(&record.repo_path),
            &serde_json::from_str(&record.host)?,
            &record.name,
            &super::creation::id(&record.token),
            &None,
        )?;
        let mut bound = record.clone();
        bound.checkout_id = checkout_id;
        bound.store_id = store_id;
        bound.container_id = container;
        Ok(bound)
    }
}
