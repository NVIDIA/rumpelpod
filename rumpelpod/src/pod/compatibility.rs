// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Discovery is shared by all pod API versions and must work before setup completes.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::executor::{ExecRequest, Executor};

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
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Incompatible(pub String);

pub(crate) async fn negotiated_url(
    base: &str,
    token: &str,
    executor: &Executor,
    container: &str,
) -> Result<String> {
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
        // The missing endpoint alone cannot identify which unversioned API
        // the container implements. Its installed release identifies the adapter.
        let out = executor
            .exec_async(
                container,
                ExecRequest {
                    cmd: vec![
                        crate::daemon::RUMPEL_CONTAINER_BIN.into(),
                        "--version".into(),
                    ],
                    env: vec![],
                    workdir: None,
                    stdin: None,
                },
            )
            .await?;
        let version = std::str::from_utf8(&out.stdout)?.trim();
        if out.exit_code == 0
            && matches!(
                version.split_whitespace().nth(1),
                Some("v0.12.0" | "v0.13.0" | "v0.14.0" | "v0.15.0" | "v0.16.0")
            )
        {
            return Ok(base.to_owned());
        }
        return Err(Incompatible(format!("pod has an unrecognized unversioned runtime ({version:?}); use its original client to export the workspace")).into());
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
        None => Err(Incompatible(format!("incompatible pod API: client supports {SUPPORTED:?}, pod {} supports {:?}; use a compatible rumpel release", info.build, info.apis)).into()),
    }
}
