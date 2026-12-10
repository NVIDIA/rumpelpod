// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the `rumpel codex` subcommand.

pub(crate) mod common;
mod compatibility;
mod daemon;
mod detach;
mod host_network;
mod install;
mod large_catalog;
mod lifecycle;
mod multi_client;
mod permissions;
mod reauth;
mod resume;
mod session_isolation;
mod smoke;
mod socket;
mod system_prompt;
mod workdir;
