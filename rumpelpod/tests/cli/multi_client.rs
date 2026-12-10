// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant};

use indoc::{formatdoc, indoc};
use rumpelpod::daemon::protocol::{
    ClientContext, ConnectPodRequest, Daemon, DaemonClient, PodListMode,
};
use rumpelpod::CommandExt;

use crate::common::{
    pod_command, wait_for_pid, write_test_devcontainer, TestDaemon, TestHome, TestProcess, TestRepo,
};
use crate::executor::{executor_mode, executor_supports_stop, ExecutorMode, ExecutorResources};

#[test]
fn host_discovery_waits_on_connect_and_serves_cache_during_refresh() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            crate::executor::skip_test();
            return;
        }
    }
    let owner = TestRepo::new();
    let reader = TestRepo::new();
    let owner_home = TestHome::new();
    let reader_home = TestHome::new();
    let _executor = ExecutorResources::setup(&owner_home);
    reader_home.link_local_bins(&["docker", "sleep"]);
    let docker = reader_home.bin_dir().join("docker");
    let real_docker = fs::canonicalize(&docker).unwrap();
    let scans = reader_home.path().join("scans");
    let copies = reader_home.path().join("copies");
    let release = reader_home.path().join("release");
    let hold_copy = reader_home.path().join("hold-copy");
    let copying = reader_home.path().join("copying");
    let hold_reply = reader_home.path().join("hold-list-reply");
    let listed = reader_home.path().join("listing-captured");
    let saved = reader_home.path().join("saved-listing");
    fs::remove_file(&docker).unwrap();
    fs::write(
        &docker,
        formatdoc! {r#"
            #!/bin/sh
            set -eu
            case " $* " in
                *" container ls "*)
                    echo scan >> '{scans}'
                    while [ ! -f '{release}' ]; do sleep 0.05; done
                    if [ -f '{hold_reply}' ]; then
                        '{real_docker}' "$@" > '{saved}'
                        echo $$ > '{listed}'
                        while [ -f '{hold_reply}' ]; do sleep 0.05; done
                        exec cat '{saved}'
                    fi
                    ;;
                *" cp "*"/opt/rumpelpod/manifest.json "*)
                    echo copy >> '{copies}'
                    if [ -e '{hold_copy}' ]; then
                        echo $$ > '{copying}'
                        while [ -e '{hold_copy}' ]; do sleep 0.05; done
                    fi
                    ;;
            esac
            exec '{real_docker}' "$@"
        "#, scans=scans.display(), release=release.display(), copies=copies.display(),
        real_docker=real_docker.display(), hold_copy=hold_copy.display(), copying=copying.display(),
        hold_reply=hold_reply.display(), listed=listed.display(), saved=saved.display()},
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let owner_daemon = TestDaemon::start(&owner_home);
    let reader_daemon = TestDaemon::start(&reader_home);
    write_test_devcontainer(&owner, "", "");
    fs::write(
        reader.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({
            "repoName": owner.path().file_name().unwrap().to_str().unwrap()
        }))
        .unwrap(),
    )
    .unwrap();
    pod_command(&owner, &owner_daemon)
        .args(["enter", "--create", "shared", "--", "true"])
        .success()
        .unwrap();

    let client = DaemonClient::new_unix(&reader_daemon.socket_path);
    assert!(client
        .list_pods(reader.path().to_path_buf(), PodListMode::Offline, false)
        .unwrap()
        .is_empty());
    assert!(!scans.exists());

    let start_list = || TestProcess::spawn(pod_command(&reader, &reader_daemon).arg("list"));
    let mut cold = start_list();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !scans.exists() {
        assert!(Instant::now() < deadline, "discovery never called Docker");
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut concurrent = start_list();
    fs::write(&release, "").unwrap();
    for result in [&mut cold, &mut concurrent] {
        let stdout = result.success(Duration::from_secs(10), "first host inventory");
        assert!(stdout.contains("shared"), "{stdout}");
    }
    assert_eq!(fs::read_to_string(&scans).unwrap(), "scan\n");
    assert_eq!(fs::read_to_string(&copies).unwrap(), "copy\n");
    pod_command(&reader, &reader_daemon)
        .args(["inspect", "shared"])
        .success()
        .unwrap();

    fs::remove_file(&release).unwrap();
    pod_command(&owner, &owner_daemon)
        .args(["enter", "--create", "later", "--", "true"])
        .success()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    while fs::read_to_string(&scans).unwrap().lines().count() < 2 {
        let stdout = start_list().success(Duration::from_secs(3), "warm list waited for Docker");
        assert!(
            stdout.contains("shared") && !stdout.contains("later"),
            "{stdout}"
        );
        assert!(Instant::now() < deadline, "host inventory never refreshed");
        std::thread::sleep(Duration::from_millis(50));
    }
    for _ in 0..3 {
        assert!(start_list()
            .success(Duration::from_secs(3), "warm list waited for refresh")
            .contains("shared"));
    }
    assert_eq!(fs::read_to_string(&scans).unwrap(), "scan\nscan\n");
    fs::write(&release, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client
        .list_pods(reader.path().into(), PodListMode::Offline, false)
        .unwrap()
        .iter()
        .any(|pod| pod.name == "later")
    {
        assert!(
            Instant::now() < deadline,
            "background refresh did not import later"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read_to_string(&copies).unwrap(), "copy\ncopy\n");
    // A checkout can change namespace while a remote manifest is in flight.
    let switching = TestRepo::new();
    let config = switching.path().join(".rumpelpod.json");
    fs::copy(reader.path().join(".rumpelpod.json"), &config).unwrap();
    fs::write(&hold_copy, "").unwrap();
    let mut sync =
        TestProcess::spawn(pod_command(&switching, &reader_daemon).args(["list", "--sync"]));
    wait_for_pid(&copying);
    fs::write(config, r#"{"repoName":"another-namespace"}"#).unwrap();
    fs::remove_file(&hold_copy).unwrap();
    let error = sync.failure(
        Duration::from_secs(10),
        "reject a manifest for the old namespace",
    );
    assert!(
        error.contains("does not match requested repository"),
        "{error}"
    );
    assert!(client
        .list_pods(switching.path().into(), PodListMode::Offline, false)
        .unwrap()
        .is_empty());

    // A completed delete is newer than a host listing captured before it.
    fs::write(&hold_reply, "").unwrap();
    let mut stale =
        TestProcess::spawn(pod_command(&switching, &reader_daemon).args(["list", "--sync"]));
    wait_for_pid(&listed);
    pod_command(&reader, &reader_daemon)
        .args(["delete", "--force", "--wait", "later"])
        .success()
        .unwrap();
    fs::remove_file(&hold_reply).unwrap();
    stale.success(Duration::from_secs(10), "finish the older host listing");
    let visible = start_list().success(Duration::from_secs(3), "list after deletion");
    assert!(
        visible.contains("shared") && !visible.contains("later"),
        "{visible}"
    );
}

#[test]
fn host_discovery_shares_empty_inventory_and_rescans_on_reconnect() {
    // This daemon talks only to the instrumented local engine.
    let a = TestRepo::new();
    let b = TestRepo::new();
    let home = TestHome::new();
    let calls = home.path().join("scans");
    let down = home.path().join("down");
    let rows = home.path().join("rows");
    let fail_scan = home.path().join("fail-scan");
    let hold_scan = home.path().join("hold-scan");
    let release = home.path().join("release-inspect");
    fs::write(&rows, "").unwrap();
    let docker = home.bin_dir().join("docker");
    fs::write(
        &docker,
        formatdoc! {r#"
        #!/bin/sh
        case " $* " in
            " info ") [ ! -e '{down}' ];;
            *" container ls "*)
                echo "$*" >> '{calls}'
                while [ -f '{hold_scan}' ]; do sleep 0.05; done
                cat '{rows}'
                if [ -e '{fail_scan}' ]; then echo "inventory unavailable" >&2; exit 1; fi
                ;;
            *" inspect "*)
                while [ ! -f '{release}' ]; do sleep 0.05; done
                echo "test manifest unavailable" >&2
                exit 1;;
            *) exit 1;;
        esac
    "#, down=down.display(), calls=calls.display(), rows=rows.display(), release=release.display(), fail_scan=fail_scan.display(), hold_scan=hold_scan.display()},
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = TestDaemon::start(&home);
    for repo in [&a, &b, &a] {
        let stdout = pod_command(repo, &daemon).arg("list").success().unwrap();
        assert!(String::from_utf8(stdout).unwrap().contains("NAME"));
    }
    let scans = fs::read_to_string(&calls).unwrap();
    assert_eq!(scans.lines().count(), 1, "{scans}");
    assert!(
        scans.contains("--filter label=dev.rumpelpod.repo_name "),
        "{scans}"
    );

    // A stalled explicit scan must give up the old connection when its
    // monitor detects a disconnect, even before the engine command returns.
    fs::write(&hold_scan, "").unwrap();
    let mut stalled = TestProcess::spawn(pod_command(&a, &daemon).args(["list", "--sync"]));
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::read_to_string(&calls).unwrap().lines().count() < 2 {
        assert!(Instant::now() < deadline, "explicit scan never started");
        std::thread::sleep(Duration::from_millis(25));
    }
    fs::write(&down, "").unwrap();
    let error = stalled.failure(
        Duration::from_secs(25),
        "stalled inventory survived disconnect",
    );
    assert!(
        error.contains("host connection changed during discovery"),
        "{error}"
    );
    fs::remove_file(&hold_scan).unwrap();
    let inventory: Vec<_> = [(&a, "a"), (&b, "b")]
        .into_iter()
        .map(|(repo, prefix)| {
            serde_json::json!({
                "namespace": repo.path().file_name().unwrap().to_str().unwrap(),
                "name": "shared-name", "state": "running",
                "id": prefix.repeat(64), "creation": prefix.repeat(32)
            })
            .to_string()
        })
        .collect();
    fs::write(&rows, inventory.join("\n")).unwrap();
    fs::remove_file(&down).unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    while fs::read_to_string(&calls).unwrap().lines().count() < 3 {
        assert!(
            Instant::now() < deadline,
            "reconnection never refreshed inventory"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // The scan marker is written before the engine exits. Join that scan
    // from an empty namespace before testing reads of a published snapshot.
    let observer = TestRepo::new();
    pod_command(&observer, &daemon)
        .arg("list")
        .success()
        .unwrap();
    for (repo, prefix) in [(&a, "a"), (&b, "b")] {
        let stdout = TestProcess::spawn(pod_command(repo, &daemon).arg("list")).success(
            Duration::from_secs(3),
            "list waited for manifest validation",
        );
        assert!(
            stdout.contains("shared-name") && stdout.contains("discovered"),
            "{stdout}"
        );
        assert!(stdout.contains(&prefix.repeat(12)), "{stdout}");
    }
    assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 3);
    let mut sync = TestProcess::spawn(pod_command(&a, &daemon).args(["list", "--sync"]));
    fs::write(&release, "").unwrap();
    let error = sync.failure(
        Duration::from_secs(10),
        "explicit sync must validate the manifest",
    );
    assert!(error.contains("test manifest unavailable"), "{error}");
    fs::write(&fail_scan, "").unwrap();
    let error = pod_command(&a, &daemon)
        .args(["list", "--sync"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&error.stderr);
    assert!(
        !error.status.success() && stderr.contains("inventory unavailable"),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&"b".repeat(64)),
        "partial host inventory leaked: {stderr}"
    );
}

#[test]
fn multi_client_same_hostname_receives_without_exporting_branches() {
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
    write_test_devcontainer(&a, "RUN apk add --no-cache curl", "");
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
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .success()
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
    assert!(remotes.lines().any(|r| r == "host"));
    assert!(!remotes.lines().any(|r| r.starts_with("host@")));
    assert_eq!(
        remotes
            .lines()
            .filter(|r| r.starts_with("rumpelpod-client-"))
            .count(),
        2
    );
    let source = pod_command(&b, &b_daemon).args(["enter", "test", "--", "sh", "-c", r#"
        for remote in $(git remote); do
            case "$remote" in
                rumpelpod-client-*)
                    url=$(git config "remote.$remote.url")
                    auth=$(git config "http.$url.extraHeader")
                    test "$(curl -s -o /tmp/denied -w '%{http_code}' -H "$auth" "$url/info/refs?service=git-upload-pack")" = 403 || exit 1
                    test "$(curl -s -o /tmp/advertisement -w '%{http_code}' -H "$auth" "$url/info/refs?service=git-receive-pack")" = 200 || exit 1
                    if grep -q 'refs/heads/' /tmp/advertisement; then exit 1; fi
                    test "$(curl -s -o /tmp/denied -w '%{http_code}' -H "$auth" "$url/lfs/objects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")" = 403 || exit 1
                    ;;
            esac
        done
    "#]).output().unwrap();
    assert!(
        source.status.success(),
        "{}",
        String::from_utf8_lossy(&source.stderr)
    );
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
    fs::write(a.path().join(".rumpelpod.json"), r#"{}"#).unwrap();
    fs::write(
        b.join(".rumpelpod.json"),
        r#"{"host":"ssh://unavailable.invalid"}"#,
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
        r#"{"repoName":"different-namespace"}"#,
    )
    .unwrap();
    for args in [
        vec!["enter", "test", "--", "true"],
        vec!["connect", "test"],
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
    for repo in [&a, &b] {
        fs::write(
            repo.path().join(".rumpelpod.json"),
            serde_json::to_vec(&serde_json::json!({"repoName": namespace})).unwrap(),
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
    Command::new("git")
        .args(["checkout", "-b", "primary-only"])
        .current_dir(a.path())
        .success()
        .unwrap();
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
    let mut b_daemon = TestDaemon::start(&b_home);
    write_test_devcontainer(&a, "", "");
    write_test_devcontainer(&b, "", "");
    let config_path = a.path().join(".devcontainer/devcontainer.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["containerEnv"] = serde_json::json!({"CREATION_SECRET": "${localEnv:CREATION_SECRET}"});
    fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let repo_name = a.path().file_name().unwrap().to_str().unwrap();
    for repo in [&a, &b] {
        let mut config: serde_json::Value = serde_json::from_str(&executor.json).unwrap();
        config["repoName"] = repo_name.into();
        fs::write(
            repo.path().join(".rumpelpod.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
    }
    pod_command(&a, &a_daemon)
        .env("CREATION_SECRET", "from-primary")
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
    let client = DaemonClient::new_unix(&b_daemon.socket_path);
    assert!(client
        .list_pods(b.path().into(), PodListMode::Offline, false)
        .unwrap()
        .is_empty());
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
    assert!(remotes.lines().any(|r| r == "host"));
    assert!(!remotes.lines().any(|r| r.starts_with("host@")));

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
        .current_dir(a.path())
        .success()
        .unwrap();
    let secondary = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(b.path())
        .success()
        .unwrap();
    assert_ne!(expected, secondary);
    pod_command(&b, &b_daemon)
        .args(["connect", "test"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "fetch", "host", &branch])
        .success()
        .unwrap();
    let actual = pod_command(&b, &b_daemon)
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
    a_daemon.kill();
    let unavailable = pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "fetch", "host"])
        .output()
        .unwrap();
    assert!(!unavailable.status.success());
    pod_command(&b, &b_daemon)
        .args(["stop", "--wait", "test"])
        .success()
        .unwrap();
    let secret = pod_command(&b, &b_daemon)
        .env("CREATION_SECRET", "from-secondary")
        .args(["enter", "test", "--", "printenv", "CREATION_SECRET"])
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(secret).unwrap().trim(), "from-primary");
    pod_command(&b, &b_daemon)
        .args(["exec", "test", "--", "test", "-f", "/tmp/instance"])
        .success()
        .unwrap();
    fs::write(b.path().join("upload.txt"), "from secondary\n").unwrap();
    pod_command(&b, &b_daemon)
        .args(["cp", "upload.txt", "test:/tmp/upload.txt"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["cp", "test:/tmp/upload.txt", "download.txt"])
        .success()
        .unwrap();
    assert_eq!(
        fs::read(b.path().join("download.txt")).unwrap(),
        b"from secondary\n"
    );
    pod_command(&b, &b_daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "commit",
            "--no-verify",
            "--allow-empty",
            "-m",
            "primary offline",
        ])
        .success()
        .unwrap();
    let commit = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(b.path())
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(commit).unwrap().trim(), "primary offline");
    pod_command(&b, &b_daemon)
        .args(["exec", "test", "--", "sh", "-c", "echo dirty > dirty.txt"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["fork", "test", "child"])
        .success()
        .unwrap();
    let dirty = pod_command(&b, &b_daemon)
        .args(["exec", "child", "--", "cat", "dirty.txt"])
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(dirty).unwrap().trim(), "dirty");
    pod_command(&b, &b_daemon)
        .args(["enter", "child", "--", "git", "fetch", "host", &branch])
        .success()
        .unwrap();
    let upstream = pod_command(&b, &b_daemon)
        .args(["exec", "child", "--", "git", "config", "branch.child.merge"])
        .success()
        .unwrap();
    assert_eq!(
        String::from_utf8(upstream).unwrap().trim(),
        "refs/heads/primary-only"
    );
    let absent = pod_command(&b, &b_daemon)
        .args([
            "exec",
            "child",
            "--",
            "git",
            "show-ref",
            "--verify",
            "refs/remotes/host/primary-only",
        ])
        .output()
        .unwrap();
    assert!(!absent.status.success());
    let child_host = pod_command(&b, &b_daemon)
        .args([
            "exec",
            "child",
            "--",
            "git",
            "rev-parse",
            &format!("host/{branch}"),
        ])
        .success()
        .unwrap();
    assert_eq!(child_host, secondary);
    let unavailable = pod_command(&b, &b_daemon)
        .args(["exec", "test", "--", "git", "fetch", "host"])
        .output()
        .unwrap();
    assert!(!unavailable.status.success());
    b_daemon.kill();
    fs::remove_file(b_home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let b_daemon = TestDaemon::start(&b_home);
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .success()
        .unwrap();
    let unavailable = pod_command(&b, &b_daemon)
        .args(["exec", "test", "--", "git", "fetch", "host"])
        .output()
        .unwrap();
    assert!(!unavailable.status.success());
    fs::remove_file(a_home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let a_daemon = TestDaemon::start(&a_home);
    pod_command(&a, &a_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    pod_command(&a, &a_daemon)
        .args(["enter", "test", "--", "git", "fetch", "host", &branch])
        .success()
        .unwrap();
    let restored = pod_command(&b, &b_daemon)
        .args([
            "exec",
            "test",
            "--",
            "git",
            "rev-parse",
            &format!("host/{branch}"),
        ])
        .success()
        .unwrap();
    assert_eq!(restored, expected);
}

#[test]
fn multi_client_overlay_retry_preserves_replacement() {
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
    let blocked = a_home.path().join("setup-blocked");
    let release = a_home.path().join("release-error");
    fs::remove_file(&docker).unwrap();
    fs::write(
        &docker,
        formatdoc! {r#"
        #!/bin/sh
        case " $* " in
            *" container-serve "*)
                echo $$ > '{blocked}'
                while [ ! -f '{release}' ]; do sleep 0.05; done
                echo '.git/index.lock: No such file or directory' >&2
                exit 1
                ;;
        esac
        exec '{real_docker}' "$@"
    "#, blocked=blocked.display(), release=release.display(), real_docker=real_docker.display()},
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let a_daemon = TestDaemon::start(&a_home);
    let b_daemon = TestDaemon::start(&b_home);
    let namespace = a.path().file_name().unwrap().to_str().unwrap();
    for repo in [&a, &b] {
        write_test_devcontainer(repo, "", "");
        fs::write(
            repo.path().join(".rumpelpod.json"),
            serde_json::to_vec(&serde_json::json!({"repoName": namespace})).unwrap(),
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
    pod_command(&b, &b_daemon)
        .args(["delete", "--force", "--wait", "test"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-c",
            "echo irreplaceable > work.txt && git add work.txt && git commit --no-verify -m replacement",
        ])
        .success()
        .unwrap();
    let name = rumpelpod::pod_metadata::pod_id(
        &rumpelpod::daemon::protocol::PodName::new("test").unwrap(),
        b.path(),
    )
    .unwrap();
    let replacement = Command::new("docker")
        .args(["inspect", "--format", "{{.Id}}", name.as_str()])
        .success()
        .unwrap();
    // The old creator receives its failure only after the other checkout has
    // published useful work in a replacement with the same Docker name.
    fs::write(&release, "").unwrap();
    creation.failure(Duration::from_secs(30), "old creation must fail safely");
    let current = Command::new("docker")
        .args(["inspect", "--format", "{{.Id}}", name.as_str()])
        .success()
        .unwrap();
    assert_eq!(
        current, replacement,
        "recovery replaced another client's pod"
    );
    let contents = pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "cat", "work.txt"])
        .success()
        .unwrap();
    assert_eq!(contents, b"irreplaceable\n");
    let commit = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(b.path())
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(commit).unwrap().trim(), "replacement");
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
    for repo in [&a, &b] {
        write_test_devcontainer(repo, "", "");
        let mut config: serde_json::Value = serde_json::from_str(&executor.json).unwrap();
        config["repoName"] = repo_name.into();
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

#[test]
fn multi_client_submodule_lfs_and_deleted_branches_catch_up() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            crate::executor::skip_test();
            return;
        }
    }
    let child = TestRepo::new();
    let a = TestRepo::new();
    let b = TestRepo::new();
    Command::new("git")
        .args(["-c", "protocol.file.allow=always", "submodule", "add"])
        .arg(child.path())
        .arg("child")
        .current_dir(a.path())
        .success()
        .unwrap();
    Command::new("git")
        .args(["commit", "-m", "Add submodule"])
        .current_dir(a.path())
        .success()
        .unwrap();
    Command::new("git")
        .arg("fetch")
        .arg(a.path())
        .arg("HEAD")
        .current_dir(b.path())
        .success()
        .unwrap();
    Command::new("git")
        .args(["reset", "--hard", "FETCH_HEAD"])
        .current_dir(b.path())
        .success()
        .unwrap();
    let a_home = TestHome::new();
    let b_home = TestHome::new();
    let _executor = ExecutorResources::setup(&a_home);
    b_home.link_local_bin("docker");
    let a_daemon = TestDaemon::start(&a_home);
    let mut b_daemon = TestDaemon::start(&b_home);
    write_test_devcontainer(&a, "RUN apk add --no-cache git-lfs", "");
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({
            "repoName": a.path().file_name().unwrap().to_str().unwrap()
        }))
        .unwrap(),
    )
    .unwrap();
    pod_command(&a, &a_daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
        set -eu
        for directory in . child; do
            (
                cd "$directory"
                git config user.name Test
                git config user.email test@example.com
                git lfs install --local
                git lfs track '*.bin'
                echo original > data.bin
                git add .gitattributes data.bin
                git commit --no-verify -m original
                git branch deleted
            )
        done
    "#},
        ])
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
    let checkout_id = rumpelpod::pod_metadata::client_identity(b.path(), false)
        .unwrap()
        .id;
    let old_registration = pod_command(&b, &b_daemon)
        .args([
            "exec",
            "test",
            "--",
            "cat",
            &format!("/opt/rumpelpod/client-{checkout_id}.json"),
        ])
        .success()
        .unwrap();
    let old_registration: serde_json::Value = serde_json::from_slice(&old_registration).unwrap();
    Command::new("git")
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ])
        .current_dir(b.path())
        .success()
        .unwrap();
    let modules_path = b.path().join(".gitmodules");
    let modules = fs::read(&modules_path).unwrap();
    fs::write(&modules_path, "[broken").unwrap();
    let invalid = pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("listing initialized submodules"));
    fs::write(&modules_path, modules).unwrap();
    let stale_capabilities =
        rumpelpod::pod_metadata::ClientCapabilities::capture(b.path()).unwrap();
    // Explicit sync refreshes destination capabilities without restarting the
    // daemon or reconnecting the pod's healthy tunnel.
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let daemon_client = DaemonClient::new_unix(&b_daemon.socket_path);
    let deadline = Instant::now() + Duration::from_secs(10);
    let binding = loop {
        let binding = daemon_client
            .prepared_pod_connection(ConnectPodRequest {
                pod_name: "test".into(),
                repo_path: b.path().to_path_buf(),
                client_context: ClientContext::default(),
            })
            .unwrap();
        if let Some(binding) = binding {
            break binding;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    };
    let base = binding
        .container_url
        .strip_suffix("/api/v2")
        .expect("the secondary client must negotiate the multiclient API");
    let http = reqwest::blocking::Client::new();
    let discovery: serde_json::Value = http
        .get(format!("{base}/compat"))
        .bearer_auth(&binding.container_token)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(discovery["apis"], serde_json::json!([2]));
    assert_eq!(
        http.post(format!("{base}/api/v1/clients"))
            .bearer_auth(&binding.container_token)
            .json(&old_registration)
            .send()
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );
    // A transport registration completing after this sync must retain the
    // newer capability snapshot rather than reject or undo it.
    reqwest::blocking::Client::new()
        .post(format!("{}/clients", binding.container_url))
        .bearer_auth(&binding.container_token)
        .json(&old_registration)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let stale = reqwest::blocking::Client::new()
        .post(format!("{}/git/push", binding.container_url))
        .bearer_auth(&binding.container_token)
        .json(&stale_capabilities)
        .send()
        .unwrap();
    assert!(!stale.status().is_success());
    let stale: serde_json::Value = stale.json().unwrap();
    assert!(stale["error"].as_str().unwrap().contains("out of date"));
    let deadline = Instant::now() + Duration::from_secs(20);
    for directory in [b.path().to_path_buf(), b.path().join("child")] {
        while !Command::new("git")
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                "refs/rumpelpod/deleted@test",
            ])
            .current_dir(&directory)
            .status()
            .unwrap()
            .success()
        {
            assert!(
                Instant::now() < deadline,
                "initial delivery did not catch up"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    b_daemon.kill();
    pod_command(&a, &a_daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
        set -eu
        for directory in . child; do
            (
                cd "$directory"
                git branch -D deleted
                echo reconnect > data.bin
                git add data.bin
                git commit --no-verify -m reconnect
            )
        done
    "#},
        ])
        .success()
        .unwrap();
    let b_daemon = TestDaemon::start(&b_home);
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .success()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    for directory in [b.path().to_path_buf(), b.path().join("child")] {
        loop {
            let commit = Command::new("git")
                .args(["log", "-1", "--format=%s", "refs/rumpelpod/test@test"])
                .current_dir(&directory)
                .success()
                .unwrap();
            if String::from_utf8(commit).unwrap().trim() == "reconnect" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "reconnect delivery did not catch up"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!Command::new("git")
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                "refs/rumpelpod/deleted@test"
            ])
            .current_dir(&directory)
            .status()
            .unwrap()
            .success());
        let pointer = Command::new("git")
            .args(["show", "refs/rumpelpod/test@test:data.bin"])
            .current_dir(&directory)
            .success()
            .unwrap();
        let pointer = String::from_utf8(pointer).unwrap();
        let oid = pointer
            .lines()
            .find_map(|line| line.strip_prefix("oid sha256:"))
            .unwrap();
        let git_dir = rumpelpod::gateway::resolve_git_dir(&directory).unwrap();
        let object = git_dir
            .join("lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(oid);
        assert_eq!(fs::read(object).unwrap(), b"reconnect\n");
        let head = Command::new("git")
            .args(["log", "-1", "--format=%s", "HEAD"])
            .current_dir(&directory)
            .success()
            .unwrap();
        assert_ne!(String::from_utf8(head).unwrap().trim(), "reconnect");
    }
    let forbidden = pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "-C",
            "child",
            "push",
            "rumpelpod",
            "HEAD:refs/rumpelpod/another-pod",
        ])
        .output()
        .unwrap();
    assert!(!forbidden.status.success());
    assert!(String::from_utf8_lossy(&forbidden.stderr).contains("cannot push"));
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "-C", "child", "fetch", "host"])
        .success()
        .unwrap();
}

#[test]
fn multi_client_backend_fences_replacement_until_git_exits() {
    let repo = TestRepo::new();
    let gate = tempfile::tempdir().unwrap();
    let backend = gate.path().join("backend");
    fs::write(
        &backend,
        indoc! {r#"
        #!/bin/sh
        set -eu
        echo backend-ready
        count=0
        while ! test -e "$GATE/release"; do
            count=$((count + 1))
            test "$count" -lt 500
            sleep 0.01
        done
        git -C "$RUMPELPOD_REF_REPO" update-ref refs/rumpelpod/test HEAD
    "#},
    )
    .unwrap();
    fs::set_permissions(&backend, fs::Permissions::from_mode(0o755)).unwrap();
    let manifest: rumpelpod::pod_metadata::Manifest = serde_json::from_value(serde_json::json!({
        "initialized": true, "git_initialized": true, "schema": 1,
        "repo_name": "repo", "pod_name": "test", "instance": "old",
        "created_at": "", "creator_version": "", "source_repo_path": repo.path(),
        "image": "", "raw_devcontainer": "{}", "devcontainer": {},
        "workspace": repo.path(), "local_env": {}, "token": "", "agent_service": "",
        "compose_config": "", "compose_project": "", "compose_override": "", "creator_client": ""
    }))
    .unwrap();
    let host = rumpelpod::config::Host::Localhost {
        engine: rumpelpod::config::ContainerEngine::Docker,
    };
    rumpelpod::pod_metadata::claim_refs(
        repo.path(),
        &host,
        &manifest.pod_name,
        &manifest.instance,
        &None,
    )
    .unwrap();
    let mut command = Command::new("rumpel");
    command
        .args(["git-hook", "host-backend"])
        .env("RUMPELPOD_REF_REPO", repo.path())
        .env("RUMPELPOD_REF_INSTANCE", "old")
        .env("RUMPELPOD_DELIVERY_STORE", "")
        .env("POD_NAME", "test")
        .env("RUMPELPOD_GIT_BACKEND", &backend)
        .env("GATE", gate.path());
    let mut transfer = TestProcess::spawn(&mut command);
    transfer.wait_for_output("backend-ready");
    let mut replacement = manifest.clone();
    replacement.instance = "new".into();
    let expected = rumpelpod::pod_metadata::ref_owner_snapshot(repo.path(), "test").unwrap();
    let error = rumpelpod::pod_metadata::claim_refs(
        repo.path(),
        &host,
        &replacement.pod_name,
        &replacement.instance,
        &expected,
    )
    .unwrap_err();
    assert!(error.to_string().contains("busy"), "{error}");
    fs::write(gate.path().join("release"), "").unwrap();
    transfer.success(Duration::from_secs(10), "Git backend did not finish");
    rumpelpod::pod_metadata::claim_refs(
        repo.path(),
        &host,
        &replacement.pod_name,
        &replacement.instance,
        &expected,
    )
    .unwrap();
    Command::new("git")
        .args(["update-ref", "-d", "refs/rumpelpod/test"])
        .current_dir(repo.path())
        .success()
        .unwrap();
    assert!(rumpelpod::pod_metadata::owns_refs(repo.path(), "test", "new").unwrap());
    assert!(!Command::new("git")
        .args(["show-ref", "--verify", "--quiet", "refs/rumpelpod/test"])
        .current_dir(repo.path())
        .status()
        .unwrap()
        .success());
    let mut stale = TestProcess::spawn(&mut command);
    let output = stale.failure(Duration::from_secs(5), "stale backend should be rejected");
    assert!(output.contains("no longer owns"), "{output}");
}

#[test]
fn multi_client_worktrees_keep_distinct_heads_and_share_owned_refs() {
    match executor_mode() {
        ExecutorMode::Docker => {}
        ExecutorMode::Podman | ExecutorMode::Ssh | ExecutorMode::K8s => {
            crate::executor::skip_test();
            return;
        }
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
    Command::new("git")
        .args(["commit", "--allow-empty", "-m", "secondary HEAD"])
        .current_dir(&b)
        .success()
        .unwrap();
    let a_head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(a.path())
        .success()
        .unwrap();
    let b_head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&b)
        .success()
        .unwrap();
    assert_eq!(
        rumpelpod::pod_metadata::ref_store_id(a.path()).unwrap(),
        rumpelpod::pod_metadata::ref_store_id(&b).unwrap()
    );
    assert_ne!(
        rumpelpod::pod_metadata::client_identity(a.path(), false)
            .unwrap()
            .id,
        rumpelpod::pod_metadata::client_identity(&b, false)
            .unwrap()
            .id
    );
    let home = TestHome::new();
    let _executor = ExecutorResources::setup(&home);
    let daemon = TestDaemon::start(&home);
    write_test_devcontainer(&a, "RUN apk add --no-cache git-lfs", "");
    pod_command(&a, &daemon)
        .args(["enter", "--create", "test", "--", "true"])
        .success()
        .unwrap();
    pod_command(&a, &daemon)
        .current_dir(&b)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    pod_command(&a, &daemon)
        .current_dir(&b)
        .args(["enter", "test", "--", "git", "fetch", "host"])
        .success()
        .unwrap();
    let initial = pod_command(&a, &daemon)
        .args(["enter", "test", "--", "git", "rev-parse", "host/HEAD"])
        .success()
        .unwrap();
    assert_eq!(initial, a_head);
    pod_command(&a, &daemon)
        .current_dir(&b)
        .args(["connect", "test"])
        .success()
        .unwrap();
    let selected = pod_command(&a, &daemon)
        .args(["enter", "test", "--", "git", "rev-parse", "host/HEAD"])
        .success()
        .unwrap();
    assert_eq!(selected, a_head);
    pod_command(&a, &daemon)
        .current_dir(&b)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
        set -eu
        git lfs install --local
        git lfs track '*.bin'
        echo shared > shared.bin
        git add .gitattributes shared.bin
        git commit --no-verify -m 'shared delivery'
    "#},
        ])
        .success()
        .unwrap();
    let pointer = Command::new("git")
        .args(["show", "refs/rumpelpod/test:shared.bin"])
        .current_dir(&b)
        .success()
        .unwrap();
    let pointer = String::from_utf8(pointer).unwrap();
    let oid = pointer
        .lines()
        .find_map(|line| line.strip_prefix("oid sha256:"))
        .unwrap();
    let object = a
        .path()
        .join(".git/lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid);
    assert_eq!(fs::read(object).unwrap(), b"shared\n");
    pod_command(&a, &daemon)
        .current_dir(&b)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            "rm -rf .git/lfs/objects && git lfs fetch host",
        ])
        .success()
        .unwrap();
    let delivered = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(&b)
        .success()
        .unwrap();
    assert_eq!(
        String::from_utf8(delivered).unwrap().trim(),
        "shared delivery"
    );
    let b_id = rumpelpod::pod_metadata::ref_store_id(&b).unwrap();
    let gate = formatdoc! {r#"
        set -eu
        cat > .git/hooks/pre-push <<'SCRIPT'
        #!/bin/sh
        if test "$1" = 'rumpelpod-delivery-{b_id}' && test -e /tmp/hold-worktree; then
            touch /tmp/worktree-waiting
            count=0
            while test -e /tmp/hold-worktree; do
                count=$((count + 1))
                test "$count" -lt 1000 || exit 1
                sleep 0.01
            done
        fi
        exec git lfs pre-push "$@"
        SCRIPT
        chmod +x .git/hooks/pre-push
        echo older > shared.bin
        git add shared.bin
        git -c core.hooksPath=/dev/null commit -m older
        touch /tmp/hold-worktree
    "#};
    pod_command(&a, &daemon)
        .args(["enter", "test", "--", "sh", "-c", &gate])
        .success()
        .unwrap();
    let mut older = TestProcess::spawn(
        pod_command(&a, &daemon)
            .current_dir(&b)
            .args(["list", "--sync"]),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pod_command(&a, &daemon)
        .args(["enter", "test", "--", "test", "-e", "/tmp/worktree-waiting"])
        .output()
        .unwrap()
        .status
        .success()
    {
        assert!(
            Instant::now() < deadline,
            "worktree delivery did not reach gate: {}",
            older.output()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    pod_command(&a, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--allow-empty",
            "-m",
            "newer",
        ])
        .success()
        .unwrap();
    let newest = pod_command(&a, &daemon)
        .args(["enter", "test", "--", "git", "rev-parse", "HEAD"])
        .success()
        .unwrap();
    let mut newer = TestProcess::spawn(pod_command(&a, &daemon).args(["list", "--sync"]));
    newer.failure(
        Duration::from_secs(5),
        "overlapping delivery must fail explicitly",
    );
    assert!(newer.output().contains("busy"), "{}", newer.output());
    pod_command(&a, &daemon)
        .args(["enter", "test", "--", "rm", "/tmp/hold-worktree"])
        .success()
        .unwrap();
    older.success(
        Duration::from_secs(10),
        "older worktree delivery did not finish",
    );
    pod_command(&a, &daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    for reference in ["refs/rumpelpod/test", "refs/rumpelpod/test@test"] {
        let received = Command::new("git")
            .args(["rev-parse", reference])
            .current_dir(&b)
            .success()
            .unwrap();
        assert_eq!(received, newest);
    }
    pod_command(&a, &daemon)
        .current_dir(&b)
        .args(["delete", "--force", "--wait", "test"])
        .success()
        .unwrap();
    assert!(!Command::new("git")
        .args(["show-ref", "--verify", "--quiet", "refs/rumpelpod/test"])
        .current_dir(a.path())
        .status()
        .unwrap()
        .success());
    let unchanged = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&b)
        .success()
        .unwrap();
    assert_eq!(unchanged, b_head);
}

#[test]
fn multi_client_lfs_delivery_keeps_its_captured_commit() {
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
    write_test_devcontainer(&a, "RUN apk add --no-cache git-lfs", "");
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({
            "repoName": a.path().file_name().unwrap().to_str().unwrap()
        }))
        .unwrap(),
    )
    .unwrap();
    pod_command(&a, &a_daemon)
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
        echo base > data.bin
        git add .gitattributes data.bin
        git commit --no-verify -m base
    "#},
        ])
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
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let id = rumpelpod::pod_metadata::ref_store_id(b.path()).unwrap();
    let gate = formatdoc! {r#"
        set -eu
        cat > .git/hooks/pre-push <<'SCRIPT'
        #!/bin/sh
        if test "$1" = 'rumpelpod-delivery-{id}' && test -e /tmp/hold-delivery; then
            touch /tmp/delivery-waiting
            count=0
            while test -e /tmp/hold-delivery; do
                count=$((count + 1))
                test "$count" -lt 1000 || exit 1
                sleep 0.01
            done
        fi
        exec git lfs pre-push "$@"
        SCRIPT
        chmod +x .git/hooks/pre-push
        touch /tmp/hold-delivery
        echo first > data.bin
        git add data.bin
        git commit --no-verify -m first
    "#};
    let mut delivery = TestProcess::spawn(
        pod_command(&b, &b_daemon).args(["enter", "test", "--", "sh", "-c", &gate]),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "test", "-e", "/tmp/delivery-waiting"])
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
        std::thread::sleep(Duration::from_millis(50));
    }
    let first = pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "rev-parse", "HEAD"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
        set -eu
        echo second > data.bin
        git add data.bin
        git -c core.hooksPath=/dev/null commit -m second
        rm /tmp/hold-delivery
    "#},
        ])
        .success()
        .unwrap();
    delivery.success(Duration::from_secs(10), "captured delivery did not finish");
    let received = Command::new("git")
        .args(["rev-parse", "refs/rumpelpod/test"])
        .current_dir(b.path())
        .success()
        .unwrap();
    assert_eq!(received, first);
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let subject = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(b.path())
        .success()
        .unwrap();
    assert_eq!(String::from_utf8(subject).unwrap().trim(), "second");
    let pointer = Command::new("git")
        .args(["show", "refs/rumpelpod/test:data.bin"])
        .current_dir(b.path())
        .success()
        .unwrap();
    let pointer = String::from_utf8(pointer).unwrap();
    let oid = pointer
        .lines()
        .find_map(|line| line.strip_prefix("oid sha256:"))
        .unwrap();
    let object = b
        .path()
        .join(".git/lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid);
    assert_eq!(fs::read(object).unwrap(), b"second\n");
}

#[test]
fn multi_client_sync_reports_incompatible_metadata_without_adoption() {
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
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({
            "repoName": a.path().file_name().unwrap().to_str().unwrap()
        }))
        .unwrap(),
    )
    .unwrap();
    pod_command(&a, &a_daemon).args(["enter", "--create", "test", "--", "sh", "-c",
        "echo original > /tmp/identity && sed -i 's/\"schema\":1/\"schema\":999/' /opt/rumpelpod/manifest.json"])
        .success().unwrap();
    let rejected = pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(error.contains("Pod 'test'"), "{error}");
    assert!(
        error.contains("unsupported pod metadata schema 999"),
        "{error}"
    );
    let marker = pod_command(&a, &a_daemon)
        .args(["exec", "test", "--", "cat", "/tmp/identity"])
        .success()
        .unwrap();
    assert_eq!(marker, b"original\n");
    let database =
        rumpelpod::daemon::db::open_db(&b_home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    assert!(rumpelpod::daemon::db::get_pod(&database, b.path(), "test")
        .unwrap()
        .is_none());
    pod_command(&a, &a_daemon)
        .args([
            "exec",
            "test",
            "--",
            "sed",
            "-i",
            "s/\"schema\":999/\"schema\":1/",
            "/opt/rumpelpod/manifest.json",
        ])
        .success()
        .unwrap();
}

#[test]
fn multi_client_fork_stays_initializing_until_snapshot_restore_finishes() {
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
    write_test_devcontainer(
        &a,
        indoc! {r#"
        RUN mkdir -p /opt/fork-gate
        COPY .devcontainer/git-gate /opt/fork-gate/git
        RUN chmod 755 /opt/fork-gate/git
        ENV PATH=/opt/fork-gate:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
    "#},
        r#", "userEnvProbe": "none""#,
    );
    fs::write(a.path().join(".devcontainer/git-gate"), indoc! {r#"
        #!/bin/sh
        set -eu
        if [ "${1-}" = apply ] && [ "${2-}" = - ] && [ "$(/usr/bin/git config --get rumpelpod.pod-name)" = forked ]; then
            touch /tmp/fork-restore-blocked
            count=0
            while [ ! -f /tmp/release-fork-restore ]; do
                count=$((count + 1))
                test "$count" -lt 600
                sleep 0.05
            done
        fi
        exec /usr/bin/git "$@"
    "#}).unwrap();
    let namespace = a.path().file_name().unwrap().to_str().unwrap();
    fs::write(
        b.path().join(".rumpelpod.json"),
        serde_json::to_vec(&serde_json::json!({
            "repoName": namespace,
        }))
        .unwrap(),
    )
    .unwrap();
    pod_command(&a, &a_daemon)
        .args([
            "enter",
            "--create",
            "src",
            "--",
            "sh",
            "-c",
            indoc! {r#"
        set -eu
        printf '%s\n' 'source dirty work' > dirty.txt
        mkdir -p "$HOME/.claude"
        printf '%s\n' '{"forkFixture":"keep"}' > "$HOME/.claude/.credentials.json"
    "#},
        ])
        .success()
        .unwrap();
    let mut fork = TestProcess::spawn(pod_command(&a, &a_daemon).args(["fork", "src", "forked"]));
    let deadline = Instant::now() + Duration::from_secs(30);
    let container = loop {
        let output = Command::new("docker")
            .args([
                "ps",
                "-q",
                "--filter",
                &format!("label=dev.rumpelpod.repo_name={namespace}"),
                "--filter",
                "label=dev.rumpelpod.name=forked",
            ])
            .success()
            .unwrap();
        let containers = String::from_utf8(output).unwrap();
        if let Some(container) = containers.lines().next() {
            let held = Command::new("docker")
                .args(["exec", container, "test", "-f", "/tmp/fork-restore-blocked"])
                .output()
                .unwrap();
            if held.status.success() {
                break container.to_string();
            }
        }
        assert!(
            fork.child.try_wait().unwrap().is_none(),
            "fork exited before restoration: {}",
            fork.output()
        );
        assert!(
            Instant::now() < deadline,
            "fork did not reach restoration: {}",
            fork.output()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    // The wrapper is inside git apply, so setup has finished and restoration
    // is pending. A lifecycle-only gate would not exercise this boundary.
    let manifest = Command::new("docker")
        .args(["exec", &container, "cat", "/opt/rumpelpod/manifest.json"])
        .success()
        .unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let early = pod_command(&b, &b_daemon)
        .args([
            "enter",
            "forked",
            "--",
            "touch",
            "/tmp/unexpected-attachment",
        ])
        .output()
        .unwrap();
    // Release before checking the result so a failure does not strand the fork.
    Command::new("docker")
        .args(["exec", &container, "touch", "/tmp/release-fork-restore"])
        .success()
        .unwrap();
    fork.success(Duration::from_secs(30), "fork restoration did not finish");
    assert_eq!(manifest["initialized"], false);
    assert!(!early.status.success());
    assert!(String::from_utf8_lossy(&early.stderr).contains("initializing"));
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    let work = pod_command(&b, &b_daemon)
        .args(["enter", "forked", "--", "cat", "dirty.txt"])
        .success()
        .unwrap();
    assert_eq!(work, b"source dirty work\n");
    let credentials = pod_command(&b, &b_daemon)
        .args([
            "exec",
            "forked",
            "--",
            "sh",
            "-c",
            "cat \"$HOME/.claude/.credentials.json\"",
        ])
        .success()
        .unwrap();
    assert_eq!(credentials, b"{\"forkFixture\":\"keep\"}\n");
    pod_command(&b, &b_daemon)
        .args([
            "exec",
            "forked",
            "--",
            "test",
            "!",
            "-f",
            "/tmp/unexpected-attachment",
        ])
        .success()
        .unwrap();
}
