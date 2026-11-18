// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tools::CommandExt;

const RELEASES: &str = include_str!("../../../../rumpelpod/tests/fixtures/compatibility/releases");
const BINARIES: [&str; 3] = [
    "rumpel-linux-amd64",
    "rumpel-linux-arm64",
    "rumpel-darwin-arm64",
];

pub(super) fn prewarm() -> Result<()> {
    let cache = tools::repo_root()?.join("target/compatibility/releases");
    for line in RELEASES
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let mut fields = line.split_whitespace();
        let (Some(_contract), Some(tag), Some(digest), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(anyhow::anyhow!("invalid compatibility fixture: {line}"));
        };
        prepare_release(&cache, tag, digest)
            .with_context(|| format!("preparing release fixture {tag}"))?;
    }
    Ok(())
}

fn prepare_release(cache: &Path, tag: &str, digest: &str) -> Result<()> {
    let directory = cache.join(tag);
    fs::create_dir_all(&directory)?;
    let lock = File::options()
        .create(true)
        .append(true)
        .open(directory.join(".lock"))?;
    lock.lock().context("locking release cache")?;
    let destination = directory.join(digest);
    if destination.try_exists()? {
        for name in BINARIES {
            let metadata = fs::symlink_metadata(destination.join(name)).with_context(|| {
                format!("incomplete release cache at {}", destination.display())
            })?;
            if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
                return Err(anyhow::anyhow!(
                    "expected executable {name} in {}",
                    destination.display()
                ));
            }
        }
        return Ok(());
    }

    // Publish the whole directory at once so an interrupted download or
    // extraction leaves the next run free to retry.
    let temp = tempfile::tempdir_in(&directory)?;
    let archive = temp.path().join("release.tar.gz");
    let url =
        format!("https://github.com/NVIDIA/rumpelpod/releases/download/{tag}/rumpel-{tag}.tar.gz");
    eprintln!("Downloading {url}");
    Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--retry",
            "2",
            "--output",
        ])
        .arg(&archive)
        .arg(&url)
        .success()
        .with_context(|| format!("downloading {url}"))?;
    let mut hash = Sha256::new();
    io::copy(&mut File::open(&archive)?, &mut hash)?;
    if hex::encode(hash.finalize()) != digest {
        return Err(anyhow::anyhow!("SHA-256 mismatch for {url}"));
    }

    let staged = temp.path().join("bin");
    fs::create_dir(&staged)?;
    let mut bundle = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?));
    for entry in bundle.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        let Some(name) = BINARIES.iter().find(|name| path == Path::new(name)) else {
            continue;
        };
        if !entry.header().entry_type().is_file() {
            return Err(anyhow::anyhow!(
                "expected a regular executable for {tag}/{name}"
            ));
        }
        let mut output = File::create_new(staged.join(name))?;
        io::copy(&mut entry, &mut output)?;
        output.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    for name in BINARIES {
        if !staged.join(name).try_exists()? {
            return Err(anyhow::anyhow!("missing {name} in {url}"));
        }
    }
    fs::rename(staged, destination)?;
    Ok(())
}
