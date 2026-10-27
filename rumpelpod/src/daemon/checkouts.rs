// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::{self, File, OpenOptions};
use std::path::Path;

use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};

use super::db::{self, PodId, PodProtocol, PodRecord};

pub(crate) fn lock_binding(database: &Path, id: PodId, exclusive: bool) -> Result<Flock<File>> {
    let directory = database
        .parent()
        .context("database has no parent")?
        .join("binding-leases");
    fs::create_dir_all(&directory)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(format!("{}.lock", i64::from(id))))?;
    Flock::lock(
        file,
        if exclusive {
            FlockArg::LockExclusive
        } else {
            FlockArg::LockShared
        },
    )
    .map_err(|(_, error)| error.into())
}

pub(crate) fn try_read_binding(database: &Path, id: PodId) -> Result<Flock<File>> {
    let directory = database
        .parent()
        .context("database has no parent")?
        .join("binding-leases");
    fs::create_dir_all(&directory)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(format!("{}.lock", i64::from(id))))?;
    Flock::lock(file, FlockArg::LockSharedNonblock).map_err(|(_, error)| {
        anyhow::anyhow!("The checkout binding is being refreshed. Retry the command. ({error})")
    })
}

pub(crate) fn validate_identity(record: &PodRecord, repo: &Path) -> Result<()> {
    if record.protocol == PodProtocol::Legacy && record.checkout_id.is_empty() {
        return Ok(());
    }
    if record.retired
        || !crate::pod_metadata::checkout_matches(repo, &record.checkout_id, &record.store_id)?
    {
        return Err(anyhow::anyhow!("The Git checkout at '{}' has moved or been replaced. Run rumpel list --sync from the intended checkout.", repo.display()));
    }
    Ok(())
}

impl super::DaemonServer {
    /// Paths locate a checkout, but do not identify it. Explicit discovery can
    /// move its bindings or retire stale paths without changing remote pods.
    pub(super) fn reconcile_checkout(&self, repo: &Path, pod: &str) -> Result<(String, String)> {
        let identity = crate::pod_metadata::client_identity(repo, false)?;
        let store = crate::pod_metadata::ref_store_id(repo)?;
        let path = repo.to_string_lossy().to_string();
        let records = db::list_all_bindings(&self.db.lock().unwrap())?;
        let mut affected = Vec::new();
        for record in &records {
            if record.protocol == PodProtocol::Legacy {
                continue;
            }
            let same_identity = if record.checkout_id.is_empty() {
                if record.git_token.is_empty() {
                    record.repo_path == path && record.status == db::PodStatus::Initializing
                } else if record.manifest.is_empty() {
                    false
                } else {
                    let manifest: crate::pod_metadata::Manifest =
                        serde_json::from_str(&record.manifest)?;
                    record.git_token
                        == crate::pod_metadata::source_token_for(&identity, &manifest.instance)
                }
            } else {
                record.checkout_id == identity.id
            };
            if same_identity {
                if !record.store_id.is_empty() && record.store_id != store {
                    return Err(anyhow::anyhow!("This checkout's Git store changed. Its existing pod bindings cannot be reused."));
                }
                if record.repo_path != path {
                    if crate::pod_metadata::read_client_identity(Path::new(&record.repo_path))?
                        .is_some_and(|old| old.id == identity.id)
                    {
                        return Err(anyhow::anyhow!("This checkout identity is already in use at '{}'. Use an independent Git clone for another checkout.", record.repo_path));
                    }
                    if records.iter().any(|other| {
                        other.repo_path == path
                            && other.name == record.name
                            && other.id != record.id
                    }) {
                        return Err(anyhow::anyhow!("Pod '{}' already has a different checkout binding at this path. Use another checkout path.", record.name));
                    }
                }
            }
            if (same_identity
                && (record.repo_path != path || record.checkout_id.is_empty() || record.retired))
                || (record.repo_path == path
                    && !same_identity
                    && (!record.retired || record.name == pod))
            {
                affected.push((record.clone(), same_identity));
            }
        }
        if affected.is_empty() {
            return Ok((identity.id, store));
        }
        affected.sort_by_key(|(record, _)| i64::from(record.id));
        // Admitted Git operations finish before their credentials or paths change.
        // SQLite's mutex must remain free while those backends complete hooks.
        let database = db::db_path()?;
        let _leases = affected
            .iter()
            .map(|(record, _)| lock_binding(&database, record.id, true))
            .collect::<Result<Vec<_>>>()?;
        {
            let mut connection = self.db.lock().unwrap();
            let transaction = connection.transaction()?;
            for (record, _) in &affected {
                let current = db::get_pod_by_id_internal(&transaction, record.id)?.context(
                    "Checkout bindings changed during refresh. Retry rumpel list --sync.",
                )?;
                if current.repo_path != record.repo_path
                    || current.git_token != record.git_token
                    || current.checkout_id != record.checkout_id
                {
                    return Err(anyhow::anyhow!(
                        "Checkout bindings changed during refresh. Retry rumpel list --sync."
                    ));
                }
            }
            for (record, same_identity) in &affected {
                if *same_identity {
                    transaction.execute("UPDATE pods SET repo_path = ?, checkout_id = ?, store_id = ?, retired = 0 WHERE id = ?",
                        rusqlite::params![path, identity.id, store, i64::from(record.id)])?;
                } else {
                    transaction.execute("INSERT INTO retired_pod_bindings SELECT *, datetime('now') FROM pods WHERE id = ?", [i64::from(record.id)])?;
                    transaction.execute("INSERT INTO retired_forwarded_ports SELECT *, datetime('now') FROM forwarded_ports WHERE pod_id = ?", [i64::from(record.id)])?;
                    if record.name == pod {
                        let source = if record.manifest.is_empty() {
                            crate::pod_metadata::source_token_for(
                                &identity,
                                &crate::pod_metadata::instance_id(&record.token),
                            )
                        } else {
                            let manifest: crate::pod_metadata::Manifest =
                                serde_json::from_str(&record.manifest)?;
                            crate::pod_metadata::source_token_for(&identity, &manifest.instance)
                        };
                        transaction.execute("UPDATE pods SET checkout_id = ?, store_id = ?, git_token = ?, delivery_token = ?, retired = 0 WHERE id = ?",
                            rusqlite::params![identity.id, store, source, crate::pod_metadata::delivery_token(&source), i64::from(record.id)])?;
                    } else {
                        transaction.execute(
                            "UPDATE pods SET retired = 1 WHERE id = ?",
                            [i64::from(record.id)],
                        )?;
                    }
                }
            }
            transaction.commit()?;
        }
        for (record, same_identity) in affected {
            if same_identity
                && record.repo_path == path
                && record.checkout_id.is_empty()
                && record.status == db::PodStatus::Initializing
            {
                continue;
            }
            let old = Path::new(&record.repo_path);
            self.connections.remove_pod(old, &record.name);
            super::block_on(self.cleanup_codex_runtime_async(old, &record.name));
            self.container_ids
                .lock()
                .unwrap()
                .ids
                .remove(&(old.to_path_buf(), record.name.clone()));
            self.ambient_ssh_agents.forget(old);
            self.emit_status_changed(old, &record.name);
        }
        Ok((identity.id, store))
    }
}
