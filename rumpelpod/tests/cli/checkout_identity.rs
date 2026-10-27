// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::process::Command;

use rumpelpod::daemon::db;
use rumpelpod::CommandExt;

use crate::common::{
    pod_command, write_test_devcontainer, TestDaemon, TestHome, TestRepo, TEST_REPO_PATH,
};
use crate::executor::{executor_mode, skip_test, ExecutorMode, ExecutorResources};

fn require_docker() -> bool {
    match executor_mode() {
        ExecutorMode::Docker => true,
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            false
        }
    }
}

#[test]
fn checkout_identity_move_rebinds_all_pods_and_releases_old_transports() {
    if !require_docker() {
        return;
    }
    let repo = TestRepo::new();
    let destination = tempfile::tempdir().unwrap();
    let moved = destination.path().join(repo.path().file_name().unwrap());
    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    for name in ["first", "second"] {
        pod_command(&repo, &daemon)
            .args(["enter", "--create", name, "--", "true"])
            .success()
            .unwrap();
    }
    let database = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let original = db::get_pod(&database, repo.path(), "first")
        .unwrap()
        .unwrap();
    let other = db::get_pod(&database, repo.path(), "second")
        .unwrap()
        .unwrap();
    fs::rename(repo.path(), &moved).unwrap();
    pod_command(&repo, &daemon)
        .current_dir(&moved)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    assert!(db::get_pod(&database, repo.path(), "first")
        .unwrap()
        .is_none());
    assert!(db::get_pod(&database, repo.path(), "second")
        .unwrap()
        .is_none());
    for previous in [&original, &other] {
        let rebound = db::get_pod(&database, &moved, &previous.name)
            .unwrap()
            .unwrap();
        assert_eq!(rebound.id, previous.id);
        assert_eq!(rebound.checkout_id, previous.checkout_id);
        assert_eq!(rebound.git_token, previous.git_token);
        assert_eq!(rebound.container_id, previous.container_id);
        let authorized = db::get_pod_by_token(&database, &previous.git_token)
            .unwrap()
            .unwrap();
        assert_eq!(authorized.repo_path, moved.to_string_lossy());
        pod_command(&repo, &daemon)
            .current_dir(&moved)
            .args(["enter", &previous.name, "--", "git", "fetch", "host"])
            .success()
            .unwrap();
        pod_command(&repo, &daemon)
            .current_dir(&moved)
            .args([
                "exec",
                &previous.name,
                "--",
                "git",
                "commit",
                "--no-verify",
                "--allow-empty",
                "-m",
                "after move",
            ])
            .success()
            .unwrap();
        let subject = Command::new("git")
            .args([
                "log",
                "-1",
                "--format=%s",
                &format!("refs/rumpelpod/{}", previous.name),
            ])
            .current_dir(&moved)
            .success()
            .unwrap();
        assert_eq!(String::from_utf8(subject).unwrap().trim(), "after move");
    }
    assert_eq!(db::list_all_pods(&database).unwrap().len(), 2);
}

#[test]
fn checkout_identity_replacement_revokes_old_source_without_changing_primary() {
    if !require_docker() {
        return;
    }
    let repo = TestRepo::new();
    let saved_git = tempfile::tempdir().unwrap();
    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    let database = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let original = db::get_pod(&database, repo.path(), "test")
        .unwrap()
        .unwrap();
    let old_head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let branch = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let branch = String::from_utf8(branch).unwrap().trim().to_string();
    fs::rename(
        repo.path().join(".git"),
        saved_git.path().join("original.git"),
    )
    .unwrap();
    for arguments in [
        vec!["init", "-b", &branch],
        vec!["config", "user.name", "Replacement"],
        vec!["config", "user.email", "replacement@example.com"],
    ] {
        Command::new("git")
            .args(arguments)
            .current_dir(repo.path())
            .success()
            .unwrap();
    }
    fs::write(
        repo.path().join("replacement.txt"),
        "replacement checkout\n",
    )
    .unwrap();
    Command::new("git")
        .args(["add", "."])
        .current_dir(repo.path())
        .success()
        .unwrap();
    Command::new("git")
        .args(["commit", "-m", "replacement checkout"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let replacement_head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert_ne!(old_head, replacement_head);

    // The old pod remains running. Its old primary capability must not read the
    // replacement repository, even before the user explicitly refreshes it.
    let denied = Command::new("docker")
        .args([
            "exec",
            &original.container_id,
            "git",
            "-C",
            TEST_REPO_PATH,
            "fetch",
            "host",
            &branch,
        ])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(!repo.path().join(".git/rumpelpod-client.json").exists());
    let stale = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "true"])
        .output()
        .unwrap();
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("list --sync"));

    pod_command(&repo, &daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let rebound = db::get_pod(&database, repo.path(), "test")
        .unwrap()
        .unwrap();
    assert_eq!(rebound.container_id, original.container_id);
    assert_eq!(rebound.id, original.id);
    assert_ne!(rebound.checkout_id, original.checkout_id);
    assert_ne!(rebound.git_token, original.git_token);
    assert!(db::get_pod_by_token(&database, &original.git_token)
        .unwrap()
        .is_none());
    let archived: i64 = database
        .query_row(
            "SELECT count(*) FROM retired_pod_bindings WHERE git_token = ?",
            [&original.git_token],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(archived, 1);
    let manifest: serde_json::Value = serde_json::from_str(&rebound.manifest).unwrap();
    assert_eq!(manifest["creator_client"], original.checkout_id);
    pod_command(&repo, &daemon)
        .args(["enter", "test", "--", "true"])
        .success()
        .unwrap();
    let fetch = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "git", "fetch", "host"])
        .output()
        .unwrap();
    assert!(
        !fetch.status.success(),
        "the replacement checkout became the primary"
    );
    pod_command(&repo, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            "secondary delivery",
        ])
        .success()
        .unwrap();
    let delivered = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert_eq!(
        String::from_utf8(delivered).unwrap().trim(),
        "secondary delivery"
    );
    let unchanged = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert_eq!(unchanged, replacement_head);
}
