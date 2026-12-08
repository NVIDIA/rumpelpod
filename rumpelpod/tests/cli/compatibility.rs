// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

use axum::http::HeaderMap;
use axum::routing::get;
use axum::Router;
use indoc::indoc;
use nix::pty::openpty;
use reqwest::StatusCode;
use rumpelpod::daemon::protocol::{
    ClientContext, ConnectPodRequest, Daemon, DaemonClient, BUILD_HEADER, BUILD_ID,
};
use rumpelpod::daemon::SOCKET_PATH_ENV;
use rumpelpod::CommandExt;
use rumpelpod_release_fixtures::releases;

use crate::common::{pod_command, write_test_devcontainer, TestDaemon, TestHome, TestRepo};
use crate::executor::{executor_supports_stop, ExecutorResources};

pub(super) fn legacy_fixture(contract: &str) -> PathBuf {
    releases()
        .find(|release| release.contract == contract)
        .unwrap()
        .directory()
}

fn api_fixtures() -> impl Iterator<Item = (&'static str, PathBuf)> {
    releases().filter_map(|release| match release.contract {
        "pre-exec" | "pre-native-codex" => None,
        api => {
            api.parse::<u32>()
                .expect("invalid API version in release fixtures");
            Some((release.tag, release.directory()))
        }
    })
}

pub(super) fn native_name() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "rumpel-linux-amd64",
        ("linux", "aarch64") => "rumpel-linux-arm64",
        ("macos", "aarch64") => "rumpel-darwin-arm64",
        target => panic!("unsupported test platform {target:?}"),
    }
}

#[test]
fn daemon_rejects_missing_and_mismatched_build_before_dispatch() {
    let home = TestHome::new();
    let daemon = TestDaemon::start(&home);
    let client = reqwest::blocking::Client::builder()
        .unix_socket(daemon.socket_path.as_path())
        .build()
        .unwrap();
    for build in [None, Some("other-build")] {
        let mut request = client.delete("http://localhost/pods/delete-all");
        if let Some(build) = build {
            request = request.header(BUILD_HEADER, build);
        }
        let response = request.send().unwrap();
        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
        assert!(response
            .text()
            .unwrap()
            .contains("Run `rumpel system-install`"));
    }
}

#[test]
fn codex_shows_how_to_replace_a_mismatched_daemon() {
    let home = TestHome::new();
    let repo = TestRepo::new();
    let socket = home.path().join("daemon.sock");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let app = Router::new().route(
            "/pod/codex/test",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers[BUILD_HEADER], BUILD_ID);
                StatusCode::UPGRADE_REQUIRED
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    });
    let pty = openpty(None, None).unwrap();
    let output = Command::new(home.bin_dir().join("rumpel"))
        .current_dir(repo.path())
        .env("HOME", home.path())
        .env(SOCKET_PATH_ENV, &socket)
        .args(["codex", "test"])
        .stdin(pty.slave)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("Run `rumpel system-install`"), "{error}");
}

#[test]
fn current_host_reconnects_to_released_pod() {
    for (tag, fixture) in api_fixtures() {
        let repo = TestRepo::new();
        let home = TestHome::new();
        let executor = ExecutorResources::setup(&home);
        fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
        write_test_devcontainer(&repo, "", "");
        let bin = home.bin_dir().join("rumpel");
        let current = fs::read_link(&bin).unwrap();
        fs::remove_file(&bin).unwrap();
        symlink(fixture.join(native_name()), &bin).unwrap();
        let mut daemon = TestDaemon::start(&home);
        let original = pod_command(&repo, &daemon)
            .args([
                "enter",
                "--create",
                "test",
                "--",
                "sh",
                "-c",
                "echo preserved > marker; cat /etc/hostname; /opt/rumpelpod/bin/rumpel --version",
            ])
            .success()
            .unwrap();
        assert!(String::from_utf8_lossy(&original).contains(tag));
        fs::remove_file(&bin).unwrap();
        symlink(current, &bin).unwrap();
        daemon.kill();
        drop(daemon);

        // A checkout edit can refer to a completely different workspace.
        // Reentry must still locate the marker in the original instance.
        fs::write(
            repo.path().join(".devcontainer/devcontainer.json"),
            r#"{"workspaceFolder":"/new-workspace","containerEnv":{"AFTER_UPGRADE":"yes"}}"#,
        )
        .unwrap();
        let daemon = TestDaemon::start(&home);
        let result = pod_command(&repo, &daemon)
            .args(["exec", "test", "--", "sh", "-c",
                "test -z \"$AFTER_UPGRADE\" && test \"$(cat marker)\" = preserved && cat /etc/hostname && /opt/rumpelpod/bin/rumpel --version"])
            .success().unwrap();
        assert_eq!(
            String::from_utf8(result).unwrap(),
            String::from_utf8(original).unwrap()
        );
    }
}

#[test]
fn released_host_operates_current_pod_server() {
    for (tag, fixture) in api_fixtures() {
        let repo = TestRepo::new();
        let home = TestHome::new();
        let executor = ExecutorResources::setup(&home);
        fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
        // The prepared image cache includes the raw configuration. Keep this
        // deliberately mixed distribution distinct from normal installations.
        write_test_devcontainer(
            &repo,
            "",
            &format!(r#", "name": "compat-{tag}-current-server""#),
        );
        let bin = home.bin_dir().join("rumpel");
        let current = fs::canonicalize(&bin).unwrap();
        let expected = Command::new(&current).arg("--version").success().unwrap();
        // The released daemon locates the pod payloads beside its own executable.
        let distribution = tempfile::tempdir().unwrap();
        fs::copy(
            fixture.join(native_name()),
            distribution.path().join("rumpel"),
        )
        .unwrap();
        for name in ["rumpel-linux-amd64", "rumpel-linux-arm64"] {
            let payload = current.parent().unwrap().join(name);
            if payload.is_file() {
                fs::copy(payload, distribution.path().join(name)).unwrap();
            }
        }
        fs::remove_file(&bin).unwrap();
        symlink(distribution.path().join("rumpel"), &bin).unwrap();
        let mut daemon = TestDaemon::start(&home);
        assert!(String::from_utf8_lossy(
            &pod_command(&repo, &daemon)
                .arg("--version")
                .success()
                .unwrap()
        )
        .contains(tag));
        pod_command(&repo, &daemon)
            .args(["enter", "--create", "test", "--", "touch", "marker"])
            .success()
            .unwrap();
        let observed = pod_command(&repo, &daemon)
            .args([
                "exec",
                "test",
                "--",
                "sh",
                "-c",
                "test -f marker && /opt/rumpelpod/bin/rumpel --version",
            ])
            .success()
            .unwrap();
        assert_eq!(observed, expected);
        Command::new("git")
            .args(["commit", "--allow-empty", "-m", "source after startup"])
            .current_dir(repo.path())
            .success()
            .unwrap();
        let host_head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo.path())
            .success()
            .unwrap();
        let fetched = pod_command(&repo, &daemon)
            .args([
                "exec",
                "test",
                "--",
                "sh",
                "-ec",
                "git fetch host && git rev-parse host/HEAD",
            ])
            .success()
            .unwrap();
        assert_eq!(fetched, host_head);

        // Check the commit hook and the released daemon's bodyless /git/push separately.
        for (message, hooks) in [("automatic delivery", true), ("list sync", false)] {
            let mut cmd = pod_command(&repo, &daemon);
            cmd.args(["exec", "test", "--", "git"]);
            if !hooks {
                cmd.args(["-c", "core.hooksPath=/dev/null"]);
            }
            cmd.args(["commit", "--allow-empty", "--no-verify", "-m", message])
                .success()
                .unwrap();
            if !hooks {
                pod_command(&repo, &daemon)
                    .args(["list", "--sync"])
                    .success()
                    .unwrap();
            }
            let delivered = Command::new("git")
                .args(["log", "-1", "--format=%s", "refs/rumpelpod/test@test"])
                .current_dir(repo.path())
                .success()
                .unwrap();
            assert_eq!(String::from_utf8(delivered).unwrap().trim(), message);
        }
        // The same server can negotiate v1 after the single-client host upgrades.
        daemon.kill();
        drop(daemon);
        fs::remove_file(&bin).unwrap();
        symlink(&current, &bin).unwrap();
        let daemon = TestDaemon::start(&home);
        pod_command(&repo, &daemon)
            .args(["connect", "test"])
            .success()
            .unwrap();
        let prepared = DaemonClient::new_unix(&daemon.socket_path)
            .prepared_pod_connection(ConnectPodRequest {
                repo_path: repo.path().to_path_buf(),
                pod_name: "test".into(),
                client_context: ClientContext::default(),
            })
            .unwrap()
            .expect("reconnected single-client pod");
        let endpoint = url::Url::parse(&prepared.container_url).unwrap();
        assert_eq!(endpoint.path(), "/api/v1");
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        let discovery = client
            .get(endpoint.join("/compat").unwrap())
            .bearer_auth(&prepared.container_token)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<serde_json::Value>()
            .unwrap();
        assert_eq!(discovery["apis"], serde_json::json!([1, 0]));
        assert_eq!(
            client
                .get(endpoint.join("/api/v1/state").unwrap())
                .bearer_auth(&prepared.container_token)
                .send()
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .post(endpoint.join("/api/v2/clients").unwrap())
                .bearer_auth(&prepared.container_token)
                .send()
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        pod_command(&repo, &daemon)
            .args(["delete", "--force", "--wait", "test"])
            .success()
            .unwrap();
    }
}

#[test]
fn enter_waits_for_discovery_when_a_stopped_pod_restarts() {
    if !executor_supports_stop() {
        return;
    }
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    write_test_devcontainer(&repo, "", "");
    let daemon = TestDaemon::start(&home);
    // Keep the old port file visible until a proxy actually tries the closed port.
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "sh",
            "-ec",
            indoc! {r#"
            cd /opt/rumpelpod/bin
            mv rumpel rumpel-real
            cat > rumpel <<'WRAPPER'
            #!/bin/sh
            real=/opt/rumpelpod/bin/rumpel-real
            if [ "$1" = container-serve ]; then
                for i in $(seq 1 200); do
                    [ ! -e /tmp/closed-server-port ] || break
                    sleep 0.05
                done
            elif [ "$1" = tcp-proxy ] && [ "$3" = "$(cat /opt/rumpelpod/server-port)" ]; then
                "$real" "$@" && exit 0
                touch /tmp/closed-server-port
                exit 1
            fi
            exec "$real" "$@"
            WRAPPER
            chmod +x rumpel
        "#},
        ])
        .success()
        .unwrap();
    pod_command(&repo, &daemon)
        .args(["stop", "--wait", "test"])
        .success()
        .unwrap();
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "test",
            "-e",
            "/tmp/closed-server-port",
        ])
        .success()
        .expect("re-enter the same pod after its server binds the port");
}

#[test]
fn incompatible_server_survives_connect_and_recreate() {
    let repo = TestRepo::new();
    let home = TestHome::new();
    let executor = ExecutorResources::setup(&home);
    fs::write(repo.path().join(".rumpelpod.json"), &executor.json).unwrap();
    write_test_devcontainer(&repo, "RUN apk add --no-cache socat", "");
    let mut daemon = TestDaemon::start(&home);
    // Advertise a future API on the actual pod transport. Restart the host so
    // both commands must open a new route and encounter that advertisement.
    pod_command(&repo, &daemon)
        .args(["enter", "--create", "test", "--", "sh", "-ec", indoc! {r#"
            cat > /tmp/future-api <<'SERVER'
            #!/bin/sh
            while IFS= read -r line; do
                test "$line" != "$(printf '\r')" || break
            done
            printf 'HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{"apis":[99],"build":"v9.8.7 2026-01-01 abcdef0"}'
            SERVER
            chmod +x /tmp/future-api
            nohup socat TCP-LISTEN:32941,bind=127.0.0.1,reuseaddr,fork EXEC:/tmp/future-api >/tmp/future-api.log 2>&1 </dev/null &
            for i in $(seq 1 100); do
                if bash -c 'exec 3<>/dev/tcp/127.0.0.1/32941' 2>/dev/null; then
                    echo 32941 > /opt/rumpelpod/server-port
                    exit 0
                fi
                sleep 0.05
            done
            exit 1
        "#}])
        .success().unwrap();
    daemon.kill();
    drop(daemon);
    let daemon = TestDaemon::start(&home);
    for action in ["connect", "recreate", "connect"] {
        let output = pod_command(&repo, &daemon)
            .args([action, "test"])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{action} unexpectedly succeeded");
        assert!(
            error.contains(
                "To connect to this pod, use rumpelpod v9.8.7 2026-01-01 abcdef0 on the host."
            ),
            "{action}: {error}"
        );
    }
}
