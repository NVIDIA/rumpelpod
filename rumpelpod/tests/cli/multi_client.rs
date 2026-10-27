// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant};

use indoc::formatdoc;
use rumpelpod::daemon::protocol::{ClientContext, ConnectPodRequest, Daemon, DaemonClient};
use rumpelpod::CommandExt;

use crate::common::{
    pod_command, wait_for_pid, write_test_devcontainer, TestDaemon, TestHome, TestProcess, TestRepo,
};
use crate::executor::{executor_mode, executor_supports_stop, ExecutorMode, ExecutorResources};

#[test]
fn multi_client_hostname_default_keeps_registered_name() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            crate::executor::skip_test();
            return;
        }
    }
    let repo = TestRepo::new();
    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let mut daemon = TestDaemon::start(&home);
    write_test_devcontainer(&repo, "", "");
    let hostname = nix::unistd::gethostname().unwrap().into_string().unwrap();
    let hostname = hostname.split('.').next().unwrap();
    let original = format!("{hostname}-original");
    // The override supplies the previous machine name without changing the
    // test host's hostname underneath other tests.
    fs::write(
        repo.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({"clientName": original})).unwrap(),
    )
    .unwrap();
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    pod_command(&repo, &daemon)
        .args(["stop", "--wait", "test"])
        .success()
        .unwrap();
    fs::write(repo.path().join(".rumpelpod.json"), "{}").unwrap();
    daemon.kill();
    let daemon = TestDaemon::start(&home);
    pod_command(&repo, &daemon)
        .args(["enter", "test", "--", "git", "fetch", "host"])
        .success()
        .unwrap();
    let remotes = pod_command(&repo, &daemon)
        .args(["enter", "test", "--", "git", "remote"])
        .success()
        .unwrap();
    let remotes = String::from_utf8(remotes).unwrap();
    assert!(remotes.lines().any(|r| r == format!("host@{original}")));
    assert!(!remotes.lines().any(|r| r == format!("host@{hostname}")));
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            "same client",
        ])
        .success()
        .unwrap();
    let commit = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(commit).unwrap().trim(), "same client");
    pod_command(&repo, &daemon)
        .args(["stop", "--wait", "test"])
        .success()
        .unwrap();
    fs::write(
        repo.path().join(".rumpelpod.json"),
        r#"{"clientName":"explicitly-different"}"#,
    )
    .unwrap();
    let rejected = pod_command(&repo, &daemon)
        .args(["enter", "test", "--", "true"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(error.contains(&format!("This checkout is registered as '{original}'. Set clientName to '{original}' to reconnect.")), "{error}");
    fs::write(repo.path().join(".rumpelpod.json"), "{}").unwrap();
    pod_command(&repo, &daemon)
        .args(["enter", "test", "--", "git", "fetch", "host"])
        .success()
        .unwrap();
}

#[test]
fn multi_client_same_hostname_requires_distinct_client_name() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            crate::executor::skip_test();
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
    let namespace = a.path().file_name().unwrap().to_str().unwrap();
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({"repoName": namespace})).unwrap(),
    )
    .unwrap();
    pod_command(&a, &a_daemon)
        .args(["enter", "--create", "test", "--", "touch", "/tmp/original"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let rejected = pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let hostname = nix::unistd::gethostname().unwrap().into_string().unwrap();
    let hostname = hostname.split('.').next().unwrap();
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(error.contains(&format!("Client name '{hostname}' is already in use by another checkout. Set a different clientName in .rumpelpod.json.")), "{error}");
    pod_command(&a, &a_daemon)
        .args(["enter", "test", "--", "test", "-f", "/tmp/original"])
        .success()
        .unwrap();
    let second = format!("{hostname}-second");
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({"repoName": namespace, "clientName": second}))
            .unwrap(),
    )
    .unwrap();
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
            "both clients",
        ])
        .success()
        .unwrap();
    for repo in [&a, &b] {
        let commit = Command::new("git")
            .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
            .current_dir(repo.path())
            .success()
            .unwrap();
        assert_eq!(String::from_utf8(commit).unwrap().trim(), "both clients");
    }
    let remotes = pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "remote"])
        .success()
        .unwrap();
    let remotes = String::from_utf8(remotes).unwrap();
    assert!(remotes.lines().any(|r| r == format!("host@{hostname}")));
    assert!(remotes.lines().any(|r| r == format!("host@{second}")));
}

#[test]
fn multi_client_default_namespace_and_same_daemon_bindings() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            crate::executor::skip_test();
            return;
        }
    }
    let a = TestRepo::new();
    let second_parent = tempfile::tempdir().unwrap();
    let b = second_parent.path().join(a.path().file_name().unwrap());
    Command::new("git")
        .args(["clone", "--no-hardlinks"])
        .arg(a.path())
        .arg(&b)
        .success()
        .unwrap();
    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&a, "", "");
    fs::write(
        a.path().join(".rumpelpod.json"),
        r#"{"clientName":"laptop"}"#,
    )
    .unwrap();
    fs::write(
        b.join(".rumpelpod.json"),
        r#"{"clientName":"desktop","host":"ssh://unavailable.invalid"}"#,
    )
    .unwrap();
    pod_command(&a, &daemon)
        .args(["enter", "--create", "test", "--", "touch", "/tmp/original"])
        .success()
        .unwrap();
    pod_command(&a, &daemon)
        .current_dir(&b)
        .args(["list", "--sync", "--host", "localhost"])
        .success()
        .unwrap();
    pod_command(&a, &daemon)
        .current_dir(&b)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            "same daemon",
        ])
        .success()
        .unwrap();
    for repo in [a.path(), b.as_path()] {
        let output = Command::new("git")
            .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
            .current_dir(repo)
            .success()
            .unwrap();
        assert_eq!(String::from_utf8(output).unwrap().trim(), "same daemon");
    }
    fs::write(
        b.join(".rumpelpod.json"),
        r#"{"repoName":"different-namespace","clientName":"desktop"}"#,
    )
    .unwrap();
    for args in [
        vec!["enter", "test", "--", "true"],
        vec!["connect", "test", "--make-primary"],
        vec!["stop", "--wait", "test"],
        vec!["delete", "--force", "--wait", "test"],
        vec!["recreate", "test"],
    ] {
        let output = pod_command(&a, &daemon)
            .current_dir(&b)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("namespace"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    pod_command(&a, &daemon)
        .args(["enter", "test", "--", "test", "-f", "/tmp/original"])
        .success()
        .unwrap();
}

#[test]
fn multi_client_initialization_fences_attach_and_warm_commands_skip_discovery() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            crate::executor::skip_test();
            return;
        }
    }
    let a = TestRepo::new();
    let b = TestRepo::new();
    let a_home = TestHome::new();
    let b_home = TestHome::new();
    let _executor = ExecutorResources::setup(&a_home);
    b_home.link_local_bin("docker");
    let docker = a_home.bin_dir().join("docker");
    let real_docker = fs::canonicalize(&docker).unwrap();
    let blocked = a_home.path().join("server-start-blocked");
    let release = a_home.path().join("release-server");
    fs::remove_file(&docker).unwrap();
    fs::write(
        &docker,
        formatdoc! {r#"
        #!/bin/sh
        case " $* " in
            *" container-serve "*)
                echo $$ > '{blocked}'
                while [ ! -f '{release}' ]; do sleep 0.05; done
                ;;
        esac
        exec '{real_docker}' "$@"
    "#, blocked=blocked.display(), release=release.display(), real_docker=real_docker.display()},
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let a_daemon = TestDaemon::start(&a_home);
    let b_daemon = TestDaemon::start(&b_home);
    write_test_devcontainer(&a, "", "");
    let namespace = a.path().file_name().unwrap().to_str().unwrap();
    for (repo, client) in [(&a, "laptop"), (&b, "desktop")] {
        fs::write(
            repo.path().join(".rumpelpod.json"),
            serde_json::to_vec(&serde_json::json!({"repoName": namespace, "clientName": client}))
                .unwrap(),
        )
        .unwrap();
    }
    let mut creation = TestProcess::spawn(
        pod_command(&a, &a_daemon).args(["enter", "--create", "test", "--", "true"]),
    );
    wait_for_pid(&blocked);
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let early = pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .output()
        .unwrap();
    assert!(!early.status.success());
    assert!(String::from_utf8_lossy(&early.stderr).contains("initializing"));
    fs::write(&release, "").unwrap();
    creation.success(Duration::from_secs(30), "creator completes its own setup");
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .success()
        .unwrap();
    let client = DaemonClient::new_unix(&b_daemon.socket_path);
    let deadline = Instant::now() + Duration::from_secs(10);
    while client
        .prepared_pod_connection(ConnectPodRequest {
            pod_name: "test".into(),
            repo_path: b.path().to_path_buf(),
            client_context: ClientContext::default(),
        })
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let docker = b_home.bin_dir().join("docker");
    let calls = b_home.path().join("discovery-calls");
    fs::remove_file(&docker).unwrap();
    fs::write(
        &docker,
        formatdoc! {r#"
        #!/bin/sh
        case " $* " in
            *" inspect "*|*" container ls "*|*" cp "*) echo discovery >> '{calls}' ;;
        esac
        exec '{real_docker}' "$@"
    "#, calls=calls.display(), real_docker=real_docker.display()},
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..3 {
        pod_command(&b, &b_daemon)
            .args(["enter", "test", "--", "true"])
            .success()
            .unwrap();
        pod_command(&b, &b_daemon)
            .args(["exec", "test", "--", "true"])
            .success()
            .unwrap();
        pod_command(&b, &b_daemon).arg("list").success().unwrap();
    }
    assert!(
        !calls.exists(),
        "prepared commands unexpectedly queried the engine"
    );
}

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
    let mut a_daemon = TestDaemon::start(&a_home);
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
    let metadata = pod_command(&b, &b_daemon)
        .args(["inspect", "test", "--config"])
        .success()
        .unwrap();
    let metadata: serde_json::Value = serde_json::from_slice(&metadata).unwrap();
    assert_eq!(
        metadata["raw_devcontainer"],
        fs::read_to_string(a.path().join(".devcontainer/devcontainer.json")).unwrap()
    );
    assert!(metadata.get("token").is_none());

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
    pod_command(&a, &a_daemon)
        .args(["connect", "test", "--make-primary"])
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
        .args(["connect", "test", "--make-primary"])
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
            "rev-parse",
            "host/feature/topic",
        ])
        .success()
        .unwrap();
    assert_eq!(alias, expected);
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
    a_daemon.kill();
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
            "creator offline",
        ])
        .success()
        .unwrap();
    let commit = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(b.path())
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(commit).unwrap().trim(), "creator offline");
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
