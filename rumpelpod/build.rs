// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

// These paths are relative to the package directory where Cargo runs build.rs.
const BUILD_INPUTS: &[&str] = &[
    ".",
    "../Cargo.toml",
    "../Cargo.lock",
    "../.cargo",
    "../rust-toolchain.toml",
];

fn git_output(args: &[&str]) -> String {
    git_output_with_paths(args, &[])
}

fn git_output_with_paths(args: &[&str], paths: &[&str]) -> String {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .args(paths)
        .output()
        .unwrap_or_else(|e| panic!("failed to run git {}: {e}", args.join(" ")));
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("non-UTF-8 git output")
        .trim()
        .to_string()
}

fn git_path(name: &str) -> PathBuf {
    PathBuf::from(git_output(&["rev-parse", "--git-path", name]))
}

fn watch(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
}

fn track_build_inputs() {
    // Explicit Git watches replace Cargo's default package scan. Keep the
    // package in the watch set so edits and new files update the dirty suffix.
    for path in BUILD_INPUTS {
        watch(Path::new(path));
    }
    watch(&git_path("HEAD"));
    // Staging a new source file moves it from ls-files into diff HEAD
    // without changing its contents or modification time.
    watch(&git_path("index"));

    // Reftable stores shared refs and the worktree's private HEAD in table stacks.
    let private_table = git_path("reftable/tables.list");
    if private_table
        .try_exists()
        .expect("checking for Git reftable")
    {
        watch(&private_table);
        let common = PathBuf::from(git_output(&["rev-parse", "--git-common-dir"]));
        watch(&common.join("reftable/tables.list"));
        return;
    }

    let active_ref = git_output(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    if active_ref != "HEAD" {
        let loose = git_path(&active_ref);
        if loose.try_exists().expect("checking for loose Git ref") {
            watch(&loose);
        } else {
            // Committing on a packed branch creates a loose ref. Watching a
            // missing file directly would make every build dirty in Cargo.
            watch(&git_path("refs/heads"));
        }
    }
    let tags = git_path("refs/tags");
    if tags.try_exists().expect("checking for loose Git tags") {
        watch(&tags);
    }
    let packed = git_path("packed-refs");
    if packed.try_exists().expect("checking for packed Git refs") {
        watch(&packed);
    }
}

fn main() {
    track_build_inputs();
    let commit = git_output(&["rev-parse", "HEAD"]);
    let date = git_output(&["log", "-1", "--format=%cd", "--date=short", "HEAD"]);

    let version = Command::new("git")
        .args(["describe", "--tags", "--exact-match", "HEAD"])
        .output()
        .expect("failed to run git describe");
    let version = if version.status.success() {
        String::from_utf8(version.stdout)
            .expect("non-UTF-8 git output")
            .trim()
            .to_string()
    } else {
        "v0.0.0".to_string()
    };

    let diff = git_output_with_paths(&["diff", "HEAD", "--"], BUILD_INPUTS);
    let untracked_list = git_output_with_paths(
        &["ls-files", "--others", "--exclude-standard", "--"],
        BUILD_INPUTS,
    );

    let dirty_suffix = if !diff.is_empty() || !untracked_list.is_empty() {
        let mut hasher = Sha256::new();
        hasher.update(diff.as_bytes());
        for path in untracked_list.lines() {
            hasher.update(path.as_bytes());
            if let Ok(contents) = std::fs::read(path) {
                hasher.update(&contents);
            }
        }
        let hash = hex::encode(hasher.finalize());
        format!("+{}", &hash[..40])
    } else {
        String::new()
    };

    println!("cargo:rustc-env=RUMPELPOD_BUILD_ID={commit}{dirty_suffix}");
    println!("cargo:rustc-env=RUMPELPOD_VERSION_INFO={version} {date} {commit}{dirty_suffix}");
}
