// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;

use rumpelpod::CommandExt;

use super::common::{setup_claude_test_repo, setup_controlled_home, ClaudeSession};
use crate::common::{pod_command, TestDaemon, TestHome, TestRepo};
use crate::executor::{executor_mode, skip_test, ExecutorMode};

#[test]
fn multi_client_claude_preserves_credentials_across_secondary_restart() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            return;
        }
    }
    let (a_home, a, _executor, mut a_daemon) = setup_claude_test_repo();
    let b = TestRepo::new();
    let b_home = TestHome::new();
    b_home.link_local_bin("docker");
    setup_controlled_home(&b_home);
    let b_daemon = TestDaemon::start(&b_home);
    let namespace = a.path().file_name().unwrap().to_str().unwrap();
    for repo in [&a, &b] {
        fs::write(
            repo.path().join(".rumpelpod.json"),
            serde_json::to_vec(&serde_json::json!({"repoName": namespace})).unwrap(),
        )
        .unwrap();
    }
    let original = fs::read(a_home.path().join(".claude/.credentials.json")).unwrap();
    fs::write(
        b_home.path().join(".claude/.credentials.json"),
        r#"{"differentClient":true}"#,
    )
    .unwrap();
    let mut first = ClaudeSession::spawn(&a, &a_daemon, a_home.path(), "claude-haiku-4-5", &[]);
    first.wait_for("~/workspace");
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
    let mut second = ClaudeSession::spawn(&b, &b_daemon, b_home.path(), "claude-haiku-4-5", &[]);
    second.wait_for("~/workspace");
    let credentials = pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            "cat \"$HOME/.claude/.credentials.json\"",
        ])
        .success()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&credentials).unwrap(),
        serde_json::from_slice::<serde_json::Value>(&original).unwrap()
    );
}
