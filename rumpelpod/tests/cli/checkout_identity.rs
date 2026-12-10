// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use indoc::formatdoc;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

use rumpelpod::daemon::db;
use rumpelpod::CommandExt;

use crate::common::{
    pod_command, wait_for_pid, write_test_devcontainer, TestDaemon, TestHome, TestProcess,
    TestRepo, TEST_REPO_PATH,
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
fn checkout_identity_move_is_rejected_without_changing_running_pods() {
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
    let discovery = pod_command(&repo, &daemon)
        .current_dir(&moved)
        .args(["list", "--sync"])
        .output()
        .unwrap();
    assert!(!discovery.status.success());
    assert!(String::from_utf8_lossy(&discovery.stderr).contains("Restore that path"));
    for previous in [&original, &other] {
        let unchanged = db::get_pod(&database, repo.path(), &previous.name)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.id, previous.id);
        assert_eq!(unchanged.git_token, previous.git_token);
        assert_eq!(unchanged.container_id, previous.container_id);
        assert!(db::get_pod(&database, &moved, &previous.name)
            .unwrap()
            .is_none());
        Command::new("docker")
            .args(["exec", &previous.container_id, "true"])
            .success()
            .unwrap();
    }
    // Restoring the path repairs availability without rewriting bindings or
    // restarting either workspace under another client's identity.
    fs::rename(&moved, repo.path()).unwrap();
    for name in ["first", "second"] {
        pod_command(&repo, &daemon)
            .args(["enter", name, "--", "git", "fetch", "host"])
            .success()
            .unwrap();
    }
    assert_eq!(db::list_all_pods(&database).unwrap().len(), 2);
}

#[test]
fn checkout_identity_replacement_requires_explicit_forget_before_attachment() {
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
    assert!(String::from_utf8_lossy(&stale.stderr).contains("--forget"));

    let discovery = pod_command(&repo, &daemon)
        .args(["list", "--sync"])
        .output()
        .unwrap();
    assert!(!discovery.status.success());
    assert!(String::from_utf8_lossy(&discovery.stderr).contains("--forget"));
    let unchanged = db::get_pod(&database, repo.path(), "test")
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.checkout_id, original.checkout_id);
    assert_eq!(unchanged.git_token, original.git_token);
    pod_command(&repo, &daemon)
        .args(["delete", "--forget", "test"])
        .success()
        .unwrap();
    pod_command(&repo, &daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let rebound = db::get_pod(&database, repo.path(), "test")
        .unwrap()
        .unwrap();
    assert_eq!(rebound.container_id, original.container_id);
    assert_ne!(rebound.checkout_id, original.checkout_id);
    assert_ne!(rebound.git_token, original.git_token);
    assert!(db::get_pod_by_token(&database, &original.git_token)
        .unwrap()
        .is_none());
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

#[test]
fn checkout_identity_stale_ref_claim_cannot_erase_replacement_refs() {
    let repo = TestRepo::new();
    let host = rumpelpod::config::Host::Localhost {
        engine: rumpelpod::config::ContainerEngine::Docker,
    };
    let mut manifest: rumpelpod::pod_metadata::Manifest = serde_json::from_value(serde_json::json!({
        "initialized": true, "git_initialized": true, "schema": 1,
        "repo_name": "repo", "pod_name": "test", "instance": "original",
        "created_at": "", "creator_version": "", "source_repo_path": repo.path(),
        "image": "", "raw_devcontainer": "{}", "devcontainer": {},
        "workspace": repo.path(), "local_env": {}, "token": "", "agent_service": "",
        "compose_config": "", "compose_project": "", "compose_override": "", "creator_client": ""
    })).unwrap();
    let absent = rumpelpod::pod_metadata::ref_owner_snapshot(repo.path(), "test").unwrap();
    rumpelpod::pod_metadata::claim_refs(
        repo.path(),
        &host,
        &manifest.pod_name,
        &manifest.instance,
        &absent,
    )
    .unwrap();
    let before_discovery =
        rumpelpod::pod_metadata::ref_owner_snapshot(repo.path(), "test").unwrap();
    let original = manifest.clone();
    manifest.instance = "replacement".into();
    rumpelpod::pod_metadata::claim_refs(
        repo.path(),
        &host,
        &manifest.pod_name,
        &manifest.instance,
        &before_discovery,
    )
    .unwrap();
    Command::new("git")
        .args(["update-ref", "refs/rumpelpod/test", "HEAD"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    // A delayed engine response describes the old instance. Its stale claim
    // must fail before the old binding could authorize cleanup of new refs.
    let error = rumpelpod::pod_metadata::claim_refs(
        repo.path(),
        &host,
        &original.pod_name,
        &original.instance,
        &before_discovery,
    )
    .unwrap_err();
    assert!(error.to_string().contains("ownership changed"));
    rumpelpod::pod_metadata::clean_owned_refs(repo.path(), "test", "original", || {
        panic!("stale binding was allowed to remove replacement refs")
    })
    .unwrap();
    assert!(rumpelpod::pod_metadata::owns_refs(repo.path(), "test", "replacement").unwrap());
    Command::new("git")
        .args(["rev-parse", "--verify", "refs/rumpelpod/test"])
        .current_dir(repo.path())
        .success()
        .unwrap();
}

#[test]
fn checkout_identity_stale_discovery_cannot_clear_live_replacement() {
    if !require_docker() {
        return;
    }
    let a = TestRepo::new();
    let parent = tempfile::tempdir().unwrap();
    let b = parent.path().join(a.path().file_name().unwrap());
    Command::new("git")
        .args(["worktree", "add", "-b", "secondary"])
        .arg(&b)
        .current_dir(a.path())
        .success()
        .unwrap();
    write_test_devcontainer(&a, "", "");
    // Worktree gitfiles refer to host paths. Let image preparation clone its
    // portable snapshot instead of baking that gitfile into the workspace.
    let dockerfile = fs::read_to_string(a.path().join(".devcontainer/Dockerfile")).unwrap();
    let dockerfile = dockerfile
        .lines()
        .filter(|line| !line.trim_start().starts_with("COPY "))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(a.path().join(".devcontainer/Dockerfile"), dockerfile).unwrap();
    fs::create_dir_all(b.join(".devcontainer")).unwrap();
    for file in ["Dockerfile", "devcontainer.json"] {
        fs::copy(
            a.path().join(".devcontainer").join(file),
            b.join(".devcontainer").join(file),
        )
        .unwrap();
    }
    let a_home = TestHome::new();
    let b_home = TestHome::new();
    let _executor = ExecutorResources::setup(&a_home);
    b_home.link_local_bin("docker");
    let docker = a_home.bin_dir().join("docker");
    let real_docker = fs::canonicalize(&docker).unwrap();
    let gate = a_home.path().display();
    fs::remove_file(&docker).unwrap();
    fs::write(
        &docker,
        formatdoc! {r#"
        #!/bin/sh
        case " $* " in
            *"/opt/rumpelpod/manifest.json - "*)
                if test -e '{gate}/hold-inventory'; then
                    rm '{gate}/hold-inventory'
                    '{real_docker}' "$@" > '{gate}/manifest.tar' || exit $?
                    echo $$ > '{gate}/inventory-blocked'
                    count=0
                    while ! test -e '{gate}/release-inventory'; do
                        count=$((count + 1))
                        test "$count" -lt 1200 || exit 1
                        sleep 0.05
                    done
                    cat '{gate}/manifest.tar'
                    exit 0
                fi
                ;;
        esac
        exec '{real_docker}' "$@"
    "#, real_docker=real_docker.display()},
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let a_daemon = TestDaemon::start(&a_home);
    let b_daemon = TestDaemon::start(&b_home);
    pod_command(&a, &a_daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    pod_command(&a, &b_daemon)
        .current_dir(&b)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    fs::write(a_home.path().join("hold-inventory"), "").unwrap();
    let mut stale = TestProcess::spawn(pod_command(&a, &a_daemon).args(["list", "--sync"]));
    wait_for_pid(&a_home.path().join("inventory-blocked"));
    pod_command(&a, &b_daemon)
        .current_dir(&b)
        .args(["delete", "--force", "--wait", "test"])
        .success()
        .unwrap();
    pod_command(&a, &b_daemon).current_dir(&b).args([
        "enter", "--create", "test", "--", "sh", "-c",
        "echo replacement > work.txt && git add work.txt && git commit --no-verify -m replacement",
    ]).success().unwrap();
    let expected = Command::new("git")
        .args(["rev-parse", "refs/rumpelpod/test"])
        .current_dir(&b)
        .success()
        .unwrap();
    // Discovery returns an internally valid old manifest after the shared
    // store already contains the replacement's work. Its claim must fail.
    fs::write(a_home.path().join("release-inventory"), "").unwrap();
    let failure = stale.failure(Duration::from_secs(10), "stale discovery should fail");
    assert!(failure.contains("ownership changed"), "{failure}");
    pod_command(&a, &a_daemon)
        .args(["delete", "--force", "--wait", "test"])
        .success()
        .unwrap();
    let actual = Command::new("git")
        .args(["rev-parse", "refs/rumpelpod/test"])
        .current_dir(&b)
        .success()
        .unwrap();
    assert_eq!(actual, expected);
    let content = pod_command(&a, &b_daemon)
        .current_dir(&b)
        .args(["enter", "test", "--", "cat", "work.txt"])
        .success()
        .unwrap();
    assert_eq!(content, b"replacement\n");
}

#[test]
fn checkout_identity_failed_kubernetes_creation_preserves_owned_refs() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let host = rumpelpod::config::Host::Kubernetes {
        context: "unavailable-context".into(),
        namespace: "unavailable-namespace".into(),
        registry: "unavailable.invalid".into(),
        node_selector: None,
        tolerations: None,
        builder: None,
        image_builder: rumpelpod::config::ContainerEngine::Docker,
    };
    let live = rumpelpod::pod_metadata::instance_id("live-token");
    rumpelpod::pod_metadata::claim_refs(repo.path(), &host, "test", &live, &None).unwrap();
    Command::new("git")
        .args(["update-ref", "refs/rumpelpod/test", "HEAD"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let path = home.path().join("state/rumpelpod/db.sqlite");
    let conn = db::open_db(&path).unwrap();
    db::create_pod(
        &conn,
        repo.path(),
        "test",
        &host,
        "failed-token",
        "image",
        "{}",
        "[]",
    )
    .unwrap();
    drop(conn);
    let daemon = TestDaemon::start(&home);
    // A failed contender has no manifest or backend ID. Forgetting it must
    // neither contact its unavailable cluster nor erase the live owner's refs.
    pod_command(&repo, &daemon)
        .args(["delete", "--forget", "test"])
        .success()
        .unwrap();
    Command::new("git")
        .args(["show-ref", "--verify", "refs/rumpelpod/test"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert!(rumpelpod::pod_metadata::owns_refs(repo.path(), "test", &live).unwrap());
}
