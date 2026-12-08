// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

use indoc::formatdoc;
use rumpelpod::CommandExt;

use crate::common::{
    pod_command, write_test_devcontainer, TestDaemon, TestHome, TestProcess, TestRepo,
};
use crate::executor::{self, ExecutorMode, ExecutorResources};

#[test]
fn client_registration_reconnects_while_another_delivery_is_blocked() {
    match executor::executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            executor::skip_test();
            return;
        }
    }
    let a = TestRepo::new();
    let b = TestRepo::new();
    let a_home = TestHome::new();
    let b_home = TestHome::new();
    let _executor = ExecutorResources::setup(&a_home);
    b_home.link_local_bin("docker");
    let a_daemon = TestDaemon::start(&a_home);
    let mut b_daemon = TestDaemon::start(&b_home);
    write_test_devcontainer(&a, "", "");
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({
            "repoName": a.path().file_name().unwrap().to_str().unwrap()
        }))
        .unwrap(),
    )
    .unwrap();
    pod_command(&a, &a_daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .success()
        .unwrap();
    let store = rumpelpod::pod_metadata::ref_store_id(a.path()).unwrap();
    let script = formatdoc! {r#"
        set -eu
        cat > .git/hooks/pre-push <<'HOOK'
        #!/bin/sh
        case "$2" in
            *'/delivery/{store}/'*)
                if test -e /tmp/hold-registration-delivery; then
                    touch /tmp/registration-delivery-blocked
                    count=0
                    while test -e /tmp/hold-registration-delivery; do
                        count=$((count + 1))
                        test "$count" -lt 3000 || exit 1
                        sleep 0.01
                    done
                fi
                ;;
        esac
        HOOK
        chmod +x .git/hooks/pre-push
        git -c core.hooksPath=/dev/null commit --allow-empty -m 'captured before reconnect'
        touch /tmp/hold-registration-delivery
    "#};
    pod_command(&a, &a_daemon)
        .args(["exec", "test", "--", "sh", "-c", &script])
        .success()
        .unwrap();
    let mut delivery = TestProcess::spawn(pod_command(&a, &a_daemon).args(["list", "--sync"]));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pod_command(&a, &a_daemon)
        .args([
            "exec",
            "test",
            "--",
            "test",
            "-e",
            "/tmp/registration-delivery-blocked",
        ])
        .output()
        .unwrap()
        .status
        .success()
    {
        assert!(
            Instant::now() < deadline,
            "delivery did not reach gate: {}",
            delivery.output()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    b_daemon.kill();
    let b_daemon = TestDaemon::start(&b_home);
    let mut reconnect =
        TestProcess::spawn(pod_command(&b, &b_daemon).args(["enter", "test", "--", "true"]));
    reconnect.success(
        Duration::from_secs(10),
        "reconnect waited for unrelated delivery",
    );
    // Reconnection has completed while the first transfer still owns its
    // destination. Releasing it now must preserve its captured commit.
    assert!(delivery.child.try_wait().unwrap().is_none());
    pod_command(&a, &a_daemon)
        .args([
            "exec",
            "test",
            "--",
            "rm",
            "/tmp/hold-registration-delivery",
        ])
        .success()
        .unwrap();
    delivery.success(Duration::from_secs(10), "captured delivery did not finish");
    let received = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(a.path())
        .success()
        .unwrap();
    assert_eq!(
        String::from_utf8(received).unwrap().trim(),
        "captured before reconnect"
    );
}
