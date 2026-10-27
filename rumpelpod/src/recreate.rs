// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use anyhow::Result;

use crate::cli::RecreateCommand;
use crate::config::load_json_config;
use crate::daemon;
use crate::daemon::protocol::{
    ClientContext, Daemon, DaemonClient, LaunchProgress, PodLaunchParams, PodListMode, PodName,
};
use crate::enter::{
    collect_client_env, collect_local_env, determine_devcontainer, determine_host,
    find_local_claude_cli, find_local_codex_cli, find_local_grok_cli, find_local_pi_cli,
};
use crate::git::{get_current_branch, get_git_user_config, get_repo_root};
use crate::image::OutputLine;

pub fn recreate(cmd: &RecreateCommand) -> Result<()> {
    let repo_root = get_repo_root()?;

    let socket_path = daemon::socket_path()?;
    let client = DaemonClient::new_unix(&socket_path);
    let pods = client.list_pods(repo_root.clone(), PodListMode::Offline, false)?;
    if !pods.iter().any(|p| p.name == cmd.name) {
        let name = &cmd.name;
        return Err(anyhow::anyhow!("pod '{name}' does not exist"));
    }

    let selected_host = cmd.container_config.resolve_host()?;
    let docker_host = determine_host(&repo_root, selected_host.clone())?;
    let devcontainer_path =
        determine_devcontainer(&repo_root, cmd.container_config.devcontainer.clone())?;
    let local_env_vars = collect_local_env(&repo_root, devcontainer_path.as_deref())?;
    let client_env = collect_client_env()?;

    let host_branch = get_current_branch(&repo_root);
    let git_identity = get_git_user_config(&repo_root);
    let claude_cli_path = find_local_claude_cli();
    let codex_cli_path = find_local_codex_cli();
    let pi_cli_path = find_local_pi_cli();
    let grok_cli_path = find_local_grok_cli();
    let json_config = load_json_config(&repo_root)?;

    let description_file = json_config
        .merge
        .description_file_path()
        .map(str::to_string);
    let pod_name = PodName::new(cmd.name.clone()).map_err(|e| anyhow::anyhow!(e))?;
    let mut progress = client.recreate_pod(PodLaunchParams {
        pod_name,
        repo_path: repo_root,
        devcontainer_path,
        host_branch,
        host: docker_host,
        git_identity: Some(git_identity),
        claude_cli_path,
        codex_cli_path,
        pi_cli_path,
        inject_system_prompt: json_config.inject_system_prompt,
        grok_cli_path,
        description_file,
        local_env_vars,
        client_env,
        client_context: ClientContext::for_host(selected_host),
    })?;
    for line in &mut progress {
        match line {
            OutputLine::Stdout(s) => println!("{s}"),
            OutputLine::Stderr(s) => eprintln!("{s}"),
        }
    }
    progress.finish()?;

    let name = &cmd.name;
    println!("recreated pod '{name}'");

    Ok(())
}
