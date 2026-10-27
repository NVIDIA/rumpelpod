// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Git sync setup between host repo and pods.
//!
//! Pods access the host repository directly via the HTTP server.  The
//! server routes requests to the host repo's `.git` directory (or
//! submodule git dirs).
//!
//! This module used to manage an intermediate "gateway" bare repository
//! that sat between host and pods.  That indirection is gone, but the
//! module name stuck.  What remains is a mix of host-repo hook
//! installation, submodule detection, and git-dir resolution.  These
//! could move to `git.rs` (submodule / git-dir helpers) and `daemon.rs`
//! (host setup), at which point this module can be deleted.
//!
//! # Ref namespace
//!
//! Host branches live at their native `refs/heads/*`.  The current HEAD
//! commit is advertised by upload-pack from the checkout's private Git directory.
//! Legacy runtimes receive that HEAD through a virtual advertisement alias.
//!
//! Pod branches live under `refs/rumpelpod/`:
//! - `refs/rumpelpod/<branch>@<pod>` for each branch in a pod.
//! - `refs/rumpelpod/<pod>` as a convenience shortcut for the primary branch
//!   (where branch name == pod name).
//!
//! ## Access control
//!
//! A pre-receive hook on the host repo restricts pod writes:
//! - A pod identified by POD_NAME can only push to `refs/rumpelpod/*@<pod>`
//!   and `refs/rumpelpod/<pod>` (primary shortcut).
//! - Source credentials allow fetches. Delivery credentials cannot fetch.
//!
//! The pod name is determined server-side by the git HTTP server based on
//! the bearer token.  The server sets `POD_NAME` which hooks can trust.
//!
//! `git log rumpelpod/<pod>` and friends resolve to `refs/rumpelpod/<pod>`
//! via `gitrevisions(7)` shorthand rule 2 (`refs/<refname>`).

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use log::error;

use crate::async_command::AsyncCommandExt;
use crate::command_ext::CommandExt;

/// Info about a submodule discovered in the host repo.
pub struct SubmoduleInfo {
    /// Path relative to the top-level repo (includes parent prefixes for nested submodules).
    pub displaypath: String,
}

/// Ensure all submodules (including nested ones) are checked out on the host.
///
/// `git submodule foreach --recursive` can only enumerate submodules that are
/// already initialized and checked out. This function ensures that is the case.
///
/// WARNING: this resets submodule working trees to the commits recorded by
/// their parents, so only call it during initial setup.
pub async fn init_submodules_recursive(repo_path: &Path) -> Result<()> {
    if !repo_path.join(".gitmodules").exists() {
        return Ok(());
    }
    Command::new("git")
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
        ])
        .current_dir(repo_path)
        .success_async()
        .await
        .context("git submodule update --init --recursive failed")?;
    Ok(())
}

/// Discover initialized submodules when callers can continue after a failure.
/// Use try_detect_submodules when an empty result would change persistent state.
pub fn detect_submodules(repo_path: &Path) -> Vec<SubmoduleInfo> {
    match try_detect_submodules(repo_path) {
        Ok(submodules) => submodules,
        Err(error) => {
            error!("{error:#}");
            Vec::new()
        }
    }
}

/// Paths are relative to the root and sorted before their nested submodules.
pub fn try_detect_submodules(repo_path: &Path) -> Result<Vec<SubmoduleInfo>> {
    if !repo_path.join(".gitmodules").try_exists()? {
        return Ok(Vec::new());
    }
    let output = Command::new("git")
        .args([
            "submodule",
            "foreach",
            "--recursive",
            "--quiet",
            r#"printf '%s\0' "$displaypath""#,
        ])
        .current_dir(repo_path)
        .success()
        .context("listing initialized submodules")?;
    let paths = String::from_utf8(output).context("submodule paths are not UTF-8")?;
    if !paths.is_empty() && !paths.ends_with('\0') {
        return Err(anyhow::anyhow!("Invalid submodule path listing"));
    }
    let mut submodules: Vec<_> = paths
        .split_terminator('\0')
        .map(|path| SubmoduleInfo {
            displaypath: path.to_string(),
        })
        .collect();
    submodules.sort_by_key(|submodule| submodule.displaypath.matches('/').count());
    Ok(submodules)
}

/// Resolve the actual git directory for a worktree, handling gitlink files
/// used by absorbed submodules (where `.git` is a file containing
/// `gitdir: <path>` rather than a directory).
pub fn resolve_git_dir(path: &Path) -> Result<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .current_dir(path)
        .success()
        .context("git rev-parse --git-dir failed")?;
    let git_dir = String::from_utf8_lossy(&output).trim().to_string();
    let git_dir_path = PathBuf::from(&git_dir);
    if git_dir_path.is_absolute() {
        Ok(git_dir_path)
    } else {
        Ok(path.join(git_dir_path))
    }
}

/// Resolve git directories for all submodules, returning (displaypath, git_dir) pairs.
pub fn resolve_submodule_git_dirs(repo_path: &Path) -> Vec<(String, PathBuf)> {
    detect_submodules(repo_path)
        .into_iter()
        .filter_map(|sub| {
            let sub_workdir = repo_path.join(&sub.displaypath);
            let git_dir = resolve_git_dir(&sub_workdir).ok()?;
            // Canonicalize to get a stable absolute path.
            let git_dir = fs::canonicalize(&git_dir).unwrap_or(git_dir);
            Some((sub.displaypath, git_dir))
        })
        .collect()
}

/// Check if the given path is inside a git repository.
fn is_git_repo(path: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .current_dir(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Set up the host repo for pod access.
///
/// Initializes submodules on first call.  Idempotent.  If the
/// `repo_path` is not a git repository, this function does nothing.
pub async fn setup_gateway(repo_path: &Path) -> Result<()> {
    if !is_git_repo(repo_path) {
        return Ok(());
    }

    // Only init submodules on first call -- it resets working trees.
    // Use a marker file to detect subsequent calls.
    let marker = repo_path.join(".git/rumpelpod-submodules-initialized");
    if !marker.exists() {
        init_submodules_recursive(repo_path).await?;
        let _ = fs::write(&marker, "");
    }

    Ok(())
}

/// Prepare receive hooks without changing a repository's local hook policy.
/// Old installations placed managed shell fragments in user hook files. Only
/// those fragments are removed when encountered during preparation.
pub fn install_host_hooks(repo_path: &Path) -> Result<()> {
    if !is_git_repo(repo_path) {
        return Ok(());
    }
    receive_hooks(&resolve_git_dir(repo_path)?)?;
    for submodule in try_detect_submodules(repo_path)? {
        receive_hooks(&resolve_git_dir(&repo_path.join(submodule.displaypath))?)?;
    }
    Ok(())
}

pub(crate) struct ReceiveHooks {
    pub managed: PathBuf,
    pub user: PathBuf,
}

/// Git runs receiving hooks from the Git directory, including when the
/// repository has a worktree. Resolve relative core.hooksPath there before the
/// server overrides it for receive-pack.
pub(crate) fn receive_hooks(git_dir: &Path) -> Result<ReceiveHooks> {
    let git_dir = fs::canonicalize(git_dir)?;
    let user = Command::new("git")
        .arg("--git-dir")
        .arg(&git_dir)
        .args(["rev-parse", "--path-format=absolute", "--git-path", "hooks"])
        .current_dir(&git_dir)
        .success()
        .context("resolving configured Git hooks")?;
    let user = PathBuf::from(String::from_utf8(user)?.trim_end_matches(['\r', '\n']));
    let user_directory = match fs::metadata(&user) {
        Ok(metadata) => metadata.is_dir(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).context("reading configured hook directory"),
    };
    if user_directory {
        for name in ["pre-receive", "post-receive"] {
            remove_legacy_receive_block(&user.join(name))?;
        }
    }

    let database = crate::daemon::db::db_path()?;
    let managed = database
        .parent()
        .context("daemon state directory is missing")?
        .join("receive-hooks");
    fs::create_dir_all(&managed).context("creating managed receive hooks")?;
    for (name, arguments) in [
        ("pre-receive", "host-pre-receive"),
        (
            "post-receive",
            "host-post-receive --repo-path \"$RUMPELPOD_REF_REPO\"",
        ),
    ] {
        let contents = indoc::formatdoc! {r#"
            #!/bin/sh
            exec "$RUMPELPOD_HOOK_BINARY" git-hook {arguments} "$@"
        "#};
        write_managed_hook(&managed.join(name), &contents)?;
    }
    // These hooks have their own argument and streaming protocols. Delegate
    // them directly rather than consuming or reinterpreting their input.
    for name in [
        "update",
        "post-update",
        "reference-transaction",
        "push-to-checkout",
        "proc-receive",
    ] {
        let contents = indoc::formatdoc! {r#"
            #!/bin/sh
            hook="$RUMPELPOD_USER_HOOKS/{name}"
            export GIT_CONFIG_COUNT="$RUMPELPOD_USER_CONFIG_COUNT"
            unset RUMPELPOD_USER_HOOKS
            if [ -x "$hook" ]; then
                exec "$hook" "$@"
            fi
        "#};
        write_managed_hook(&managed.join(name), &contents)?;
    }
    Ok(ReceiveHooks { managed, user })
}

const HOST_HOOK_COMMENT_PREFIX: &str = "# Installed by rumpelpod (host";

/// Remove the managed fragments emitted by older installations, while leaving
/// the user's hook body intact. Image preparation uses the same cleanup because
/// the old fragments contain paths to binaries outside the container.
pub fn strip_host_hooks(content: &str) -> String {
    let mut result = Vec::new();
    let mut lines = content.lines();
    while let Some(line) = lines.next() {
        if line.trim().starts_with(HOST_HOOK_COMMENT_PREFIX) {
            lines.next();
        } else {
            result.push(line);
        }
    }
    let mut out = result.join("\n");
    if content.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn remove_legacy_receive_block(path: &Path) -> Result<()> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("reading configured receive hook"),
    };
    if !contents
        .windows(HOST_HOOK_COMMENT_PREFIX.len())
        .any(|window| window == HOST_HOOK_COMMENT_PREFIX.as_bytes())
    {
        return Ok(());
    }
    // The old shim was UTF-8 shell text. Leave binary user hooks untouched.
    let Ok(contents) = std::str::from_utf8(&contents) else {
        return Ok(());
    };
    let cleaned = strip_host_hooks(contents);
    if cleaned == contents {
        return Ok(());
    }
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || metadata.nlink() > 1 {
        let path = path.display();
        return Err(anyhow::anyhow!(
            "Remove the old rumpelpod block from linked hook {path} before reconnecting."
        ));
    }
    let has_user_code = cleaned
        .lines()
        .any(|line| !line.trim().is_empty() && !line.starts_with("#!"));
    if has_user_code {
        write_hook_atomically(path, cleaned.as_bytes(), metadata.permissions())?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn write_managed_hook(path: &Path, contents: &str) -> Result<()> {
    let previous = match fs::read(path) {
        Ok(previous) => Some(previous),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading managed receive hook"),
    };
    let intact = match fs::symlink_metadata(path) {
        Ok(metadata) => {
            metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.nlink() == 1
                && metadata.permissions().mode() & 0o777 == 0o755
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).context("reading managed hook metadata"),
    };
    if !intact || previous.as_deref() != Some(contents.as_bytes()) {
        write_hook_atomically(path, contents.as_bytes(), fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn write_hook_atomically(path: &Path, contents: &[u8], permissions: fs::Permissions) -> Result<()> {
    let directory = path.parent().context("hook path has no parent")?;
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    staged.write_all(contents)?;
    staged.as_file().set_permissions(permissions)?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::strip_host_hooks;

    #[test]
    fn legacy_receive_fragments_are_removed_without_changing_user_hooks() {
        let hook = indoc::indoc! {r#"
            #!/bin/sh
            # Installed by rumpelpod (host post-receive)
            /old/rumpel git-hook host-post-receive --repo-path /old/repo || printf warning
            cat > updates
            exit 0
            # Installed by rumpelpod (host pre-receive)
            exec /old/rumpel git-hook host-pre-receive "$@"
        "#};
        assert_eq!(strip_host_hooks(hook), "#!/bin/sh\ncat > updates\nexit 0\n");
    }
}
