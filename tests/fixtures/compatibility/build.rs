// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

#[path = "lib.rs"]
mod fixtures;

const BINARIES: [&str; 3] = [
    "rumpel-linux-amd64",
    "rumpel-linux-arm64",
    "rumpel-darwin-arm64",
];

fn main() -> Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=lib.rs");
    println!("cargo:rerun-if-changed=releases");
    for release in fixtures::releases() {
        let destination = release.directory();
        prepare_release(&destination, release.tag, release.sha256).with_context(|| {
            format!(
                "preparing {} release fixture {}",
                release.contract, release.tag
            )
        })?;
        for name in BINARIES {
            let path = destination.join(name);
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    Ok(())
}

fn prepare_release(destination: &Path, tag: &str, digest: &str) -> Result<()> {
    let directory = destination
        .parent()
        .context("missing release cache directory")?;
    fs::create_dir_all(directory)?;
    let lock = File::options()
        .create(true)
        .append(true)
        .open(directory.join(".lock"))?;
    lock.lock().context("locking release cache")?;
    let mut missing = Vec::new();
    if destination.try_exists()? {
        for name in BINARIES {
            let path = destination.join(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata)
                    if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 => {}
                Ok(_) => {
                    return Err(anyhow::anyhow!(
                        "expected an executable file at {}",
                        path.display()
                    ))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(name),
                Err(error) => return Err(error.into()),
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
    }

    // Publish the whole directory at once so an interrupted download or
    // extraction leaves the next run free to retry.
    let temp = tempfile::tempdir_in(directory)?;
    let archive = temp.path().join("release.tar.gz");
    let url =
        format!("https://github.com/NVIDIA/rumpelpod/releases/download/{tag}/rumpel-{tag}.tar.gz");
    eprintln!("Downloading {url}");
    let status = Command::new("curl")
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
        .status()
        .with_context(|| format!("downloading {url}"))?;
    if !status.success() {
        return Err(anyhow::anyhow!(
            "downloading {url}: curl exited with {status}"
        ));
    }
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
    if missing.is_empty() {
        fs::rename(staged, destination)?;
    } else {
        for name in missing {
            fs::rename(staged.join(name), destination.join(name))?;
        }
    }
    Ok(())
}
