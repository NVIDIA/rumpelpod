// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Exercise the current host against a real pod binary from before native mode.

use std::fs;
use std::os::unix::fs::symlink;
use std::time::Duration;

use indoc::indoc;
use rumpelpod::CommandExt;

use super::common::{setup_controlled_home, CodexSession};
use crate::common::{pod_command, write_test_devcontainer, TestDaemon, TestHome, TestRepo};
use crate::compatibility::{legacy_fixture, native_name};
use crate::executor::{executor_supports_stop, ExecutorResources};

#[test]
fn codex_host_supports_previous_pod_daemon() {
    if !executor_supports_stop() {
        return;
    }
    let home = TestHome::new();
    setup_controlled_home(&home);
    let repo = TestRepo::new();
    let executor = ExecutorResources::setup(&home);
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    write_test_devcontainer(&repo, "", "");

    let rumpel = home.bin_dir().join("rumpel");
    let current = fs::read_link(&rumpel).unwrap();
    fs::remove_file(&rumpel).unwrap();
    symlink(
        legacy_fixture("pre-native-codex").join(native_name()),
        &rumpel,
    )
    .unwrap();
    let mut original = TestDaemon::start_with_local_llm_clis(&home);
    let created = pod_command(&repo, &original)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "/opt/rumpelpod/bin/rumpel",
            "--version",
        ])
        .success()
        .unwrap();
    assert!(String::from_utf8_lossy(&created).contains("v0.12.0"));
    pod_command(&repo, &original)
        .args(["stop", "--wait", "test"])
        .success()
        .unwrap();
    original.kill();
    drop(original);
    fs::remove_file(&rumpel).unwrap();
    symlink(current, &rumpel).unwrap();
    let daemon = TestDaemon::start_with_local_llm_clis(&home);

    let mut first = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    first.wait_for_ready();
    first.send("What is the capital of France? Reply with just the city name, nothing else.");
    first.wait_for_with_timeout("Paris", Duration::from_secs(30));
    first.send("/status");
    first.wait_for_with_timeout("Full Access", Duration::from_secs(30));
    first.send("/exit");
    first.wait_for_exit();
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
            set -eu
            test ! -e /opt/rumpelpod/codex-daemon-enabled
            test ! -e "$HOME/.codex/app-server-daemon/daemon.pid"
            pgrep -af '^/opt/rumpelpod/bin/codex app-server --listen ws://'
        "#},
        ])
        .success()
        .expect("the old pod still uses manual app-server lifecycle");

    pod_command(&repo, &daemon)
        .args(["stop", "--wait", "test"])
        .success()
        .expect("stop the old pod after a conversation");
    let mut resumed = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    resumed.wait_for_with_timeout("Paris", Duration::from_secs(30));
    resumed.send("/status");
    resumed.wait_for_with_timeout("Full Access", Duration::from_secs(30));
}
