// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use indoc::indoc;
use nix::sys::signal::kill;
use nix::unistd::Pid;
use rumpelpod::CommandExt;

use super::common::{setup_codex_test_repo, CodexSession};
use crate::common::pod_command;

#[test]
fn codex_reauth_replaces_login_and_resumes_without_resetting_config() {
    let (home, repo, _executor, daemon) = setup_codex_test_repo();
    let mut first = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    first.wait_for_ready();
    first.send("What is the capital of France? Reply with just the city name, nothing else.");
    first.wait_for_with_timeout("Paris", Duration::from_secs(30));
    first.write_raw(b"stale-frontend-draft");
    first.wait_for("stale-frontend-draft");
    first.write_raw(&[0x01, b'd']);
    first.wait_for_exit();

    pod_command(&repo, &daemon)
        .args(["enter", "test", "--", "sh", "-c", indoc! {r#"
            set -eu
            cp "$HOME/.codex/app-server-daemon/daemon.pid" /tmp/reauth-old-pid
            printf '{"auth_mode":"apikey","OPENAI_API_KEY":"sk-stale-fixture"}' > "$HOME/.codex/auth.json"
            printf '\n# pod-owned-reauth-config\n' >> "$HOME/.codex/config.toml"
            cp "$HOME/.codex/config.toml" /tmp/reauth-old-config
            echo conversation-sentinel > "$HOME/.codex/reauth-history-sentinel"
        "#}])
        .success().expect("prepare stale credentials alongside native state");
    let mut reauth = CodexSession::spawn_named_with_rumpel_args(
        &repo,
        &daemon,
        home.path(),
        "test",
        &["reauth"],
        &[],
    );
    let screen = reauth.wait_for_with_timeout("Paris", Duration::from_secs(30));
    assert!(
        !screen.contains("stale-frontend-draft"),
        "old frontend was reused"
    );
    reauth.send("/exit");
    reauth.wait_for_exit();
    let credentials = pod_command(&repo, &daemon)
        .args(["enter", "test", "--", "sh", "-c", indoc! {r#"
            set -eu
            cmp "$HOME/.codex/config.toml" /tmp/reauth-old-config
            test "$(cat "$HOME/.codex/reauth-history-sentinel")" = conversation-sentinel
            test "$(cat "$HOME/.codex/app-server-daemon/daemon.pid")" != "$(cat /tmp/reauth-old-pid)"
            test "$(stat -c %a "$HOME/.codex/auth.json")" = 600
            cat "$HOME/.codex/auth.json"
        "#}])
        .success().expect("only authentication and native daemon process should change");
    let expected: serde_json::Value =
        serde_json::from_slice(&fs::read(home.path().join(".codex/auth.json")).unwrap()).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&credentials).unwrap(),
        expected
    );
}

#[test]
fn codex_reauth_rejects_missing_or_invalid_host_login_before_changes() {
    let (home, repo, _executor, daemon) = setup_codex_test_repo();
    let mut first = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    first.wait_for_ready();
    first.write_raw(b"preserved-frontend-draft");
    first.wait_for("preserved-frontend-draft");
    first.write_raw(&[0x01, b'd']);
    first.wait_for_exit();
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
            set -eu
            cp "$HOME/.codex/auth.json" /tmp/reauth-original-auth
            cp "$HOME/.codex/app-server-daemon/daemon.pid" /tmp/reauth-original-pid
        "#},
        ])
        .success()
        .expect("record login and daemon identity");
    let path = home.path().join(".codex/auth.json");
    fs::remove_file(&path).unwrap();
    for contents in [
        None,
        Some("{"),
        Some(r#"{"auth_mode":"apikey","OPENAI_API_KEY":""}"#),
    ] {
        if let Some(contents) = contents {
            fs::write(&path, contents).unwrap();
        }
        let mut failed = CodexSession::spawn_named_with_rumpel_args(
            &repo,
            &daemon,
            home.path(),
            "test",
            &["reauth"],
            &[],
        );
        failed.wait_for_with_timeout("codex login", Duration::from_secs(10));
        assert!(!failed.wait_for_exit().success());
    }
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
            set -eu
            cmp "$HOME/.codex/auth.json" /tmp/reauth-original-auth
            cmp "$HOME/.codex/app-server-daemon/daemon.pid" /tmp/reauth-original-pid
        "#},
        ])
        .success()
        .expect("failed host validation must not change pod state");
    let mut retained = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    retained.wait_for("preserved-frontend-draft");
}

#[test]
fn codex_reauth_recovers_logout_after_actionable_bootstrap_failure() {
    let (home, repo, _executor, daemon) = setup_codex_test_repo();
    let mut first = CodexSession::spawn_named(&repo, &daemon, home.path(), "logged-out", &[]);
    first.wait_for_ready();
    first.send("/exit");
    first.wait_for_exit();
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "logged-out",
            "--",
            "sh",
            "-c",
            indoc! {r#"
            set -eu
            /opt/rumpelpod/bin/codex app-server daemon stop
            rm "$HOME/.codex/auth.json"
        "#},
        ])
        .success()
        .expect("simulate a native logout while keeping initialization state");
    let mut failed = CodexSession::spawn_named(&repo, &daemon, home.path(), "logged-out", &[]);
    failed.wait_for_with_timeout("rumpel codex logged-out reauth", Duration::from_secs(30));
    assert!(!failed.wait_for_exit().success());
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "logged-out",
            "--",
            "sh",
            "-c",
            "test ! -e \"$HOME/.codex/auth.json\"",
        ])
        .success()
        .expect("ordinary attachment must preserve native logout");
    let mut recovered = CodexSession::spawn_named_with_rumpel_args(
        &repo,
        &daemon,
        home.path(),
        "logged-out",
        &["reauth"],
        &[],
    );
    recovered.wait_for_ready();
}

#[test]
fn codex_reauth_propagates_native_stop_failure_without_overwriting_login() {
    let (home, repo, _executor, daemon) = setup_codex_test_repo();
    let mut first = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    first.wait_for_ready();
    first.send("/exit");
    first.wait_for_exit();
    pod_command(&repo, &daemon)
        .args(["enter", "test", "--", "sh", "-c", indoc! {r#"
            set -eu
            cp "$HOME/.codex/auth.json" /tmp/reauth-original-auth
            mv /opt/rumpelpod/bin/codex /opt/rumpelpod/bin/codex-original
            printf '#!/bin/sh\necho native-stop-fixture-failure >&2\nexit 42\n' > /opt/rumpelpod/bin/codex
            chmod +x /opt/rumpelpod/bin/codex
        "#}]).success().expect("inject a native lifecycle failure");
    fs::write(
        home.path().join(".codex/auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-replacement-fixture"}"#,
    )
    .unwrap();
    let mut failed = CodexSession::spawn_named_with_rumpel_args(
        &repo,
        &daemon,
        home.path(),
        "test",
        &["reauth"],
        &[],
    );
    failed.wait_for_with_timeout("native-stop-fixture-failure", Duration::from_secs(30));
    assert!(!failed.wait_for_exit().success());
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
            set -eu
            cmp "$HOME/.codex/auth.json" /tmp/reauth-original-auth
            mv /opt/rumpelpod/bin/codex-original /opt/rumpelpod/bin/codex
        "#},
        ])
        .success()
        .expect("a failed stop must leave credentials unchanged and shell access working");
}

#[test]
fn codex_recovery_auth_failure_terminates_attached_frontend() {
    recovery_auth_failure_retires_frontend(false);
}

#[test]
fn codex_recovery_auth_failure_terminates_detached_frontend() {
    recovery_auth_failure_retires_frontend(true);
}

fn recovery_auth_failure_retires_frontend(detached: bool) {
    let (home, repo, _executor, daemon) = setup_codex_test_repo();
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "--create",
            "test",
            "--",
            "/opt/rumpelpod/bin/codex",
            "--version",
        ])
        .success()
        .expect("install native Codex before wrapping the host frontend");
    let codex = daemon.bin_dir.join("codex");
    fs::rename(&codex, daemon.bin_dir.join("real-codex")).unwrap();
    // Produce the exhausted frontend's terminal state on demand, avoiding a
    // real 120-second outage while keeping the native bootstrap/auth protocol.
    fs::write(
        &codex,
        indoc! {r#"
        #!/bin/sh
        set -eu
        if [ "${1-}" != --remote ]; then
            exec "${0%/*}/real-codex" "$@"
        fi
        echo $$ > "$0.pid"
        printf 'fixture frontend ready\n'
        while [ ! -e "$0.trigger" ]; do /bin/sleep 0.05; done
        printf '\033[2J\033[2;1HReconnect failed\033[4;1H\342\200\272 draft\033[6;1H quit\033[4;8H'
        exec /bin/sleep 60
    "#},
    )
    .unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
    let mut session = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    session.wait_for_with_timeout("fixture frontend ready", Duration::from_secs(30));
    let pid: i32 = fs::read_to_string(codex.with_extension("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    if detached {
        session.write_raw(&[0x01, b'd']);
        assert!(session.wait_for_exit().success());
    }
    pod_command(&repo, &daemon)
        .args([
            "enter",
            "test",
            "--",
            "sh",
            "-c",
            indoc! {r#"
            set -eu
            /opt/rumpelpod/bin/codex app-server daemon stop
            rm "$HOME/.codex/auth.json"
        "#},
        ])
        .success()
        .expect("invalidate pod login after the frontend's successful bootstrap");
    fs::write(codex.with_extension("trigger"), "").unwrap();
    if !detached {
        session.wait_for_with_timeout("rumpel codex test reauth", Duration::from_secs(30));
        assert!(!session.wait_for_exit().success());
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match kill(Pid::from_raw(pid), None) {
            Err(nix::errno::Errno::ESRCH) => break,
            Ok(()) => {}
            Err(error) => panic!("checking exhausted frontend: {error}"),
        }
        assert!(
            Instant::now() < deadline,
            "exhausted frontend survived auth failure"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    fs::rename(daemon.bin_dir.join("real-codex"), &codex).unwrap();
    let mut retry = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    retry.wait_for_with_timeout("rumpel codex test reauth", Duration::from_secs(30));
    assert!(!retry.wait_for_exit().success());
    let mut recovered = CodexSession::spawn_named_with_rumpel_args(
        &repo,
        &daemon,
        home.path(),
        "test",
        &["reauth"],
        &[],
    );
    recovered.wait_for_ready();
}
