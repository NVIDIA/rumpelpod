// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rumpelpod::CommandExt;

use super::common::{setup_codex_test_repo, CodexSession};
use crate::common::pod_command;

#[test]
fn codex_frontend_uses_private_unix_socket() {
    let (home, repo, _executor, daemon) = setup_codex_test_repo();
    // Install the real package before wrapping only the host frontend. The
    // wrapper records the endpoint while the real TUI exercises its transport.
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
        .expect("install the real Codex package in the pod");
    let codex = daemon.bin_dir.join("codex");
    fs::rename(&codex, daemon.bin_dir.join("real-codex")).expect("move Codex symlink");
    fs::write(
        &codex,
        indoc::indoc! {r#"
            #!/bin/sh
            set -eu
            if [ "${1-}" = --remote ]; then
                printf '%s\n' "$@" > "$0.args"
            fi
            exec "${0%/*}/real-codex" "$@"
        "#},
    )
    .expect("write frontend wrapper");
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).expect("chmod wrapper");

    let mut session = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    session.wait_for_ready();
    let args = fs::read_to_string(codex.with_extension("args")).expect("read frontend args");
    let args: Vec<_> = args.lines().collect();
    assert_eq!(args[0], "--remote");
    let socket = PathBuf::from(args[1].strip_prefix("unix://").expect("Unix endpoint"));
    assert!(!args.contains(&"--remote-auth-token-env"));
    assert!(socket.is_absolute());
    assert!(fs::metadata(&socket)
        .expect("socket metadata")
        .file_type()
        .is_socket());
    assert_eq!(
        fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let directory = socket.parent().expect("private socket directory");
    assert_eq!(
        fs::metadata(directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // Canonicalization adds /private on macOS. Both spellings must fit its
    // sockaddr_un.sun_path, including the trailing NUL byte.
    assert!(socket.as_os_str().as_encoded_bytes().len() < 104);
    assert!(
        fs::canonicalize(&socket)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes()
            .len()
            < 104
    );

    session.write_raw(&[0x01, b'd']);
    session.wait_for_exit();
    assert!(socket.try_exists().expect("socket survives detach"));
    let mut reattached = CodexSession::spawn(&repo, &daemon, home.path(), &[]);
    reattached.wait_for("Permissions:");
    reattached.send_with_timeout("/status", Duration::from_secs(10));
    reattached.wait_for("Permissions:");
    reattached.write_raw(&[0x01, b'd']);
    reattached.wait_for_exit();

    pod_command(&repo, &daemon)
        .args(["delete", "--force", "--wait", "test"])
        .success()
        .expect("delete pod");
    let deadline = Instant::now() + Duration::from_secs(5);
    while directory.try_exists().expect("check socket cleanup") {
        assert!(
            Instant::now() < deadline,
            "proxy directory survived deletion"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
