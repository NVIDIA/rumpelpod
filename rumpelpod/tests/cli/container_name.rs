// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pod names obey the same restrictions at every input boundary. Repository
//! names can contain other characters because backend identity includes a hash.

use std::fs;

use crate::common::{pod_command, write_test_devcontainer, TestDaemon, TestHome, TestRepo};
use crate::executor::ExecutorResources;

#[test]
fn unicode_pod_name_is_rejected() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    let output = pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "caf\u{00e9}-\u{1f680}",
            "--",
            "echo",
            "hello",
        ])
        .output()
        .expect("rumpel enter failed to execute");

    assert!(
        !output.status.success(),
        "Unicode pod name should be rejected"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid pod name"),
        "Should report invalid character, got: {}",
        stderr,
    );
}

#[test]
fn unicode_repo_path() {
    // Unicode repository names must not become invalid backend names.
    let repo = TestRepo::new_with_prefix("rumpelpod-\u{00fc}bung-");
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    let output = pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "echo", "hello"])
        .output()
        .expect("rumpel enter failed to execute");

    assert!(
        output.status.success(),
        "Unicode repo path should work: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "hello");
}

#[test]
fn spaces_in_pod_name_rejected() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    let output = pod_command(&repo, &daemon)
        .args(["enter", "--create", "my pod", "--", "echo", "hello"])
        .output()
        .expect("rumpel enter failed to execute");

    assert!(
        !output.status.success(),
        "Pod name with spaces should be rejected"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid pod name"),
        "Should report invalid character, got: {}",
        stderr,
    );
}

#[test]
fn pod_names_are_validated_before_contacting_the_daemon() {
    // Fork used to accept names which the backend could not represent. A
    // missing daemon proves all commands reject them at the CLI boundary.
    let socket = tempfile::tempdir().unwrap();
    for name in [
        "dev.js",
        "dev.py",
        "dev.lock",
        ".",
        "..",
        "UPPER",
        "under_score",
    ] {
        for args in [
            vec!["enter", "--create", name, "--", "true"],
            vec!["fork", "source", name],
            vec!["connect", name],
        ] {
            let output = std::process::Command::new("rumpel")
                .args(args)
                .env(
                    "RUMPELPOD_DAEMON_SOCKET",
                    socket.path().join("missing.sock"),
                )
                .output()
                .unwrap();
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("invalid pod name"), "{stderr}");
            assert!(!stderr.contains("panicked"), "{stderr}");
        }
    }
}
