// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{db, DaemonServer};
use crate::config::Host;

pub(crate) fn id(token: &str) -> String {
    crate::pod_metadata::instance_id(token)
}

#[derive(Serialize, Deserialize)]
struct PendingCreate {
    repo_path: PathBuf,
    pod_name: String,
    host: Host,
    creation: String,
}

fn directory() -> Result<PathBuf> {
    Ok(db::db_path()?.with_file_name("pending-creations"))
}

// Persist before sending a mutating request. Cancellation or daemon death
// cannot tell us whether the backend will still act on that request.
pub(super) struct CreateIntent(PathBuf);

impl CreateIntent {
    pub(super) fn new(repo_path: &Path, pod_name: &str, host: &Host, token: &str) -> Result<Self> {
        let directory = directory()?;
        fs::create_dir_all(&directory).context("creating pending creation directory")?;
        let creation = id(token);
        let path = directory.join(&creation);
        let record = PendingCreate {
            repo_path: repo_path.to_path_buf(),
            pod_name: pod_name.to_string(),
            host: host.clone(),
            creation,
        };
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.as_file().sync_all()?;
        file.persist(&path).context("persisting pending creation")?;
        fs::File::open(directory)?.sync_all()?;
        Ok(Self(path))
    }

    pub(super) fn confirmed(self) -> Result<()> {
        fs::remove_file(&self.0).context("confirming backend creation")
    }
}

fn pending_creations() -> Result<Vec<(PathBuf, PendingCreate)>> {
    let entries = match fs::read_dir(directory()?) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut pending = Vec::new();
    for entry in entries {
        let entry = entry?;
        // Atomic writes use a temporary filename until the full record
        // is durable. Only finalized identity filenames are actionable.
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() != 32 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        pending.push((path, serde_json::from_slice(&bytes)?));
    }
    Ok(pending)
}

// The caller holds the pod's lifecycle lease after cancelling startup, so
// neither creation nor cleanup can race the decision to leave resources alone.
pub(super) fn forget(repo_path: &Path, pod_name: &str) -> Result<()> {
    let mut removed = false;
    for (path, pending) in pending_creations()? {
        if pending.repo_path == repo_path && pending.pod_name == pod_name {
            match fs::remove_file(&path) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    if removed {
        // A crash must not restore a cleanup obligation after its pod's
        // database record has been forgotten.
        fs::File::open(directory()?)?.sync_all()?;
    }
    Ok(())
}

impl DaemonServer {
    pub(super) fn start_creation_cleanup(self: &Arc<Self>) {
        let daemon = self.clone();
        crate::async_runtime::RUNTIME.spawn(async move {
            let interval = if super::is_test_mode() {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(30)
            };
            let mut ticks = tokio::time::interval(interval);
            loop {
                ticks.tick().await;
                if let Err(error) = daemon.cleanup_pending_creations().await {
                    log::error!("cleaning up unconfirmed creations: {error:#}");
                }
            }
        });
    }

    async fn cleanup_pending_creations(&self) -> Result<()> {
        for (path, pending) in pending_creations()? {
            let lock = self
                .lifecycle_locks
                .for_pod(&pending.repo_path, &pending.pod_name);
            let Ok(_lease) = lock.lease.clone().try_lock_owned() else {
                continue;
            };
            // Cancellation releases startup's lease before delete/forget can
            // acquire it. Do not start deferred deletion in that gap.
            if lock.state.lock().unwrap().deleting != 0 {
                continue;
            }
            // Forget may have removed the intent since the directory scan.
            // Check under its lease before acting on the stale snapshot.
            if !path.try_exists()? {
                continue;
            }
            let wanted = {
                let conn = self.db.lock().unwrap();
                db::get_pod(&conn, &pending.repo_path, &pending.pod_name)?
                    .is_some_and(|pod| id(&pod.token) == pending.creation)
            };
            if wanted {
                continue;
            }
            let result = tokio::time::timeout(Duration::from_secs(15), async {
                self.host_executor_async(&pending.host)
                    .await?
                    .delete_creation_async(&pending.creation)
                    .await
            })
            .await;
            let name = &pending.creation;
            match result {
                Ok(Ok(())) => {
                    self.record_backend_removal(&pending.host, &pending.pod_name, &pending.creation)
                }
                Ok(Err(error)) => log::error!("cleaning up creation {name}: {error:#}"),
                Err(error) => log::error!("cleaning up creation {name}: {error}"),
            }
            // Keep the intent even after NotFound: an accepted request may
            // still finish later. The identity label protects subsequent pods.
        }
        Ok(())
    }
}
