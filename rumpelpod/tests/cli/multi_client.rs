// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::process::Command;

use rumpelpod::CommandExt;

use crate::common::{pod_command, write_test_devcontainer, TestDaemon, TestHome, TestRepo};
use crate::executor::{executor_mode, executor_supports_stop, ExecutorMode, ExecutorResources};

#[test]
fn multi_client_sync_discovers_and_connects_without_creator_database() {
    if !executor_supports_stop() {
        return;
    }
    let a = TestRepo::new();
    let b = TestRepo::new();
    let a_home = TestHome::new();
    let b_home = TestHome::new();
    let executor = ExecutorResources::setup(&a_home);
    match executor_mode() {
        ExecutorMode::Docker => b_home.link_local_bin("docker"),
        ExecutorMode::Podman => b_home.link_local_bin("podman"),
        ExecutorMode::Ssh => {
            b_home.link_local_bins(&["docker", "ssh"]);
            fs::create_dir_all(b_home.path().join(".ssh")).unwrap();
            fs::copy(
                a_home.path().join(".ssh/config"),
                b_home.path().join(".ssh/config"),
            )
            .unwrap();
        }
        ExecutorMode::K8s => unreachable!("test requires stop support"),
    }
    let a_daemon = TestDaemon::start(&a_home);
    let b_daemon = TestDaemon::start(&b_home);
    write_test_devcontainer(&a, "", "");
    write_test_devcontainer(&b, "", "");
    let repo_name = a.path().file_name().unwrap().to_str().unwrap();
    for (repo, client_name) in [(&a, "laptop"), (&b, "desktop")] {
        let mut config: serde_json::Value = serde_json::from_str(&executor.json).unwrap();
        config["repoName"] = repo_name.into();
        config["clientName"] = client_name.into();
        fs::write(
            repo.path().join(".rumpelpod.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
    }
    pod_command(&a, &a_daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-c",
            "echo original > /tmp/instance",
        ])
        .success()
        .unwrap();
    let cached = pod_command(&b, &b_daemon).arg("list").success().unwrap();
    assert!(!String::from_utf8(cached).unwrap().contains("test"));
    let discovered = pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    assert!(String::from_utf8(discovered).unwrap().contains("test"));
    fs::write(
        b.path().join(".devcontainer/devcontainer.json"),
        "invalid JSON",
    )
    .unwrap();
    let marker = pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "cat", "/tmp/instance"])
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(marker).unwrap().trim(), "original");
    pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            "from B",
        ])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    for repo in [&a, &b] {
        let commit = Command::new("git")
            .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
            .current_dir(repo.path())
            .success()
            .unwrap();
        assert_eq!(String::from_utf8(commit).unwrap().trim(), "from B");
    }
    let remotes = pod_command(&a, &a_daemon)
        .args(["enter", "test", "--", "git", "remote"])
        .success()
        .unwrap();
    let remotes = String::from_utf8(remotes).unwrap();
    assert!(remotes.lines().any(|r| r == "host@laptop"));
    assert!(remotes.lines().any(|r| r == "host@desktop"));

    Command::new("git")
        .args(["commit", "--allow-empty", "-m", "desktop host change"])
        .current_dir(b.path())
        .success()
        .unwrap();
    let branch = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(b.path())
        .success()
        .unwrap();
    let branch = String::from_utf8(branch).unwrap().trim().to_string();
    let expected = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(b.path())
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["connect", "test", "--make-primary"])
        .success()
        .unwrap();
    pod_command(&a, &a_daemon)
        .args(["enter", "test", "--", "git", "fetch", "host", &branch])
        .success()
        .unwrap();
    let actual = pod_command(&a, &a_daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "rev-parse",
            &format!("host/{branch}"),
        ])
        .success()
        .unwrap();
    assert_eq!(actual, expected);
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "fetch", "host@laptop"])
        .success()
        .unwrap();
    Command::new("git")
        .args(["branch", "feature"])
        .current_dir(b.path())
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "fetch", "host"])
        .success()
        .unwrap();
    Command::new("git")
        .args(["branch", "-D", "feature"])
        .current_dir(b.path())
        .success()
        .unwrap();
    Command::new("git")
        .args(["branch", "feature/topic"])
        .current_dir(b.path())
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "fetch", "--prune", "host"])
        .success()
        .unwrap();
    let alias = pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "symbolic-ref",
            "refs/remotes/host/feature/topic",
        ])
        .success()
        .unwrap();
    assert_eq!(
        String::from_utf8(alias).unwrap().trim(),
        "refs/host/feature/topic@desktop"
    );
    pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "rev-parse",
            &format!("host/{branch}@laptop"),
        ])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["stop", "--wait", "test"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "test", "-f", "/tmp/instance"])
        .success()
        .unwrap();
}

#[test]
fn multi_client_creation_conflict_imports_for_next_enter() {
    if !executor_supports_stop() {
        return;
    }
    let a = TestRepo::new();
    let b = TestRepo::new();
    let a_home = TestHome::new();
    let b_home = TestHome::new();
    let executor = ExecutorResources::setup(&a_home);
    match executor_mode() {
        ExecutorMode::Docker => b_home.link_local_bin("docker"),
        ExecutorMode::Podman => b_home.link_local_bin("podman"),
        ExecutorMode::Ssh => {
            b_home.link_local_bins(&["docker", "ssh"]);
            fs::create_dir_all(b_home.path().join(".ssh")).unwrap();
            fs::copy(
                a_home.path().join(".ssh/config"),
                b_home.path().join(".ssh/config"),
            )
            .unwrap();
        }
        ExecutorMode::K8s => unreachable!("test requires stop support"),
    }
    let a_daemon = TestDaemon::start(&a_home);
    let b_daemon = TestDaemon::start(&b_home);
    let repo_name = a.path().file_name().unwrap().to_str().unwrap();
    for (repo, client_name) in [(&a, "laptop"), (&b, "desktop")] {
        write_test_devcontainer(repo, "", "");
        let mut config: serde_json::Value = serde_json::from_str(&executor.json).unwrap();
        config["repoName"] = repo_name.into();
        config["clientName"] = client_name.into();
        fs::write(
            repo.path().join(".rumpelpod.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
    }
    pod_command(&a, &a_daemon)
        .args(["enter", "--create", "test", "--", "touch", "/tmp/original"])
        .success()
        .unwrap();
    let conflict = pod_command(&b, &b_daemon)
        .args(["enter", "--create", "test", "--", "false"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("was imported"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "test", "-f", "/tmp/original"])
        .success()
        .unwrap();
}
