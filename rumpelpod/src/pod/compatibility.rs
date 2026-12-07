// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Discovery is shared by all pod API versions and must work before setup completes.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const SUPPORTED: &[u32] = &[1, 0];
pub(super) const V1_PREFIX: &str = "/api/v1";

#[derive(Serialize, Deserialize)]
pub(super) struct Compatibility {
    build: String,
    apis: Vec<u32>,
}

impl Compatibility {
    pub(super) fn current() -> Self {
        Self {
            build: env!("RUMPELPOD_VERSION_INFO").to_string(),
            apis: SUPPORTED.to_vec(),
        }
    }

    fn incompatible_host(&self) -> Incompatible {
        let build = self.build.trim();
        // Untagged and dirty builds cannot be reproduced from a release tag.
        let message = match build.split_whitespace().next() {
            Some(tag) if tag.starts_with('v') && tag != "v0.0.0" && !build.contains('+') => {
                format!("Install rumpel {tag} on the host to match this pod.")
            }
            Some(_) => format!("Use the pod's rumpel build ({build}) on the host to connect."),
            None => "Use the same rumpel build on the host as in this pod.".to_owned(),
        };
        Incompatible(message)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Incompatible(pub String);

pub(crate) async fn negotiated_url(base: &str, token: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let response = client
        .get(format!("{base}/compat"))
        .bearer_auth(token)
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(base.to_owned());
    }
    let info: Compatibility = response
        .error_for_status()?
        .json()
        .await
        .context("decoding pod API discovery")?;
    let api = SUPPORTED
        .iter()
        .copied()
        .filter(|api| info.apis.contains(api))
        .max();
    match api {
        Some(1) => Ok(format!("{base}{V1_PREFIX}")),
        Some(0) => Ok(base.to_owned()),
        Some(unknown) => Err(anyhow::anyhow!("no adapter for pod API {unknown}")),
        None => Err(info.incompatible_host().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::Compatibility;

    #[test]
    fn incompatible_development_build_identifies_the_exact_build() {
        for build in [
            "v0.0.0 2026-01-01 abcdef0",
            "v9.8.7 2026-01-01 abcdef0+0123456",
        ] {
            let pod = Compatibility {
                build: build.to_owned(),
                apis: vec![99],
            };
            assert_eq!(
                pod.incompatible_host().to_string(),
                format!("Use the pod's rumpel build ({build}) on the host to connect.")
            );
        }
    }
}
