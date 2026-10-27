// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result};

use crate::cli::InspectCommand;
use crate::daemon::protocol::{ClientContext, ConnectPodRequest, Daemon, DaemonClient};

pub fn inspect(command: &InspectCommand) -> Result<()> {
    let client = DaemonClient::new_unix(&crate::daemon::socket_path()?);
    let mut metadata = client.inspect_pod(ConnectPodRequest {
        pod_name: command.name.clone(),
        repo_path: crate::git::get_repo_root()?,
        client_context: ClientContext::current(),
    })?;
    if !command.include_config {
        let object = metadata.as_object_mut().context("invalid pod metadata")?;
        for key in [
            "raw_devcontainer",
            "devcontainer",
            "local_env",
            "compose_config",
            "compose_override",
        ] {
            object.remove(key);
        }
    }
    println!("{}", serde_json::to_string_pretty(&metadata)?);
    Ok(())
}
