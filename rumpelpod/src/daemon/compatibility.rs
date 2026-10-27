// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Host adapters for pods whose in-container runtime predates shared checkouts.
//! Their resources and files remain unchanged until the user recreates them.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use super::db::{PodProtocol, PodRecord};
use super::protocol::PodName;
use crate::devcontainer::{resolve_devcontainer_vars, DevContainer};
use crate::executor::PodId;

pub(super) fn pod_id(record: &PodRecord) -> Result<PodId> {
    let name = PodName::new(record.name.clone()).map_err(anyhow::Error::msg)?;
    creation_id(record.protocol, &name, Path::new(&record.repo_path))
}

pub(super) fn creation_id(protocol: PodProtocol, name: &PodName, repo: &Path) -> Result<PodId> {
    match protocol {
        PodProtocol::Legacy => Ok(legacy_pod_id(name, repo)),
        PodProtocol::MultiClient => crate::pod_metadata::pod_id(name, repo),
    }
}

pub(super) fn compose_project_name(protocol: PodProtocol, id: &PodId, token: &str) -> String {
    match protocol {
        PodProtocol::Legacy => id.to_string(),
        PodProtocol::MultiClient => format!("{id}-{}", &super::creation::id(token)[..8]),
    }
}

pub(super) fn parse_devcontainer(record: &PodRecord) -> Result<DevContainer> {
    parse_runtime_config(
        record.protocol,
        &record.devcontainer_json,
        Path::new(&record.repo_path),
        &record.name,
        &super::deserialize_local_env(&record.local_env)?,
    )
}

pub(super) fn parse_runtime_config(
    protocol: PodProtocol,
    json: &str,
    repo: &Path,
    pod: &str,
    local_env: &HashMap<String, String>,
) -> Result<DevContainer> {
    let config = json5::from_str(json).context("parsing stored devcontainer configuration")?;
    match protocol {
        PodProtocol::Legacy => Ok(resolve_devcontainer_vars(config, repo, pod, local_env)),
        PodProtocol::MultiClient => Ok(config),
    }
}

// This is the host/main identity algorithm. Keep it separate from current
// naming so upgrades continue to address the original Docker and K8s resources.
fn legacy_pod_id(pod: &PodName, repo: &Path) -> PodId {
    let hash = Sha256::digest(repo.to_string_lossy().as_bytes());
    let hash = hex::encode(&hash[..4]);
    let mut basename = String::new();
    if let Some(name) = repo.file_name() {
        let mut last_hyphen = true;
        for character in name.to_string_lossy().chars() {
            let character = if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            };
            if character == '-' && last_hyphen {
                continue;
            }
            last_hyphen = character == '-';
            basename.push(character);
            if basename.len() == 15 {
                break;
            }
        }
        basename.truncate(basename.trim_end_matches('-').len());
    }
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
    pub(super) fn bind_legacy_checkout(&self, record: &PodRecord) -> Result<(String, String)> {
        let repo = Path::new(&record.repo_path);
        if !record.checkout_id.is_empty() {
            super::checkouts::validate_identity(record, repo)?;
            return Ok((record.checkout_id.clone(), record.store_id.clone()));
        }
        let identity = crate::pod_metadata::client_identity(repo, false)?;
        let store = crate::pod_metadata::ref_store_id(repo)?;
        let changed = self.db.lock().unwrap().execute("UPDATE pods SET checkout_id = ?, store_id = ? WHERE id = ? AND token = ? AND checkout_id = '' AND protocol = 'legacy'",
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
        super::checkouts::validate_identity(record, Path::new(&record.repo_path))?;
        let host =
            serde_json::from_str::<crate::config::Host>(&record.host)?.resolve_docker_engine()?;
        let executor = self.host_executor_async(&host).await?;
        let candidate = match self.compose_project_from_record(record, &host)? {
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
            None => {
                if record.container_id.is_empty() {
                    pod_id(record)?.to_string()
                } else {
                    record.container_id.clone()
                }
            }
        };
        let container = executor
            .resolve_instance_id_async(&candidate, &super::creation::id(&record.token))
            .await?
            .ok_or_else(|| MissingLegacyPod {
                name: record.name.clone(),
            })?;
        let (checkout_id, store_id) = self.bind_legacy_checkout(record)?;
        let changed = self.db.lock().unwrap().execute(
            "UPDATE pods SET container_id = ? WHERE id = ? AND token = ? AND protocol = 'legacy'",
            rusqlite::params![container, i64::from(record.id), record.token],
        )?;
        if changed != 1 {
            return Err(anyhow::anyhow!(
                "The pod binding changed while its legacy identity was checked."
            ));
        }
        crate::pod_metadata::claim_legacy_refs(
            Path::new(&record.repo_path),
            &host,
            &record.name,
            &super::creation::id(&record.token),
        )?;
        let mut bound = record.clone();
        bound.checkout_id = checkout_id;
        bound.store_id = store_id;
        bound.container_id = container;
        Ok(bound)
    }
}
