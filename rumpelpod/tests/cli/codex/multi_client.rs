// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;

use rumpelpod::CommandExt;

use super::common::{setup_codex_test_repo, setup_controlled_home, CodexSession};
use crate::common::{pod_command, TestDaemon, TestHome, TestRepo};
use crate::executor::{executor_mode, skip_test, ExecutorMode};

#[test]
fn multi_client_codex_preserves_pod_credentials() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            return;
        }
    }
    let (a_home, a, _executor, mut a_daemon) = setup_codex_test_repo();
    let b = TestRepo::new();
    let b_home = TestHome::new();
    b_home.link_local_bin("docker");
    setup_controlled_home(&b_home);
    let b_daemon = TestDaemon::start_with_local_llm_clis(&b_home);
    let namespace = a.path().file_name().unwrap().to_str().unwrap();
    for repo in [&a, &b] {
        fs::write(
            repo.path().join(".rumpelpod.json"),
            serde_json::to_vec(&serde_json::json!({"repoName": namespace})).unwrap(),
        )
        .unwrap();
    }
    let original = fs::read(a_home.path().join(".codex/auth.json")).unwrap();
    fs::write(
        b_home.path().join(".codex/auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-different-client"}"#,
    )
    .unwrap();
    let mut first = CodexSession::spawn(&a, &a_daemon, a_home.path(), &[]);
    first.wait_for_ready();
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    drop(first);
    a_daemon.kill();
    pod_command(&b, &b_daemon)
        .args(["stop", "--wait", "test"])
        .success()
        .unwrap();
    let mut second = CodexSession::spawn(&b, &b_daemon, b_home.path(), &[]);
    second.wait_for_ready();
    let credentials = pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            "cat \"$HOME/.codex/auth.json\"",
        ])
        .success()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&credentials).unwrap(),
        serde_json::from_slice::<serde_json::Value>(&original).unwrap()
    );
}
