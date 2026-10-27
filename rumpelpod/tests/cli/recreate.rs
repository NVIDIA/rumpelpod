// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the `rumpel recreate` subcommand.

use std::fs;

use indoc::indoc;

use crate::common::{
    ensure_pi_config_via_daemon, launch_pod_via_daemon, pod_command, write_host_pi_settings,
    write_test_devcontainer, write_test_devcontainer_with_fake_pi, TestDaemon, TestHome, TestRepo,
};
use crate::executor::ExecutorResources;
use rumpelpod::CommandExt;

#[test]
fn recreate_preserves_dirty_files_but_resets_container() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // 1. Enter pod and create a dirty file in the repo, and a file in /tmp
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-c",
            "echo 'dirty content' > dirty_file.txt && echo 'temp content' > /tmp/temp_file.txt",
        ])
        .success()
        .expect("rumpel enter failed");

    // 2. Recreate the pod
    pod_command(&repo, &daemon)
        .args(["recreate", "test"])
        .success()
        .expect("pod recreate failed");

    // 3. Verify dirty file exists and has correct content (repo is preserved)
    let stdout = pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "cat", "dirty_file.txt"])
        .success()
        .expect("pod check failed");

    let content = String::from_utf8_lossy(&stdout);
    assert_eq!(content.trim(), "dirty content");

    // 4. Verify /tmp/temp_file.txt is gone (container was reset)
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "test",
            "!",
            "-f",
            "/tmp/temp_file.txt",
        ])
        .success()
        .expect("File in /tmp should have been removed after recreate");
}

#[test]
fn recreate_preserves_untracked_files() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // 1. Create untracked file
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "touch", "untracked.txt"])
        .success()
        .expect("rumpel enter failed");

    // 2. Recreate
    pod_command(&repo, &daemon)
        .args(["recreate", "test"])
        .success()
        .expect("pod recreate failed");

    // 3. Verify file exists
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "ls", "untracked.txt"])
        .success()
        .expect("untracked file should exist");
}

#[test]
fn recreate_preserves_pi_state() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer_with_fake_pi(&repo);
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    let launch = launch_pod_via_daemon(&repo, &daemon, "test");
    write_host_pi_settings(&home, "host-before");
    ensure_pi_config_via_daemon(&repo, &daemon, "test", &launch);

    pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            r#"mkdir -p "$HOME/.pi/agent" && printf '{"defaultProjectTrust":"always","source":"pod"}' > "$HOME/.pi/agent/settings.json""#,
        ])
        .success()
        .expect("create pi state failed");

    write_host_pi_settings(&home, "host-after");

    pod_command(&repo, &daemon)
        .args(["recreate", "test"])
        .success()
        .expect("pod recreate failed");

    let launch = launch_pod_via_daemon(&repo, &daemon, "test");
    ensure_pi_config_via_daemon(&repo, &daemon, "test", &launch);

    let stdout = pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "cat",
            "/home/testuser/.pi/agent/settings.json",
        ])
        .success()
        .expect("read recreated pi state failed");
    let stdout = String::from_utf8_lossy(&stdout);
    assert!(stdout.contains(r#""source":"pod""#), "{stdout}");
}

#[test]
fn recreate_preserves_modified_tracked_files() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // 1. Modify a tracked file (README.md exists in the test repo)
    // Actually TestRepo doesn't create README.md. It creates an empty commit.
    // Let's modify a file that we create and commit first.

    // Create a file and commit it
    std::process::Command::new("git")
        .args(["checkout", "-b", "main"])
        .current_dir(repo.path())
        .output()
        .expect("git checkout failed");

    std::fs::write(repo.path().join("tracked.txt"), "original").expect("write failed");
    std::process::Command::new("git")
        .args(["add", "tracked.txt"])
        .current_dir(repo.path())
        .output()
        .expect("git add failed");
    std::process::Command::new("git")
        .args(["commit", "-m", "add tracked file"])
        .current_dir(repo.path())
        .output()
        .expect("git commit failed");

    // 2. Modify it in pod
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-c",
            "echo 'modification' >> tracked.txt",
        ])
        .success()
        .expect("rumpel enter failed");

    // 3. Recreate
    pod_command(&repo, &daemon)
        .args(["recreate", "test"])
        .success()
        .expect("pod recreate failed");

    // 4. Verify modification exists
    let stdout = pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "cat", "tracked.txt"])
        .success()
        .expect("check failed");

    let content = String::from_utf8_lossy(&stdout);
    assert!(content.contains("modification"));
}

#[test]
fn recreate_nonexistent_pod_fails() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    let output = pod_command(&repo, &daemon)
        .args(["recreate", "no-such-pod"])
        .output()
        .expect("failed to run rumpel recreate");

    assert!(!output.status.success());

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does not exist"),
        "should report pod does not exist: {stderr}",
    );
}

#[test]
fn recreate_preserves_pod_commits_branches_and_dirty_files() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "RUN apk add --no-cache git-lfs", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
                set -eu
                git lfs install --local
                git lfs track '*.bin'
                printf 'committed LFS content\n' > payload.bin
                printf 'pod commit\n' > committed.txt
                git add committed.txt .gitattributes payload.bin
                git commit --no-verify -m 'Committed only in the pod'
                git checkout -b feature
                printf 'feature content\n' > feature.txt
                git add feature.txt
                git commit --no-verify -m 'Independent pod branch'
                git update-ref refs/remotes/archive/work "$(git commit-tree HEAD^{tree} -p HEAD -m 'Fetched archive branch')"
                git checkout test
                printf 'dirty edit\n' >> committed.txt
                printf 'untracked content\n' > untracked.txt
                printf 'staged text\n' > staged.txt
                printf 'staged LFS content\n' > payload.bin
                git add staged.txt payload.bin
                printf 'working text\n' > staged.txt
                printf 'working LFS content\n' > payload.bin
            "#},
        ])
        .success()
        .unwrap();
    let branches = pod_command(&repo, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads/test",
            "refs/heads/feature",
            "refs/remotes/archive/work",
        ])
        .success()
        .unwrap();

    pod_command(&repo, &daemon)
        .args(["recreate", "test"])
        .success()
        .unwrap();

    let restored = pod_command(&repo, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads/test",
            "refs/heads/feature",
            "refs/remotes/archive/work",
        ])
        .success()
        .unwrap();
    assert_eq!(restored, branches);
    let current = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "git", "branch", "--show-current"])
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(current).unwrap().trim(), "test");
    let dirty = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "cat", "committed.txt"])
        .success()
        .unwrap();
    assert_eq!(dirty, b"pod commit\ndirty edit\n");
    let untracked = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "cat", "untracked.txt"])
        .success()
        .unwrap();
    assert_eq!(untracked, b"untracked content\n");
    let feature = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "git", "show", "feature:feature.txt"])
        .success()
        .unwrap();
    assert_eq!(feature, b"feature content\n");
    let staged = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "git", "show", ":staged.txt"])
        .success()
        .unwrap();
    assert_eq!(staged, b"staged text\n");
    let working = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "cat", "staged.txt"])
        .success()
        .unwrap();
    assert_eq!(working, b"working text\n");
    let staged_lfs = pod_command(&repo, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "sh",
            "-c",
            "git show :payload.bin | git lfs smudge",
        ])
        .success()
        .unwrap();
    assert_eq!(staged_lfs, b"staged LFS content\n");
    let working_lfs = pod_command(&repo, &daemon)
        .args(["exec", "test", "--", "cat", "payload.bin"])
        .success()
        .unwrap();
    assert_eq!(working_lfs, b"working LFS content\n");
}

#[test]
fn recreate_build_failure_retains_checkpoint_and_blocks_another_recreation() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-c",
            "printf 'recover this file\n' > dirty.txt",
        ])
        .success()
        .unwrap();
    write_test_devcontainer(&repo, "RUN exit 1", "");
    let failed = pod_command(&repo, &daemon)
        .args(["recreate", "test"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let root = home.path().join("state/rumpelpod/recreate-checkpoints");
    assert!(
        root.is_dir(),
        "No recovery directory was retained. {}",
        String::from_utf8_lossy(&failed.stderr)
    );
    let bundles: Vec<_> = walkdir::WalkDir::new(&root)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_name() == "repository.bundle")
        .map(|entry| entry.into_path())
        .collect();
    assert_eq!(
        bundles.len(),
        1,
        "expected one retained checkpoint under {}",
        root.display()
    );
    let checkpoint = bundles[0].parent().unwrap();
    let checkpoint_text = checkpoint.to_string_lossy();
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(
        error.contains(checkpoint_text.as_ref()),
        "checkpoint location missing from error: {error}"
    );
    for name in ["repository.bundle", "changes.patch", "README"] {
        let path = checkpoint.join(name);
        assert!(path.is_file(), "missing checkpoint file {}", path.display());
        assert!(
            fs::metadata(path).unwrap().len() > 0,
            "empty checkpoint file {name}"
        );
    }
    let saved_patch = fs::read(checkpoint.join("changes.patch")).unwrap();
    assert!(String::from_utf8_lossy(&saved_patch).contains("recover this file"));

    // Fixing the build must not replace an unresolved recovery checkpoint.
    write_test_devcontainer(&repo, "", "");
    let retry = pod_command(&repo, &daemon)
        .args(["recreate", "test"])
        .output()
        .unwrap();
    assert!(!retry.status.success());
    let error = String::from_utf8_lossy(&retry.stderr);
    assert!(
        error.contains(checkpoint_text.as_ref()),
        "pending checkpoint was not reported: {error}"
    );
    assert_eq!(
        fs::read(checkpoint.join("changes.patch")).unwrap(),
        saved_patch
    );
    assert!(checkpoint.join("repository.bundle").is_file());
}

#[test]
fn recreate_refuses_initialized_and_retained_submodule_repositories() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "sh", "-c", indoc! {r#"
            set -eu
            git init /tmp/submodule-source
            git -C /tmp/submodule-source -c user.name=Test -c user.email=test@example.com commit --allow-empty -m Base
            git -c protocol.file.allow=always submodule add /tmp/submodule-source module
            git -C module -c user.name=Test -c user.email=test@example.com commit --allow-empty -m Unpublished
            touch /tmp/original-pod
        "#}]).success().unwrap();
    let saved = pod_command(&repo, &daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "--git-dir",
            ".git/modules/module",
            "rev-parse",
            "HEAD",
        ])
        .success()
        .unwrap();
    for state in ["initialized", "deinitialized"] {
        if state == "deinitialized" {
            pod_command(&repo, &daemon)
                .args([
                    "exec",
                    "test",
                    "--",
                    "git",
                    "submodule",
                    "deinit",
                    "-f",
                    "module",
                ])
                .success()
                .unwrap();
        }
        let output = pod_command(&repo, &daemon)
            .args(["recreate", "test"])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "recreation accepted {state} submodule data"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("submodule"),
            "{state}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let preserved = pod_command(&repo, &daemon)
            .args([
                "exec",
                "test",
                "--",
                "git",
                "--git-dir",
                ".git/modules/module",
                "rev-parse",
                "HEAD",
            ])
            .success()
            .unwrap();
        assert_eq!(preserved, saved, "{state}");
        pod_command(&repo, &daemon)
            .args(["exec", "test", "--", "test", "-f", "/tmp/original-pod"])
            .success()
            .unwrap();
    }
}
