// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#[path = "cli/agent_status.rs"]
mod agent_status;
#[path = "cli/checkout_identity.rs"]
mod checkout_identity;
#[path = "cli/claude/mod.rs"]
mod claude;
#[path = "cli/client_registration.rs"]
mod client_registration;
#[path = "cli/codex/mod.rs"]
mod codex;
#[path = "cli/common.rs"]
mod common;
#[path = "cli/compatibility.rs"]
mod compatibility;
#[path = "cli/completions.rs"]
mod completions;
#[path = "cli/connect.rs"]
mod connect;
#[path = "cli/container_name.rs"]
mod container_name;
#[path = "cli/cp.rs"]
mod cp;
#[path = "cli/daemon_sockets.rs"]
mod daemon_sockets;
#[path = "cli/db_migration.rs"]
mod db_migration;
#[path = "cli/delete.rs"]
mod delete;
#[path = "cli/description_hook.rs"]
mod description_hook;
#[path = "cli/devcontainer/mod.rs"]
mod devcontainer;
#[path = "cli/enter.rs"]
mod enter;
#[path = "cli/env_probe_hang.rs"]
mod env_probe_hang;
#[path = "cli/events.rs"]
mod events;
#[path = "cli/exec.rs"]
mod exec;
#[path = "cli/executor.rs"]
mod executor;
#[path = "cli/fork.rs"]
mod fork;
#[path = "cli/gateway/mod.rs"]
mod gateway;
#[path = "cli/grok/mod.rs"]
mod grok;
#[path = "cli/k8s/mod.rs"]
mod k8s;
#[path = "cli/legacy_pods.rs"]
mod legacy_pods;
#[path = "cli/list.rs"]
mod list;
#[path = "cli/merge.rs"]
mod merge;
#[path = "cli/multi_client.rs"]
mod multi_client;
#[path = "cli/network.rs"]
mod network;
#[path = "cli/pi/mod.rs"]
mod pi;
#[path = "cli/pipeline.rs"]
mod pipeline;
#[path = "cli/podman.rs"]
mod podman;
#[path = "cli/prepared_connection.rs"]
mod prepared_connection;
#[path = "cli/prune.rs"]
mod prune;
#[path = "cli/readiness_wait.rs"]
mod readiness_wait;
#[path = "cli/recreate.rs"]
mod recreate;
#[path = "cli/review.rs"]
mod review;
#[path = "cli/setup_progress.rs"]
mod setup_progress;
#[path = "cli/ssh/mod.rs"]
mod ssh;
#[path = "cli/ssh_agent.rs"]
mod ssh_agent;
#[path = "cli/stop.rs"]
mod stop;
#[cfg(target_os = "linux")]
#[path = "cli/systemd.rs"]
mod systemd;
#[path = "cli/version.rs"]
mod version;
#[path = "cli/workspace_clone.rs"]
mod workspace_clone;
