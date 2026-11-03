// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::net::UnixListener;

/// The persistent lock is outside `sockets`, so startup cleanup cannot
/// unlink a lock another process is waiting to acquire.
pub(crate) struct DaemonSocketDir {
    path: PathBuf,
    _lock: File,
}

impl DaemonSocketDir {
    pub(super) fn acquire(control_socket: &Path) -> Result<Arc<Self>> {
        let absolute = std::path::absolute(control_socket)?;
        let parent = absolute.parent().context("daemon socket has no parent")?;
        let identity = fs::canonicalize(parent)?.join(
            absolute
                .file_name()
                .context("daemon socket has no filename")?,
        );
        let hash = hex::encode(Sha256::digest(identity.as_os_str().as_encoded_bytes()));
        let uid = nix::unistd::geteuid().as_raw();
        let root = PathBuf::from(format!("/tmp/rumpel-{uid}"));
        private_directory(&root, uid)?;
        let namespace = root.join(&hash[..32]);
        private_directory(&namespace, uid)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(namespace.join("owner.lock"))
            .context("opening daemon socket ownership lock")?;
        let metadata = lock.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != uid
            || metadata.permissions().mode() & 0o777 != 0o600
        {
            return Err(anyhow::anyhow!(
                "daemon socket ownership lock must be a private, user-owned regular file"
            ));
        }
        lock.try_lock()
            .context("daemon socket namespace is already owned by another daemon")?;

        let path = namespace.join("sockets");
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("removing stale daemon sockets"),
        }
        private_directory(&path, uid)?;
        Ok(Arc::new(Self { path, _lock: lock }))
    }

    pub(crate) fn bind_codex(self: &Arc<Self>) -> Result<(UnixListener, ProxySocketDir)> {
        let directory = tempfile::Builder::new()
            .prefix("codex-")
            .rand_bytes(6)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.path)
            .context("creating private Codex socket directory")?;
        let path = directory.path().join("proxy.sock");
        let canonical = fs::canonicalize(directory.path())?.join("proxy.sock");
        // Even the canonical /private/tmp spelling must fit macOS's 104-byte
        // sun_path, including its NUL. IDs never include unbounded user paths.
        if path.as_os_str().as_encoded_bytes().len() >= 104
            || canonical.as_os_str().as_encoded_bytes().len() >= 104
        {
            return Err(anyhow::anyhow!(
                "Codex socket path exceeds the macOS socket path limit"
            ));
        }
        let listener = UnixListener::bind(&path).context("binding Codex proxy socket")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok((
            listener,
            ProxySocketDir {
                directory,
                _owner: self.clone(),
            },
        ))
    }
}

/// Keep ownership locked until proxy tasks have stopped too. Their cleanup
/// cannot race a new daemon acquiring the same namespace.
pub(crate) struct ProxySocketDir {
    directory: tempfile::TempDir,
    _owner: Arc<DaemonSocketDir>,
}

impl ProxySocketDir {
    pub(crate) fn socket_path(&self) -> PathBuf {
        self.directory.path().join("proxy.sock")
    }

    pub(crate) fn close(self) -> std::io::Result<()> {
        self.directory.close()
    }
}

fn private_directory(path: &Path, uid: u32) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("creating daemon socket directory"),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.permissions().mode() & 0o777 != 0o700
    {
        let path = path.display();
        return Err(anyhow::anyhow!(
            "{path} must be a private, user-owned directory"
        ));
    }
    Ok(())
}
