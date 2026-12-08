// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

use indoc::indoc;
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

fn native_name() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "rumpel-linux-amd64",
        ("linux", "aarch64") => "rumpel-linux-arm64",
        ("macos", "aarch64") => "rumpel-darwin-arm64",
        target => panic!("unsupported test platform {target:?}"),
    }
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
        // A mismatched local client must fail before the deletion is admitted.
        let mismatch = pod_command(&repo, &daemon)
            .args(["delete", "--force", "--wait", "test"])
            .output()
            .unwrap();
        assert!(!mismatch.status.success());
        let error = String::from_utf8_lossy(&mismatch.stderr);
        assert!(
            error.contains(
                "Run `rumpel system-install` to replace the system daemon with this version."
            ),
            "{error}"
        );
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
        let daemon = TestDaemon::start(&home);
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
