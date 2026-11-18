// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use indoc::indoc;
use tools::CommandExt;

#[test]
fn prewarm_rejects_a_damaged_release_before_publication() {
    let repo = tempfile::tempdir().unwrap();
    Command::new("git")
        .arg("init")
        .current_dir(repo.path())
        .success()
        .unwrap();
    let curl = repo.path().join("curl");
    fs::write(
        &curl,
        indoc! {r#"
        #!/bin/sh
        set -eu
        while [ "$1" != "--output" ]; do shift; done
        printf 'damaged download' > "$2"
    "#},
    )
    .unwrap();
    fs::set_permissions(curl, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(repo.path().to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_xtest"))
        .arg("--prewarm-releases")
        .current_dir(repo.path())
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(!result.status.success());
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(error.contains("SHA-256 mismatch"), "{error}");
    let releases = repo.path().join("target/compatibility/releases");
    for tag in fs::read_dir(releases).unwrap() {
        for entry in fs::read_dir(tag.unwrap().path()).unwrap() {
            assert_eq!(entry.unwrap().file_name(), ".lock");
        }
    }
}
