// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Exercise the current host against a real pod binary from before native mode.

use std::time::Duration;

use indoc::indoc;
use rumpelpod::CommandExt;

use super::common::{setup_codex_test_repo, CodexSession};
use crate::common::pod_command;
use crate::executor::executor_supports_stop;

#[test]
fn codex_host_supports_previous_pod_daemon() {
    if !executor_supports_stop() {
        return;
    }
    let (home, repo, _executor, daemon) = setup_codex_test_repo();
    let arch = pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "uname", "-m"])
        .success()
        .expect("read pod architecture");
    let name = match std::str::from_utf8(&arch).unwrap().trim() {
        "x86_64" => "rumpel-linux-amd64",
        "aarch64" => "rumpel-linux-arm64",
        other => panic!("unsupported pod architecture {other}"),
    };
    let binary = crate::compatibility::legacy_fixture("pre-native-codex").join(name);
    pod_command(&repo, &daemon)
        .arg("cp")
        .arg(&binary)
        .arg("test:/opt/rumpelpod/bin/rumpel-previous")
        .success()
        .expect("upload the previous pod binary");
    pod_command(&repo, &daemon)
        .args([
            "enter", "test", "--", "sh", "-c",
            "chmod +x /opt/rumpelpod/bin/rumpel-previous && mv /opt/rumpelpod/bin/rumpel-previous /opt/rumpelpod/bin/rumpel",
        ])
        .success()
        .expect("replace the executable without changing the running process");
    pod_command(&repo, &daemon)
        .args(["stop", "--wait", "test"])
        .success()
        .expect("stop before starting the previous pod daemon");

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
