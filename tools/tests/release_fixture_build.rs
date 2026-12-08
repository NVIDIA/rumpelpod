// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use indoc::indoc;
use tools::{cargo_cmd, CommandExt};

#[test]
fn compiling_tests_rejects_a_damaged_release_before_publication() {
    let repo = tempfile::tempdir().unwrap();
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let fixture_path = Path::new("tests/fixtures/compatibility");
    let dependency = repo.path().join(fixture_path);
    fs::create_dir_all(&dependency).unwrap();
    for name in ["Cargo.toml", "build.rs", "lib.rs", "releases"] {
        fs::copy(
            workspace.join(fixture_path).join(name),
            dependency.join(name),
        )
        .unwrap();
    }
    // Keep the build offline and exercise Cargo's normal dependency selection.
    fs::copy(workspace.join("Cargo.lock"), repo.path().join("Cargo.lock")).unwrap();
    fs::write(
        repo.path().join("Cargo.toml"),
        indoc! {r#"
        [workspace]
        members = ["app"]
        exclude = ["tests/fixtures/compatibility"]
        resolver = "2"
        "#},
    )
    .unwrap();
    let app = repo.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        indoc! {r#"
        [package]
        name = "fixture-consumer"
        version = "0.1.0"
        edition = "2021"
        [dev-dependencies]
        rumpelpod-release-fixtures = { path = "../tests/fixtures/compatibility" }
    "#},
    )
    .unwrap();
    fs::create_dir(app.join("src")).unwrap();
    fs::write(app.join("src/lib.rs"), "").unwrap();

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

    cargo_cmd()
        .args(["build", "--workspace", "--offline"])
        .current_dir(repo.path())
        .env("PATH", &path)
        .success()
        .unwrap();
    assert!(!repo.path().join("target/compatibility").exists());
    let result = cargo_cmd()
        .args(["test", "--no-run", "--offline"])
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
