// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::Path;
use std::process::Command;

use indoc::indoc;
use tools::{cargo_cmd, CommandExt};

#[test]
fn incremental_build_tracks_the_checked_out_git_revision() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let tree = temp.path().join("tree");
    let target = temp.path().join("target");
    let app = repo.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir(repo.join(".cargo")).unwrap();
    fs::write(repo.join(".cargo/config.toml"), "").unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        indoc! {r#"
        [workspace]
        members = ["app"]
        resolver = "2"
    "#},
    )
    .unwrap();
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../rust-toolchain.toml"),
        repo.join("rust-toolchain.toml"),
    )
    .unwrap();
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../rumpelpod/build.rs"),
        app.join("build.rs"),
    )
    .unwrap();
    fs::write(
        app.join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "build-identity-probe"
            version = "0.1.0"
            edition = "2021"

            [build-dependencies]
            hex = "0.4"
            sha2 = "0.10"
        "#},
    )
    .unwrap();
    fs::write(
        app.join("src/main.rs"),
        r#"fn main() { println!("{}\n{}", env!("RUMPELPOD_BUILD_ID"), env!("RUMPELPOD_VERSION_INFO")); }"#,
    )
    .unwrap();
    cargo_cmd()
        .current_dir(&app)
        .args(["generate-lockfile", "--offline"])
        .success()
        .unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        let bytes = Command::new("git")
            .current_dir(cwd)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .success()
            .unwrap();
        String::from_utf8(bytes).unwrap().trim().to_owned()
    };
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-sm", "Initialize build probe"]);
    git(
        &repo,
        &["worktree", "add", "-b", "topic", tree.to_str().unwrap()],
    );
    git(&repo, &["pack-refs", "--all"]);

    let build = || {
        let bytes = cargo_cmd()
            .current_dir(tree.join("app"))
            .env("CARGO_TARGET_DIR", &target)
            .args(["run", "--offline", "--quiet"])
            .success()
            .unwrap();
        String::from_utf8(bytes).unwrap()
    };
    let first = git(&tree, &["rev-parse", "HEAD"]);
    assert_eq!(build().lines().next().unwrap(), first);

    // Absent loose refs must not force Cargo to rebuild an idle checkout.
    let output = cargo_cmd()
        .current_dir(tree.join("app"))
        .env("CARGO_TARGET_DIR", &target)
        .args(["build", "--offline", "--message-format=json"])
        .success()
        .unwrap();
    let binary = std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|message| message["target"]["name"] == "build-identity-probe")
        .unwrap();
    assert_eq!(binary["fresh"], true);

    // The first commit creates a loose branch ref. The second updates it.
    for _ in 0..2 {
        git(
            &tree,
            &[
                "commit",
                "--allow-empty",
                "-sm",
                "Advance revision without editing sources",
            ],
        );
        assert_eq!(
            build().lines().next().unwrap(),
            git(&tree, &["rev-parse", "HEAD"])
        );
    }
    git(&tree, &["checkout", "--detach", &first]);
    assert_eq!(build().lines().next().unwrap(), first);
    git(&tree, &["tag", "v1.2.3"]);
    assert!(build().lines().nth(1).unwrap().starts_with("v1.2.3 "));

    fs::write(
        tree.join(".cargo/config.toml"),
        "# modified workspace config",
    )
    .unwrap();
    assert!(build()
        .lines()
        .next()
        .unwrap()
        .starts_with(&format!("{first}+")));
    git(&tree, &["restore", ".cargo/config.toml"]);
    assert_eq!(build().lines().next().unwrap(), first);

    let new_file = tree.join("app/untracked");
    fs::write(&new_file, "first").unwrap();
    let dirty = build();
    assert!(dirty
        .lines()
        .next()
        .unwrap()
        .starts_with(&format!("{first}+")));
    fs::write(&new_file, "second").unwrap();
    let edited = build();
    assert_ne!(edited, dirty);
    git(&tree, &["add", "app/untracked"]);
    assert_ne!(build(), edited);
    git(&tree, &["restore", "--staged", "app/untracked"]);
    assert_eq!(build(), edited);
    fs::remove_file(&new_file).unwrap();
    assert_eq!(build().lines().next().unwrap(), first);
}
