// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the `rumpel delete` subcommand.

use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

use git2::Repository;
use indoc::{formatdoc, indoc};
use rumpelpod::config::{ContainerEngine, Host};
use rumpelpod::daemon::db::{self, PodId, PodStatus};
use rumpelpod::daemon::protocol::{Daemon, DaemonClient, PodListMode};
use rumpelpod::CommandExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::common::{
    pod_command, write_test_devcontainer, TestDaemon, TestHome, TestProcess, TestRepo, TEST_USER,
};
use crate::executor::{executor_mode, skip_test, ExecutorMode, ExecutorResources};

// Populate local state without provisioning infrastructure that the test
// is specifically meant to work without.
fn record_disconnected_pod(repo: &TestRepo, home: &TestHome, name: &str, host: &Host) -> PodId {
    let conn = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let repo_path = repo.path().display();
    let token = format!("test-token-{repo_path}-{name}");
    let id = db::create_pod(
        &conn,
        repo.path(),
        name,
        host,
        &token,
        "test-image",
        "{}",
        "[]",
    )
    .unwrap();
    let checkout = rumpelpod::pod_metadata::client_identity(repo.path(), false).unwrap();
    let store = rumpelpod::pod_metadata::ref_store_id(repo.path()).unwrap();
    conn.execute(
        "UPDATE pods SET checkout_id = ?, store_id = ? WHERE id = ?",
        rusqlite::params![checkout.id, store, i64::from(id)],
    )
    .unwrap();
    rumpelpod::pod_metadata::claim_refs(
        repo.path(),
        host,
        name,
        &rumpelpod::pod_metadata::instance_id(&token),
        &None,
    )
    .unwrap();
    db::update_pod_status(&conn, id, PodStatus::Ready).unwrap();
    id
}

fn retired_cluster() -> Host {
    Host::Kubernetes {
        context: "retired-cluster".to_string(),
        namespace: "dev".to_string(),
        registry: "registry.invalid".to_string(),
        node_selector: None,
        tolerations: None,
        builder: None,
        image_builder: ContainerEngine::Docker,
    }
}

#[test]
fn delete_forget_k8s_without_kubeconfig() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let kubeconfig = home.path().join("removed-kubeconfig");
    let mut daemon =
        TestDaemon::start_with_env(&home, &[("KUBECONFIG", kubeconfig.to_str().unwrap())]);
    let id = record_disconnected_pod(&repo, &home, "old-k8s", &retired_cluster());
    let conn = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    db::insert_forwarded_port(&conn, id, "", 8080, 54321, "old port").unwrap();

    let git = Repository::open(repo.path()).unwrap();
    let head = git.head().unwrap().target().unwrap();
    for name in ["refs/rumpelpod/old-k8s", "refs/rumpelpod/main@old-k8s"] {
        git.reference(name, head, false, "record pod tracking")
            .unwrap();
    }

    let output = pod_command(&repo, &daemon)
        .args(["delete", "--wait", "--force", "old-k8s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "normal deletion must require the backend"
    );
    assert!(
        stderr.contains("--forget"),
        "missing recovery hint: {stderr}"
    );
    assert_eq!(
        db::get_pod(&conn, repo.path(), "old-k8s")
            .unwrap()
            .unwrap()
            .status,
        PodStatus::Deleting
    );
    assert!(git.find_reference("refs/rumpelpod/old-k8s").is_ok());

    let output = pod_command(&repo, &daemon)
        .args(["delete", "--forget", "old-k8s"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "forget failed: {stderr}");
    assert!(db::get_pod(&conn, repo.path(), "old-k8s")
        .unwrap()
        .is_none());
    assert!(db::list_forwarded_ports(&conn, id).unwrap().is_empty());
    for name in ["refs/rumpelpod/old-k8s", "refs/rumpelpod/main@old-k8s"] {
        assert_eq!(
            git.find_reference(name)
                .err()
                .expect("tracking ref remains")
                .code(),
            git2::ErrorCode::NotFound
        );
    }

    // A daemon restart must not resurrect the forgotten entry.
    daemon.kill();
    daemon = TestDaemon::start_with_env(&home, &[("KUBECONFIG", kubeconfig.to_str().unwrap())]);
    let output = pod_command(&repo, &daemon).arg("list").output().unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("old-k8s"));
}

#[test]
fn delete_forget_never_contacts_hosts_and_continues_past_missing() {
    let repo = TestRepo::new();
    let other_repo = TestRepo::new();
    let home = TestHome::new();
    // Expose accidental probes even if the backend error is ignored.
    let api = TcpListener::bind("127.0.0.1:0").unwrap();
    api.set_nonblocking(true).unwrap();
    let api_address = api.local_addr().unwrap();
    let kubeconfig = home.path().join("kubeconfig");
    fs::write(
        &kubeconfig,
        formatdoc! {"
        apiVersion: v1
        kind: Config
        clusters:
        - name: retired
          cluster:
            server: http://{api_address}
        contexts:
        - name: retired-cluster
          context:
            cluster: retired
            user: retired
        users:
        - name: retired
          user: {{}}
    "},
    )
    .unwrap();
    let ssh = home.bin_dir().join("ssh");
    fs::write(
        &ssh,
        indoc! {r#"
            #!/bin/sh
            touch "$HOME/ssh-contacted"
            exit 1
        "#},
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = TestDaemon::start_with_env(&home, &[("KUBECONFIG", kubeconfig.to_str().unwrap())]);
    // Socket creation precedes startup reconnection. Wait for a response so
    // that only the forget request can initiate probes of these fixtures.
    let output = pod_command(&repo, &daemon).arg("list").output().unwrap();
    assert!(output.status.success());
    record_disconnected_pod(&repo, &home, "old-k8s", &retired_cluster());
    record_disconnected_pod(
        &repo,
        &home,
        "old-ssh",
        &Host::Ssh {
            ssh_destination: "retired-ssh".to_string(),
            engine: ContainerEngine::Docker,
        },
    );
    record_disconnected_pod(&other_repo, &home, "old-k8s", &retired_cluster());

    let output = pod_command(&repo, &daemon)
        .args(["delete", "--forget", "old-k8s", "missing", "old-ssh"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("pod 'missing' not found"), "{stderr}");
    assert!(stderr.contains("1 pod(s) could not be deleted"), "{stderr}");
    let conn = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    assert!(db::list_pods(&conn, repo.path()).unwrap().is_empty());
    assert!(db::get_pod(&conn, other_repo.path(), "old-k8s")
        .unwrap()
        .is_some());
    assert_eq!(api.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert!(!home.path().join("ssh-contacted").exists());

    // Avoid asking test cleanup to contact the deliberately unresponsive API.
    let output = pod_command(&other_repo, &daemon)
        .args(["delete", "--forget", "old-k8s"])
        .output()
        .unwrap();
    assert!(output.status.success());
}

#[test]
fn delete_forget_clears_pending_creations_without_contacting_host() {
    let repo = TestRepo::new();
    let other_repo = TestRepo::new();
    let home = TestHome::new();
    let api = TcpListener::bind("127.0.0.1:0").unwrap();
    api.set_nonblocking(true).unwrap();
    let api_address = api.local_addr().unwrap();
    let kubeconfig = home.path().join("kubeconfig");
    fs::write(
        &kubeconfig,
        formatdoc! {"
        apiVersion: v1
        kind: Config
        clusters:
        - name: retired
          cluster:
            server: http://{api_address}
        contexts:
        - name: retired-cluster
          context:
            cluster: retired
            user: retired
        users:
        - name: retired
          user: {{}}
    "},
    )
    .unwrap();
    let mut daemon =
        TestDaemon::start_with_env(&home, &[("KUBECONFIG", kubeconfig.to_str().unwrap())]);
    let output = pod_command(&repo, &daemon).arg("list").output().unwrap();
    assert!(output.status.success());

    let conn = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let pending = home.path().join("state/rumpelpod/pending-creations");
    fs::create_dir_all(&pending).unwrap();
    let mut intents = Vec::new();
    for (repository, name) in [
        (&repo, "old-k8s"),
        (&repo, "keep-k8s"),
        (&other_repo, "old-k8s"),
    ] {
        record_disconnected_pod(repository, &home, name, &retired_cluster());
        let pod = db::get_pod(&conn, repository.path(), name)
            .unwrap()
            .unwrap();
        let creation = hex::encode(Sha256::digest(pod.token.as_bytes()))[..32].to_string();
        let path = pending.join(&creation);
        let intent = json!({
            "repo_path": repository.path(),
            "pod_name": name,
            "host": retired_cluster(),
            "creation": creation,
        });
        let temporary = tempfile::NamedTempFile::new_in(&pending).unwrap();
        fs::write(temporary.path(), serde_json::to_vec(&intent).unwrap()).unwrap();
        temporary.persist(&path).unwrap();
        intents.push(path);
    }

    // Current generations must remain wanted while their pod records exist.
    // The test daemon runs creation cleanup every 250 ms.
    std::thread::sleep(Duration::from_millis(750));
    for intent in &intents {
        assert!(
            intent.exists(),
            "pending creation disappeared before forget"
        );
    }
    assert_eq!(api.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    let output = pod_command(&repo, &daemon)
        .args(["delete", "--forget", "old-k8s"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !intents[0].exists(),
        "forgotten creation remains actionable"
    );
    assert!(db::get_pod(&conn, repo.path(), "old-k8s")
        .unwrap()
        .is_none());
    for (repository, name, intent) in [
        (&repo, "keep-k8s", &intents[1]),
        (&other_repo, "old-k8s", &intents[2]),
    ] {
        assert!(intent.exists(), "forget removed another pod's creation");
        assert!(db::get_pod(&conn, repository.path(), name)
            .unwrap()
            .is_some());
        // Leave no tracked hosts for startup restoration to contact.
        let output = pod_command(repository, &daemon)
            .args(["delete", "--forget", name])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!intent.exists());
    }

    daemon.kill();
    drop(daemon);
    let daemon = TestDaemon::start_with_env(&home, &[("KUBECONFIG", kubeconfig.to_str().unwrap())]);
    let output = pod_command(&repo, &daemon).arg("list").output().unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("old-k8s"));
    std::thread::sleep(Duration::from_millis(750));
    assert_eq!(api.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn delete_forget_unmerged_requires_force() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let daemon = TestDaemon::start(&home);
    record_disconnected_pod(&repo, &home, "unmerged", &retired_cluster());
    let git = Repository::open(repo.path()).unwrap();
    let head = git.head().unwrap().peel_to_commit().unwrap();
    let signature = git.signature().unwrap();
    git.commit(
        Some("refs/rumpelpod/unmerged"),
        &signature,
        &signature,
        "Work retained from the lost pod",
        &head.tree().unwrap(),
        &[&head],
    )
    .unwrap();

    let output = pod_command(&repo, &daemon)
        .args(["delete", "--forget", "unmerged"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("unmerged commits") && stderr.contains("--force"),
        "{stderr}"
    );
    let conn = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    assert!(db::get_pod(&conn, repo.path(), "unmerged")
        .unwrap()
        .is_some());
    assert!(git.find_reference("refs/rumpelpod/unmerged").is_ok());

    let output = pod_command(&repo, &daemon)
        .args(["delete", "--forget", "--force", "unmerged"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "forced forget failed: {stderr}");
    assert!(db::get_pod(&conn, repo.path(), "unmerged")
        .unwrap()
        .is_none());
    assert_eq!(
        git.find_reference("refs/rumpelpod/unmerged")
            .err()
            .expect("tracking ref remains")
            .code(),
        git2::ErrorCode::NotFound
    );
}

#[test]
fn delete_forget_leaves_running_container() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            return;
        }
    }
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let mut daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    let output = pod_command(&repo, &daemon)
        .args(["enter", "--create", "keep-running", "--", "true"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let repo_path = repo.path().display();
    let output = Command::new("docker")
        .args([
            "ps",
            "-q",
            "--filter",
            &format!("label=dev.rumpelpod.repo_path={repo_path}"),
            "--filter",
            "label=dev.rumpelpod.name=keep-running",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let id = String::from_utf8(output.stdout).unwrap().trim().to_string();
    assert!(!id.is_empty());

    let output = pod_command(&repo, &daemon)
        .args(["delete", "--forget", "keep-running"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    daemon.kill();
    drop(daemon);
    let daemon = TestDaemon::start(&home);
    let listed = pod_command(&repo, &daemon).arg("list").output().unwrap();
    let inspected = Command::new("docker")
        .args(["inspect", "--format", "{{.State.Running}}", &id])
        .output()
        .unwrap();
    // The daemon no longer owns this container, so clean it up explicitly.
    let removed = Command::new("docker")
        .args(["rm", "-f", &id])
        .output()
        .unwrap();
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(inspected.status.success());
    assert_eq!(String::from_utf8_lossy(&inspected.stdout).trim(), "true");
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    assert!(!String::from_utf8_lossy(&listed.stdout).contains("keep-running"));
}

#[test]
fn delete_forget_conflicts_with_wait() {
    let output = Command::new("rumpel")
        .args(["delete", "--forget", "--wait", "old-pod"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("cannot be used with") && stderr.contains("--wait"),
        "{stderr}"
    );
}

#[test]
fn delete_smoke_test() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // First create a pod by entering it
    let output = pod_command(&repo, &daemon)
        .args(["enter", "--create", "test-delete", "--", "echo", "created"])
        .output()
        .expect("Failed to run rumpel enter command");

    assert!(
        output.status.success(),
        "rumpel enter failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Now delete the pod
    let output = pod_command(&repo, &daemon)
        .args(["delete", "--wait", "test-delete"])
        .output()
        .expect("Failed to run rumpel delete command");

    assert!(
        output.status.success(),
        "rumpel delete failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn delete_removes_anonymous_volumes_and_preserves_named() {
    let engine = match executor_mode() {
        ExecutorMode::Docker => "docker",
        ExecutorMode::Podman => "podman",
        ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            return;
        }
    };
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    let repo_id = repo.path().file_name().unwrap().to_str().unwrap();
    let named_volume = format!("delete-named-{repo_id}");
    write_test_devcontainer(
        &repo,
        &formatdoc! {r#"
            RUN mkdir /image-volume /named-volume \
                && chown {TEST_USER}:{TEST_USER} /image-volume /named-volume
            VOLUME ["/image-volume", "/named-volume"]
        "#},
        &formatdoc! {r#"
            ,"mounts": [
                {{"type": "volume", "target": "/mount-volume"}},
                {{"type": "volume", "source": "{named_volume}", "target": "/named-volume"}}
            ]
        "#},
    );
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "delete-volumes",
            "--",
            "sh",
            "-c",
            indoc! {"
                echo image > /image-volume/sentinel &&
                echo mount > /mount-volume/sentinel &&
                echo named > /named-volume/sentinel
            "},
        ])
        .success()
        .expect("write data into all three volumes");
    let repo_path = repo.path().display();
    let containers = Command::new(engine)
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label=dev.rumpelpod.repo_path={repo_path}"),
            "--filter",
            "label=dev.rumpelpod.name=delete-volumes",
        ])
        .success()
        .expect("find pod container");
    let containers = String::from_utf8(containers).unwrap();
    assert_eq!(containers.lines().count(), 1, "expected one pod container");
    let mounts = Command::new(engine)
        .args(["inspect", "--format", "{{json .Mounts}}", containers.trim()])
        .success()
        .expect("inspect container mounts");
    let mounts: Vec<Value> = serde_json::from_slice(&mounts).unwrap();
    let anonymous_volumes: Vec<String> = ["/image-volume", "/mount-volume"]
        .iter()
        .map(|target| {
            let mount = mounts
                .iter()
                .find(|mount| mount["Destination"] == *target)
                .expect("anonymous volume is mounted");
            assert_eq!(mount["Type"], "volume");
            let name = mount["Name"].as_str().expect("volume has a name");
            assert!(!name.is_empty());
            name.to_string()
        })
        .collect();
    let named_mount = mounts
        .iter()
        .find(|mount| mount["Destination"] == "/named-volume")
        .expect("named volume overrides the image volume");
    assert_eq!(named_mount["Name"], named_volume);

    pod_command(&repo, &daemon)
        .args(["delete", "--wait", "delete-volumes"])
        .success()
        .expect("delete pod and its anonymous volumes");

    let remaining = Command::new(engine)
        .args(["volume", "ls", "--quiet"])
        .success()
        .expect("list remaining volumes");
    let remaining = String::from_utf8(remaining).unwrap();
    for volume in anonymous_volumes {
        assert!(
            !remaining.lines().any(|name| name == volume),
            "anonymous volume survived pod deletion: {volume}"
        );
    }
    // Naming storage opts into persistence even when the engine creates
    // it implicitly and the image also declares a volume at that path.
    assert!(
        remaining.lines().any(|name| name == named_volume),
        "named volume must survive pod deletion"
    );
    Command::new(engine)
        .args(["volume", "rm", &named_volume])
        .success()
        .expect("clean up the retained named volume");
}

#[test]
fn delete_unknown_pod_fails() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    let output = pod_command(&repo, &daemon)
        .args(["delete", "nonexistent"])
        .output()
        .expect("Failed to run rumpel delete command");

    assert!(
        !output.status.success(),
        "rumpel delete of unknown pod should fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not found"),
        "Expected 'not found' in stderr: {}",
        stderr
    );
}

/// Helper: create a pod and make a commit inside it so it becomes "ahead 1".
fn create_ahead_pod(repo: &TestRepo, daemon: &TestDaemon, name: &str) {
    let output = pod_command(repo, daemon)
        .args(["enter", "--create", name, "--", "touch", "newfile"])
        .output()
        .expect("Failed to touch file");
    assert!(output.status.success(), "touch failed");

    let output = pod_command(repo, daemon)
        .args(["enter", "--create", name, "--", "git", "add", "newfile"])
        .output()
        .expect("Failed to git add");
    assert!(output.status.success(), "git add failed");

    let output = pod_command(repo, daemon)
        .args([
            "enter",
            "--create",
            name,
            "--",
            "git",
            "commit",
            "--no-verify",
            "-m",
            "new file",
        ])
        .output()
        .expect("Failed to git commit");
    assert!(output.status.success(), "git commit failed");
}

#[test]
fn delete_unmerged_pod_fails_without_tty() {
    // In non-tty mode (piped output), deleting an unmerged pod should fail
    // with a helpful error message.
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    create_ahead_pod(&repo, &daemon, "unmerged");

    // pod_command pipes stdout/stderr, so this is non-tty
    let output = pod_command(&repo, &daemon)
        .args(["delete", "unmerged"])
        .output()
        .expect("Failed to run rumpel delete command");

    assert!(
        !output.status.success(),
        "delete of unmerged pod should fail without --force"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unmerged commits") && stderr.contains("--force"),
        "Expected 'unmerged commits' and '--force' hint in stderr: {}",
        stderr
    );
}

#[test]
fn delete_unmerged_pod_succeeds_with_force() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    create_ahead_pod(&repo, &daemon, "force-del");

    let output = pod_command(&repo, &daemon)
        .args(["delete", "--wait", "--force", "force-del"])
        .output()
        .expect("Failed to run rumpel delete command");

    assert!(
        output.status.success(),
        "delete with --force should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify pod is gone
    let output = pod_command(&repo, &daemon)
        .arg("list")
        .output()
        .expect("Failed to list");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("force-del"),
        "pod should be gone after forced delete: {}",
        stdout
    );
}

#[test]
fn delete_then_recreate_same_name() {
    // After deleting a pod, we should be able to create a new one with the same name.
    // This verifies that all resources (container, network) are properly cleaned up.
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // Create pod
    let output = pod_command(&repo, &daemon)
        .args(["enter", "--create", "recyclable", "--", "echo", "first"])
        .output()
        .expect("Failed to run rumpel enter command");
    assert!(
        output.status.success(),
        "first rumpel enter failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Delete pod (--wait so the container is fully gone before re-entering)
    let output = pod_command(&repo, &daemon)
        .args(["delete", "--wait", "recyclable"])
        .output()
        .expect("Failed to run rumpel delete command");
    assert!(
        output.status.success(),
        "rumpel delete failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Create pod with the same name again
    let output = pod_command(&repo, &daemon)
        .args(["enter", "--create", "recyclable", "--", "echo", "second"])
        .output()
        .expect("Failed to run rumpel enter command");
    assert!(
        output.status.success(),
        "second rumpel enter failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn delete_multiple_pods() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // Create three pods
    for name in ["multi-a", "multi-b", "multi-c"] {
        let output = pod_command(&repo, &daemon)
            .args(["enter", "--create", name, "--", "true"])
            .output()
            .expect("Failed to run rumpel enter");
        assert!(
            output.status.success(),
            "creating pod '{}' failed: {}",
            name,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Delete all three in one command
    let output = pod_command(&repo, &daemon)
        .args(["delete", "--wait", "multi-a", "multi-b", "multi-c"])
        .output()
        .expect("Failed to run rumpel delete");
    assert!(
        output.status.success(),
        "multi-delete failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify all are gone
    let output = pod_command(&repo, &daemon)
        .arg("list")
        .output()
        .expect("Failed to list");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for name in ["multi-a", "multi-b", "multi-c"] {
        assert!(
            !stdout.contains(name),
            "pod '{}' should be gone after multi-delete: {}",
            name,
            stdout
        );
    }
}

#[test]
fn delete_multiple_continues_past_missing() {
    // When one pod in a multi-delete does not exist, the others should
    // still be deleted and the command should report the failure.
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // Create two pods, leave a gap for a nonexistent one
    for name in ["surv-a", "surv-c"] {
        let output = pod_command(&repo, &daemon)
            .args(["enter", "--create", name, "--", "true"])
            .output()
            .expect("Failed to run rumpel enter");
        assert!(output.status.success());
    }

    // Delete with a nonexistent pod in the middle
    let output = pod_command(&repo, &daemon)
        .args(["delete", "--wait", "surv-a", "no-such-pod", "surv-c"])
        .output()
        .expect("Failed to run rumpel delete");

    // Command should fail overall because one pod was missing
    assert!(
        !output.status.success(),
        "should fail when a pod is missing"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not found"),
        "should mention the missing pod: {}",
        stderr
    );
    assert!(
        stderr.contains("1 pod(s) could not be deleted"),
        "should report failure count: {}",
        stderr
    );

    // The other two should still have been deleted
    let output = pod_command(&repo, &daemon)
        .arg("list")
        .output()
        .expect("Failed to list");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("surv-a") && !stdout.contains("surv-c"),
        "existing pods should be deleted despite the missing one: {}",
        stdout
    );
}

#[test]
fn delete_multiple_skips_unmerged_without_tty() {
    // In non-tty mode, unmerged pods are skipped with an error but
    // the remaining pods are still deleted.
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // Create a clean pod and an ahead pod
    let output = pod_command(&repo, &daemon)
        .args(["enter", "--create", "clean-pod", "--", "true"])
        .output()
        .expect("Failed to run rumpel enter");
    assert!(output.status.success());

    create_ahead_pod(&repo, &daemon, "ahead-pod");

    // Try to delete both (non-tty, no --force)
    let output = pod_command(&repo, &daemon)
        .args(["delete", "--wait", "clean-pod", "ahead-pod"])
        .output()
        .expect("Failed to run rumpel delete");

    // Should fail overall because the ahead pod could not be deleted
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unmerged commits"),
        "should warn about unmerged pod: {}",
        stderr
    );

    // The clean pod should be deleted, the ahead pod should remain
    let output = pod_command(&repo, &daemon)
        .arg("list")
        .output()
        .expect("Failed to list");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("clean-pod"),
        "clean pod should be deleted: {}",
        stdout
    );
    assert!(
        stdout.contains("ahead-pod"),
        "ahead pod should remain: {}",
        stdout
    );
}

#[test]
fn ssh_remote_pod_delete() {
    if !matches!(
        crate::executor::executor_mode(),
        crate::executor::ExecutorMode::Docker
    ) {
        crate::executor::skip_test();
        return;
    }
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::ssh(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();

    // Create a pod on the remote
    let pod_name = "delete-test-remote";
    let output = pod_command(&repo, &daemon)
        .args(["enter", "--create", pod_name, "--", "true"])
        .output()
        .expect("rumpel enter failed to execute");
    assert!(
        output.status.success(),
        "rumpel enter failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify it exists in list
    let output = pod_command(&repo, &daemon)
        .arg("list")
        .output()
        .expect("rumpel list failed to execute");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(pod_name),
        "pod should exist before delete"
    );

    // Delete the pod (--wait so it's fully gone before checking list)
    let output = pod_command(&repo, &daemon)
        .args(["delete", "--wait", pod_name])
        .output()
        .expect("rumpel delete failed to execute");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "rumpel delete failed: stdout={}, stderr={}",
        stdout,
        stderr
    );

    // Verify it is gone from list
    let output = pod_command(&repo, &daemon)
        .arg("list")
        .output()
        .expect("rumpel list failed to execute");

    let stdout_list = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout_list.contains(pod_name),
        "pod should not exist after delete in list output: {}",
        stdout_list
    );
}

#[test]
fn delete_cleanup_failure_retains_identity_until_explicit_retry() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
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
    let b_daemon = TestDaemon::start(&b_home);
    write_test_devcontainer(&a, "", "");
    write_test_devcontainer(&b, "", "");
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&json!({
            "repoName": a.path().file_name().unwrap().to_str().unwrap()
        }))
        .unwrap(),
    )
    .unwrap();
    pod_command(&a, &a_daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    let conn = db::open_db(&a_home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let original = db::get_pod(&conn, a.path(), "test").unwrap().unwrap();
    let ownership = rumpelpod::pod_metadata::lock_owned_refs(
        a.path(),
        "test",
        &rumpelpod::pod_metadata::instance_id(&original.token),
    )
    .unwrap();
    let mut delete = TestProcess::spawn(pod_command(&a, &a_daemon).args(["delete", "test"]));
    delete.success(
        Duration::from_secs(10),
        "background deletion did not return",
    );
    // Waiting for a retry also waits for the first attempt to release its
    // lifecycle lease. The failed cleanup must still have a binding to retry.
    let mut retry =
        TestProcess::spawn(pod_command(&a, &a_daemon).args(["delete", "--wait", "test"]));
    let error = retry.failure(
        Duration::from_secs(10),
        "busy cleanup must fail without a retry loop",
    );
    assert!(error.contains("refs are busy"), "{error}");
    assert_eq!(
        db::get_pod(&conn, a.path(), "test")
            .unwrap()
            .unwrap()
            .status,
        PodStatus::Deleting
    );
    assert!(!Command::new("docker")
        .args(["inspect", &original.container_id])
        .output()
        .unwrap()
        .status
        .success());
    drop(ownership);

    // Another checkout can reuse the name after backend deletion. Discovery
    // must retain our old deletion intent, not turn a retry into deletion of B.
    pod_command(&b, &b_daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "touch",
            "/tmp/replacement",
        ])
        .success()
        .unwrap();
    let b_conn = db::open_db(&b_home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let replacement = db::get_pod(&b_conn, b.path(), "test").unwrap().unwrap();
    let listed = pod_command(&a, &a_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    assert!(String::from_utf8(listed).unwrap().contains("deleting"));
    let retained = db::get_pod(&conn, a.path(), "test").unwrap().unwrap();
    assert_eq!(retained.token, original.token);
    assert_eq!(retained.container_id, original.container_id);
    let client = DaemonClient::new_unix(&a_daemon.socket_path);
    let cached = client
        .list_pods(a.path().to_path_buf(), PodListMode::Offline, false)
        .unwrap();
    assert_ne!(
        cached[0].container_id.as_deref(),
        Some(replacement.container_id.as_str())
    );
    pod_command(&a, &a_daemon)
        .args(["delete", "--wait", "test"])
        .success()
        .unwrap();
    assert!(db::get_pod(&conn, a.path(), "test").unwrap().is_none());
    assert!(Repository::open(a.path())
        .unwrap()
        .find_reference("refs/rumpelpod/test")
        .is_err());
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "test", "-f", "/tmp/replacement"])
        .success()
        .unwrap();
}

#[test]
fn delete_forget_reports_cleanup_leftovers_and_forgets_anyway() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            return;
        }
    }
    let repo = TestRepo::new();
    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    let conn = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let record = db::get_pod(&conn, repo.path(), "test").unwrap().unwrap();
    let ownership = rumpelpod::pod_metadata::lock_owned_refs(
        repo.path(),
        "test",
        &rumpelpod::pod_metadata::instance_id(&record.token),
    )
    .unwrap();
    let output = pod_command(&repo, &daemon)
        .args(["delete", "--forget", "--force", "test"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("refs are busy"), "{stderr}");
    assert!(stderr.contains("Local Git refs and ownership"), "{stderr}");
    assert!(
        stderr.contains("Remote resources") && stderr.contains("not removed"),
        "{stderr}"
    );
    assert!(db::get_pod(&conn, repo.path(), "test").unwrap().is_none());
    assert!(Repository::open(repo.path())
        .unwrap()
        .find_reference("refs/rumpelpod/test")
        .is_ok());
    drop(ownership);
    let running = Command::new("docker")
        .args([
            "inspect",
            "--format",
            "{{.State.Running}}",
            &record.container_id,
        ])
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(running).unwrap().trim(), "true");
    Command::new("docker")
        .args(["rm", "-f", &record.container_id])
        .success()
        .unwrap();
}

#[test]
fn delete_backend_timeout_keeps_intent_and_allows_forget() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            return;
        }
    }
    let repo = TestRepo::new();
    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let docker = home.bin_dir().join("docker");
    let real_docker = fs::canonicalize(&docker).unwrap();
    let blocked = home.path().join("block-delete");
    fs::remove_file(&docker).unwrap();
    fs::write(
        &docker,
        formatdoc! {r#"
        #!/bin/sh
        case " $* " in
            *" rm -f -v "*)
                if test -e '{blocked}'; then exec sleep 600; fi
                ;;
        esac
        exec '{real_docker}' "$@"
    "#, blocked=blocked.display(), real_docker=real_docker.display()},
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let mut daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    let conn = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let record = db::get_pod(&conn, repo.path(), "test").unwrap().unwrap();
    daemon.kill();
    let daemon = TestDaemon::start_with_env(&home, &[("RUMPELPOD_CONTROL_TIMEOUT_MS", "2000")]);
    fs::write(&blocked, "").unwrap();
    let mut delete =
        TestProcess::spawn(pod_command(&repo, &daemon).args(["delete", "--wait", "test"]));
    let error = delete.failure(Duration::from_secs(10), "backend deletion did not time out");
    assert!(error.contains("removing pod backend timed out"), "{error}");
    assert_eq!(
        db::get_pod(&conn, repo.path(), "test")
            .unwrap()
            .unwrap()
            .status,
        PodStatus::Deleting
    );
    let mut forget =
        TestProcess::spawn(pod_command(&repo, &daemon).args(["delete", "--forget", "test"]));
    let output = forget.success(
        Duration::from_secs(5),
        "timed-out deletion retained its lifecycle lease",
    );
    assert!(
        output.contains("Remote resources") && output.contains("not removed"),
        "{output}"
    );
    assert!(db::get_pod(&conn, repo.path(), "test").unwrap().is_none());
    Command::new("docker")
        .args(["inspect", &record.container_id])
        .success()
        .unwrap();
    Command::new("docker")
        .args(["rm", "-f", &record.container_id])
        .success()
        .unwrap();
}

#[test]
fn delete_ref_cleanup_skips_user_hooks_and_preserves_other_refs() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let daemon = TestDaemon::start(&home);
    record_disconnected_pod(&repo, &home, "test", &retired_cluster());
    let git = Repository::open(repo.path()).unwrap();
    let head = git.head().unwrap().target().unwrap();
    let removed = [
        "refs/rumpelpod/test",
        "refs/rumpelpod/main@test",
        "refs/rumpelpod/topic/nested@test",
        "refs/rumpelpod/symbolic@test",
    ];
    let retained = [
        "refs/rumpelpod/other",
        "refs/rumpelpod/topic@test-other",
        "refs/heads/not-a-pod@test",
        "refs/tags/saved@test",
    ];
    for name in removed.iter().chain(&retained) {
        git.reference(name, head, false, "cached pod branch")
            .unwrap();
    }
    git.reference_symbolic(
        "refs/rumpelpod/symbolic@test",
        "refs/heads/not-a-pod@test",
        true,
        "cached symbolic ref",
    )
    .unwrap();
    Command::new("git")
        .args(["pack-refs", "--all"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let hooks = repo.path().join("user-hooks");
    fs::create_dir(&hooks).unwrap();
    git.config()
        .unwrap()
        .set_str("core.hooksPath", hooks.to_str().unwrap())
        .unwrap();
    let marker = home.path().join("hook-ran");
    let hook = hooks.join("reference-transaction");
    // A hook could reenter deletion and wait on its caller's lifecycle lease.
    // Make any invocation visible and fatal without hanging the test itself.
    let script = formatdoc! {r#"
        #!/bin/sh
        echo invoked > '{marker}'
        exit 97
    "#, marker=marker.display()};
    fs::write(&hook, &script).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let mut forget =
        TestProcess::spawn(pod_command(&repo, &daemon).args(["delete", "--forget", "test"]));
    let output = forget.success(
        Duration::from_secs(5),
        "internal ref cleanup invoked a user hook",
    );
    assert!(!output.contains("Local Git refs"), "{output}");
    assert!(!marker.exists());
    assert_eq!(fs::read_to_string(&hook).unwrap(), script);
    for name in removed {
        assert_eq!(
            git.find_reference(name)
                .err()
                .expect("managed ref remains")
                .code(),
            git2::ErrorCode::NotFound
        );
    }
    for name in retained {
        assert_eq!(git.find_reference(name).unwrap().target(), Some(head));
    }
    assert_eq!(git.head().unwrap().target(), Some(head));
}

#[test]
fn delete_submodule_discovery_failure_keeps_cleanup_retryable() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            skip_test();
            return;
        }
    }
    let repo = TestRepo::new();
    let child = TestRepo::new();
    Command::new("git")
        .args(["-c", "protocol.file.allow=always", "submodule", "add"])
        .arg(child.path())
        .arg("child")
        .current_dir(repo.path())
        .success()
        .unwrap();
    Command::new("git")
        .args(["commit", "--no-verify", "-m", "Add submodule"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    let conn = db::open_db(&home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let record = db::get_pod(&conn, repo.path(), "test").unwrap().unwrap();
    let instance = rumpelpod::pod_metadata::instance_id(&record.token);
    let root = Repository::open(repo.path()).unwrap();
    let submodule = Repository::open(repo.path().join("child")).unwrap();
    let reference = "refs/rumpelpod/test";
    let root_tip = root.find_reference(reference).unwrap().target();
    let child_tip = submodule.find_reference(reference).unwrap().target();
    let modules_path = repo.path().join(".gitmodules");
    let modules = fs::read(&modules_path).unwrap();
    fs::write(&modules_path, "[malformed\n").unwrap();
    let mut delete =
        TestProcess::spawn(pod_command(&repo, &daemon).args(["delete", "--wait", "test"]));
    let error = delete.failure(
        Duration::from_secs(15),
        "submodule discovery failure was ignored",
    );
    assert!(error.contains("listing initialized submodules"), "{error}");
    assert_eq!(
        db::get_pod(&conn, repo.path(), "test")
            .unwrap()
            .unwrap()
            .status,
        PodStatus::Deleting
    );
    assert!(!Command::new("docker")
        .args(["inspect", &record.container_id])
        .output()
        .unwrap()
        .status
        .success());
    assert!(rumpelpod::pod_metadata::owns_refs(repo.path(), "test", &instance).unwrap());
    assert_eq!(root.find_reference(reference).unwrap().target(), root_tip);
    assert_eq!(
        submodule.find_reference(reference).unwrap().target(),
        child_tip
    );
    fs::write(modules_path, modules).unwrap();
    pod_command(&repo, &daemon)
        .args(["delete", "--wait", "test"])
        .success()
        .unwrap();
    assert!(db::get_pod(&conn, repo.path(), "test").unwrap().is_none());
    assert!(!rumpelpod::pod_metadata::owns_refs(repo.path(), "test", &instance).unwrap());
    assert_eq!(
        root.find_reference(reference)
            .err()
            .expect("managed ref remains")
            .code(),
        git2::ErrorCode::NotFound
    );
    assert_eq!(
        submodule
            .find_reference(reference)
            .err()
            .expect("managed ref remains")
            .code(),
        git2::ErrorCode::NotFound
    );
}
