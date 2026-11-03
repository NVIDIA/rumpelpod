// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::Path;

use anyhow::Result;

use super::db::{self, PodRecord};

pub(crate) fn validate_identity(record: &PodRecord, repo: &Path) -> Result<()> {
    if !crate::pod_metadata::checkout_matches(repo, &record.checkout_id, &record.store_id)? {
        return Err(anyhow::anyhow!(
            "The Git checkout at '{}' has moved or been replaced. Restore the original checkout, or use rumpel delete --forget before attaching this checkout as a new client.",
            repo.display()
        ));
    }
    Ok(())
}

impl super::DaemonServer {
    pub(super) fn reconcile_checkout(&self, repo: &Path, _pod: &str) -> Result<(String, String)> {
        let identity = crate::pod_metadata::client_identity(repo, false)?;
        let store = crate::pod_metadata::ref_store_id(repo)?;
        // Credentials remain tied to their original path and Git store. Refuse
        // implicit relocation instead of changing a live backend's authority.
        for record in db::list_all_pods(&self.db.lock().unwrap())? {
            if record.checkout_id == identity.id && Path::new(&record.repo_path) != repo {
                return Err(anyhow::anyhow!(
                    "This checkout identity is already bound at '{}'. Restore that path or use an independent clone.",
                    record.repo_path
                ));
            }
            if Path::new(&record.repo_path) == repo && !record.checkout_id.is_empty() {
                validate_identity(&record, repo)?;
            }
        }
        Ok((identity.id, store))
    }
}
