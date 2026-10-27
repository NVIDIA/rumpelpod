// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use crate::CommandExt;

/// The released host/main baseline whose pods retain their original runtime.
pub const REVISION: &str = "e38ce3c9a1bdfffb91c92f49f6d023741d8afce7";

struct Checkout {
    root: PathBuf,
    path: PathBuf,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if let Err(error) = Command::new("git")
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .current_dir(&self.root)
            .success()
        {
            eprintln!("Removing legacy fixture checkout failed: {error:#}");
        }
    }
}

/// Build the old executable, not a mock of its protocol. Its separate target
/// directory keeps compatibility tests from replacing development binaries.
pub fn prepare(targets: &[(&str, &str)], native_name: &str, release: bool) -> Result<PathBuf> {
    let root = crate::repo_root()?;
    let target_dir = root.join("target");
    let profile = if release { "release" } else { "debug" };
    let cache = target_dir
        .join("compatibility")
        .join(REVISION)
        .join(profile);
    let build_target = target_dir
        .join("compatibility")
        .join(REVISION)
        .join("build");
    fs::create_dir_all(&cache)?;
    let missing: Vec<_> = targets
        .iter()
        .filter(|(_, name)| !cache.join(name).is_file())
        .collect();
    if !missing.is_empty() {
        let temporary = tempfile::tempdir().context("creating legacy fixture checkout")?;
        let path = temporary.path().join("checkout");
        Command::new("git")
            .args(["worktree", "add", "--detach"])
            .arg(&path)
            .arg(REVISION)
            .current_dir(&root)
            .success()
            .context("legacy compatibility tests need the host/main baseline in Git history")?;
        let checkout = Checkout {
            root: root.clone(),
            path,
        };
        for (triple, name) in missing {
            eprint!("Building legacy rumpel fixture for {triple}... ");
            let mut command = crate::cargo_cmd();
            command
                .args([
                    "build",
                    "--locked",
                    "-p",
                    "rumpelpod",
                    "--bin",
                    "rumpel",
                    "--target",
                    triple,
                ])
                .current_dir(&checkout.path)
                .env("CARGO_TARGET_DIR", &build_target);
            if release {
                command.arg("--release");
            }
            command
                .success()
                .context("building the legacy runtime fixture")?;
            let binary = build_target.join(triple).join(profile).join("rumpel");
            let staged = tempfile::NamedTempFile::new_in(&cache)?;
            fs::copy(binary, staged.path())?;
            staged.persist(cache.join(name))?;
            eprintln!("ok");
        }
        drop(checkout);
    }
    let executable = cache.join("rumpel");
    match fs::symlink_metadata(&executable) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            symlink(native_name, &executable)?
        }
        Err(error) => return Err(error.into()),
    }
    verify_revision(&executable)?;
    Ok(cache)
}

fn verify_revision(executable: &Path) -> Result<()> {
    let version = Command::new(executable).arg("--version").success()?;
    if !String::from_utf8(version)?.contains(REVISION) {
        return Err(anyhow::anyhow!(
            "Legacy fixture does not match its pinned revision."
        ));
    }
    Ok(())
}
