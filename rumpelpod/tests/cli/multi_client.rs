// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant};

use indoc::{formatdoc, indoc};
use rumpelpod::daemon::protocol::{ClientContext, ConnectPodRequest, Daemon, DaemonClient};
use rumpelpod::CommandExt;

use crate::common::{
    pod_command, wait_for_pid, write_test_devcontainer, TestDaemon, TestHome, TestProcess, TestRepo,
};
use crate::executor::{executor_mode, executor_supports_stop, ExecutorMode, ExecutorResources};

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
        vec!["connect", "test", "--take-over-git"],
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
        .current_dir(b.path())
        .success()
        .unwrap();
    a_daemon.kill();
    let unavailable = pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "fetch", "host"])
        .output()
        .unwrap();
    assert!(!unavailable.status.success());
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
            "secondary with owner offline",
        ])
        .success()
        .unwrap();
    let delivered = Command::new("git")
        .args(["log", "-1", "--format=%s", "refs/rumpelpod/test"])
        .current_dir(b.path())
        .success()
        .unwrap();
    assert_eq!(
        String::from_utf8(delivered).unwrap().trim(),
        "secondary with owner offline"
    );
    pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
        set -eu
        git clone --bare . /tmp/previous-source.git
        git config remote.host.url /tmp/previous-source.git
        cat > /tmp/slow-upload-pack <<'SCRIPT'
#!/bin/sh
echo fetch-waiting >&2
count=0
while ! test -e /tmp/release-fetch; do
    count=$((count + 1))
    test "$count" -lt 500 || exit 1
    sleep 0.01
done
exec git-upload-pack "$@"
SCRIPT
        chmod +x /tmp/slow-upload-pack
    "#},
        ])
        .success()
        .unwrap();
    let mut old_fetch = TestProcess::spawn(pod_command(&b, &b_daemon).args([
        "enter",
        "test",
        "--",
        "git",
        "fetch",
        "--upload-pack=/tmp/slow-upload-pack",
        "host",
        "test",
    ]));
    old_fetch.wait_for_output("fetch-waiting");
    pod_command(&b, &b_daemon)
        .args(["connect", "test", "--take-over-git"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "touch", "/tmp/release-fetch"])
        .success()
        .unwrap();
    old_fetch.success(
        Duration::from_secs(10),
        "old source fetch should finish in its own snapshot",
    );
    let mut a_daemon = TestDaemon::start(&a_home);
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
        .args(["connect", "test", "--take-over-git"])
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
        .args(["connect", "test", "--take-over-git"])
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
    b_daemon.kill();
    fs::remove_file(b_home.path().join("state/rumpelpod/db.sqlite")).unwrap();
    let b_daemon = TestDaemon::start(&b_home);
    pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "git", "fetch", "host"])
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
    // A new directory must not start receiving writes under an assumed store
    // identity. Reconnect registers its actual common Git directory first.
    let pending = pod_command(&b, &b_daemon)
        .args(["list", "--sync"])
        .output()
        .unwrap();
    assert!(!pending.status.success());
    assert!(String::from_utf8_lossy(&pending.stderr).contains("reconnect"));
    b_daemon.kill();
    let mut b_daemon = TestDaemon::start(&b_home);
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "true"])
        .success()
        .unwrap();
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
    // Explicit takeover updates submodule sources as well as the root source.
    let before = pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "-C",
            "child",
            "config",
            "rumpelpod.primary-client",
        ])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "touch", ".git/config.lock"])
        .success()
        .unwrap();
    let rejected = pod_command(&b, &b_daemon)
        .args(["connect", "test", "--take-over-git"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let after = pod_command(&b, &b_daemon)
        .args([
            "enter",
            "test",
            "--",
            "git",
            "-C",
            "child",
            "config",
            "rumpelpod.primary-client",
        ])
        .success()
        .unwrap();
    assert_eq!(before, after);
    pod_command(&b, &b_daemon)
        .args(["enter", "test", "--", "rm", ".git/config.lock"])
        .success()
        .unwrap();
    pod_command(&b, &b_daemon)
        .args(["connect", "test", "--take-over-git"])
        .success()
        .unwrap();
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
    rumpelpod::pod_metadata::claim_refs(repo.path(), &host, &manifest).unwrap();
    let mut command = Command::new("rumpel");
    command
        .args(["git-hook", "host-backend"])
        .env("RUMPELPOD_REF_REPO", repo.path())
        .env("RUMPELPOD_REF_INSTANCE", "old")
        .env("POD_NAME", "test")
        .env("RUMPELPOD_GIT_BACKEND", &backend)
        .env("GATE", gate.path());
    let mut transfer = TestProcess::spawn(&mut command);
    transfer.wait_for_output("backend-ready");
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let repo = &repo;
        let host = &host;
        let manifest = &manifest;
        let replacement = scope.spawn(move || {
            let mut replacement = (*manifest).clone();
            replacement.instance = "new".into();
            tx.send(()).unwrap();
            rumpelpod::pod_metadata::claim_refs(repo.path(), host, &replacement).unwrap();
            done_tx.send(()).unwrap();
            Command::new("git")
                .args(["update-ref", "-d", "refs/rumpelpod/test"])
                .current_dir(repo.path())
                .success()
                .unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "replacement passed an active Git backend"
        );
        fs::write(gate.path().join("release"), "").unwrap();
        transfer.success(Duration::from_secs(10), "Git backend did not finish");
        replacement.join().unwrap();
    });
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
        .args(["connect", "test", "--take-over-git"])
        .success()
        .unwrap();
    let selected = pod_command(&a, &daemon)
        .args(["enter", "test", "--", "git", "rev-parse", "host/HEAD"])
        .success()
        .unwrap();
    assert_eq!(selected, b_head);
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
    let b_id = rumpelpod::pod_metadata::client_identity(&b, false)
        .unwrap()
        .id;
    let gate = formatdoc! {r#"
        set -eu
        cat > .git/hooks/pre-push <<'SCRIPT'
        #!/bin/sh
        if test "$1" = 'rumpelpod-client-{b_id}' && test -e /tmp/hold-worktree; then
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
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        newer.child.try_wait().unwrap().is_none(),
        "a newer worktree delivery bypassed the shared store lock: {}",
        newer.output()
    );
    pod_command(&a, &daemon)
        .args(["enter", "test", "--", "rm", "/tmp/hold-worktree"])
        .success()
        .unwrap();
    older.success(
        Duration::from_secs(10),
        "older worktree delivery did not finish",
    );
    newer.success(
        Duration::from_secs(10),
        "newer worktree delivery did not finish",
    );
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
    let id = rumpelpod::pod_metadata::client_identity(b.path(), false)
        .unwrap()
        .id;
    let gate = formatdoc! {r#"
        set -eu
        cat > .git/hooks/pre-push <<'SCRIPT'
        #!/bin/sh
        if test "$1" = 'rumpelpod-client-{id}' && test -e /tmp/hold-delivery; then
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
