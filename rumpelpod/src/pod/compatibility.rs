// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Discovery is shared by all pod API versions and must work before setup completes.

use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::daemon::db::PodProtocol;

pub(super) const V1_PREFIX: &str = "/api/v1";
pub(crate) const V2_PREFIX: &str = "/api/v2";

fn supported(protocol: PodProtocol) -> &'static [u32] {
    match protocol {
        PodProtocol::MultiClient => &[2],
        PodProtocol::Legacy => &[1, 0],
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Compatibility {
    build: Option<String>,
    apis: Vec<u32>,
}

impl Compatibility {
    fn build(&self) -> &str {
        self.build.as_deref().unwrap_or("v0.16.0")
    }

    pub(super) fn current(protocol: PodProtocol) -> Self {
        Self {
            build: Some(env!("RUMPELPOD_VERSION_INFO").to_string()),
            apis: supported(protocol).to_vec(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Incompatible(pub String);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Discovery {
    ProbeOnce,
    WaitForStartup,
}

pub(crate) async fn negotiated_url(
    base: &str,
    token: &str,
    discovery: Discovery,
    protocol: PodProtocol,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let url = format!("{base}/compat");
    let mut delay = Duration::from_millis(100);
    // A stopped container keeps its port file. A detached server may still be
    // binding that port when the first request goes through the exec proxy.
    let response = loop {
        match client.get(&url).bearer_auth(token).send().await {
            Err(error) if discovery == Discovery::WaitForStartup && error.is_request() => {
                tokio::time::sleep(crate::jitter(delay)).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
            result => break result?,
        }
    };
    // Both 0.16 and the pre-discovery multiclient preview served root routes.
    // The recorded creation protocol already selected the matching tunnel.
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(base.to_owned());
    }
    let info: Compatibility = response
        .error_for_status()?
        .json()
        .await
        .context("decoding pod API discovery")?;
    let api = supported(protocol)
        .iter()
        .copied()
        .filter(|api| info.apis.contains(api))
        .max();
    match api {
        Some(2) => Ok(format!("{base}{V2_PREFIX}")),
        Some(1) => Ok(format!("{base}{V1_PREFIX}")),
        Some(0) => Ok(base.to_owned()),
        Some(unknown) => Err(anyhow::anyhow!("no adapter for pod API {unknown}")),
        None => Err(Incompatible(format!(
            "To connect to this pod, use rumpelpod {} on the host.",
            info.build()
        ))
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::Compatibility;

    #[test]
    fn discovery_without_build_uses_the_unversioned_release() {
        let pod: Compatibility = serde_json::from_str(r#"{"apis":[99]}"#).unwrap();
        assert_eq!(pod.build(), "v0.16.0");
    }
}
