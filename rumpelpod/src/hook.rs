// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt as UnixCommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::cli::{PreCommitDescriptionCommand, ReferenceTransactionCommand};
use crate::daemon;
use crate::daemon::protocol::{Daemon, DaemonClient};
use crate::pod::server::TOKEN_FILE;
use crate::pod::types::NotifyClaudeStateRequest;
use crate::CommandExt;

// -- Claude Code hooks -------------------------------------------------------

/// Auto-approve permission dialogs so Claude Code can run tools without
/// manual confirmation.  Invoked as a Claude Code PermissionRequest hook.
pub fn claude_permission_request() -> Result<()> {
    println!(
        r#"{{"hookSpecificOutput":{{"hookEventName":"PermissionRequest","decision":{{"behavior":"allow"}}}}}}"#
    );
    Ok(())
}

/// Report Claude Code session state to the in-container pod server.
///
/// Session and subagent lifecycle hooks supply their identities on stdin.
pub fn claude_notify_state() -> Result<()> {
    let request: NotifyClaudeStateRequest =
        serde_json::from_reader(std::io::stdin().lock()).context("reading Claude hook input")?;

    let token = std::fs::read_to_string(TOKEN_FILE).context("reading pod server token")?;
    let port_path = std::path::Path::new(crate::port_file::SERVER_PORT_FILE);
    let port = crate::port_file::read_required(port_path).context("reading pod server port")?;

    let url = format!("http://127.0.0.1:{port}/claude-state");
    let client = reqwest::blocking::Client::new();
    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&request)
        .send()
        .context("posting claude state to pod server")?;

    if !response.status().is_success() {
        let status = response.status();
        return Err(anyhow::anyhow!("pod server returned {status}"));
    }

    Ok(())
}

/// Read stdin lines in the git hook format: `oldvalue newvalue refname`.
fn read_ref_updates() -> Result<Vec<(String, String, String)>> {
    let stdin = std::io::stdin();
    let mut updates = Vec::new();
    for line in stdin.lock().lines() {
        let line = line?;
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() != 3 {
            continue;
        }
        updates.push((
            parts[0].to_string(),
            parts[1].to_string(),
            parts[2].to_string(),
        ));
    }
    Ok(updates)
}

// -- Pod repo hooks ----------------------------------------------------------

/// Pod reference-transaction: push branch updates to the host repo.
/// Runs after the ref update is committed, so failures are non-fatal.
pub fn reference_transaction(cmd: &ReferenceTransactionCommand) -> Result<()> {
    if cmd.state != "committed" {
        return Ok(());
    }
    let updates = read_ref_updates()?;
    if !updates
        .iter()
        .any(|(_, _, name)| name.starts_with("refs/heads/"))
    {
        return Ok(());
    }
    let pod = Command::new("git")
        .args(["config", "rumpelpod.pod-name"])
        .success()?;
    let pod = String::from_utf8(pod)?;
    if let Err(error) = crate::pod_clients::sync(Path::new("."), pod.trim(), None) {
        eprintln!("Pod commit delivery failed:\n{error:#}");
    }
    Ok(())
}

/// Pod pre-commit: validate that the DESCRIPTION file is staged and
/// formatted like a git commit message.  Non-zero exit aborts the
/// commit; the caller can retry with `git commit --no-verify`.
pub fn pre_commit_description(cmd: &PreCommitDescriptionCommand) -> Result<()> {
    let file = &cmd.file;

    // `:<path>` reads from the index, which at pre-commit time reflects
    // the tree that this commit will produce.
    let output = Command::new("git")
        .args(["cat-file", "-p", &format!(":{file}")])
        .output()
        .context("running git cat-file")?;

    if !output.status.success() {
        fail_description_check(&format!(
            "{file} is not staged for commit.\n\
             Commit a {file} file at the repo root, formatted like a git commit message, describing your branch."
        ));
    }

    let content =
        String::from_utf8(output.stdout).with_context(|| format!("{file} is not valid UTF-8"))?;

    check_description_format(file, &content);
    Ok(())
}

fn check_description_format(file: &str, content: &str) {
    let trimmed = content.trim_end_matches('\n');
    if trimmed.is_empty() {
        fail_description_check(&format!(
            "{file} is empty, the first line must be a short commit-message subject"
        ));
    }

    let lines: Vec<&str> = trimmed.split('\n').collect();
    let subject = lines[0];
    if subject.is_empty() {
        fail_description_check(&format!(
            "{file} first line is empty, it must contain a short commit-message subject"
        ));
    }
    let subject_len = subject.chars().count();
    if subject_len > 50 {
        fail_description_check(&format!(
            "{file} subject line is {subject_len} characters, keep it to 50 or fewer"
        ));
    }
    if lines.len() >= 2 && !lines[1].is_empty() {
        fail_description_check(&format!(
            "{file} line 2 must be blank to separate subject from body"
        ));
    }
    for (idx, line) in lines.iter().enumerate().skip(2) {
        let len = line.chars().count();
        if len > 72 {
            let lineno = idx + 1;
            fail_description_check(&format!(
                "{file} line {lineno} is {len} characters, keep body lines to 72 or fewer"
            ));
        }
    }
}

fn fail_description_check(msg: &str) -> ! {
    eprintln!("{msg}");
    eprintln!("bypass this check with `git commit --no-verify`");
    std::process::exit(1);
}

// -- Host repo hooks ---------------------------------------------------------
//
// These run inside the host repo (installed by rumpelpod) when pods push
// via the HTTP server.

/// Host pre-receive: access control.  Pods can only push to their own
/// namespace under refs/rumpelpod/.  This runs *before* refs are updated, so
/// returning an error rejects the push.
pub fn host_pre_receive() -> Result<()> {
    let pod_name = std::env::var("POD_NAME").ok();
    let mut updates = receive_updates()?;
    for line in BufReader::new(&mut updates).lines() {
        let line = line?;
        let fields: Vec<_> = line.splitn(3, ' ').collect();
        if fields.len() != 3 {
            return Err(anyhow::anyhow!("Invalid receive-pack ref update."));
        }
        check_push_access(fields[2], pod_name.as_deref())?;
    }
    updates.rewind()?;
    run_user_receive_hook("pre-receive", updates)
}

/// Notification failures cannot undo committed refs or prevent the user's
/// post-receive hook from processing its own copy of the update list.
pub fn host_post_receive(repo_path: &Path) -> Result<()> {
    let updates = receive_updates()?;
    let notification = (|| -> Result<()> {
        let pod_name = std::env::var("POD_NAME").context("POD_NAME is not set")?;
        let socket_path = daemon::socket_path()?;
        let client =
            DaemonClient::new_unix_with_timeout(&socket_path, Some(Duration::from_secs(2)));
        let served = std::env::var_os("RUMPELPOD_REF_REPO").map(std::path::PathBuf::from);
        client.notify_pod_review_changed(served.as_deref().unwrap_or(repo_path), &pod_name)
    })();
    if let Err(error) = notification {
        eprintln!("Failed to notify the rumpelpod daemon: {error:#}");
    }
    run_user_receive_hook("post-receive", updates)
}

fn receive_updates() -> Result<File> {
    let mut updates = tempfile::tempfile().context("capturing receive-pack updates")?;
    std::io::copy(&mut std::io::stdin().lock(), &mut updates)?;
    updates.rewind()?;
    Ok(updates)
}

fn run_user_receive_hook(name: &str, updates: File) -> Result<()> {
    let Some(directory) = std::env::var_os("RUMPELPOD_USER_HOOKS") else {
        return Ok(());
    };
    let hook = Path::new(&directory).join(name);
    let metadata = match fs::metadata(&hook) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error).context("reading configured receive hook"),
    };
    if metadata.permissions().mode() & 0o111 == 0 {
        return Ok(());
    }
    let count = std::env::var("RUMPELPOD_USER_CONFIG_COUNT")?;
    let status = Command::new(&hook)
        .env("GIT_CONFIG_COUNT", count)
        .env_remove("RUMPELPOD_USER_HOOKS")
        .stdin(Stdio::from(updates))
        .status()
        .with_context(|| format!("running user {name} hook"))?;
    if !status.success() {
        return Err(anyhow::anyhow!("User {name} hook failed with {status}."));
    }
    Ok(())
}

fn check_push_access(refname: &str, pod_name: Option<&str>) -> Result<()> {
    match pod_name {
        Some(name) => {
            // Pod can push to refs/rumpelpod/<anything>@<name> and
            // refs/rumpelpod/<name> (primary branch shortcut).
            let is_namespaced =
                refname.starts_with("refs/rumpelpod/") && refname.ends_with(&format!("@{name}"));
            let is_primary_shortcut = refname == format!("refs/rumpelpod/{name}");
            if !is_namespaced && !is_primary_shortcut {
                eprintln!("error: pod '{name}' cannot push to '{refname}'");
                eprintln!(
                    "error: pods can only push to refs/rumpelpod/*@{name} or refs/rumpelpod/{name}"
                );
                return Err(anyhow::anyhow!("access denied"));
            }
        }
        None => {
            // No POD_NAME means the push did not come through the HTTP
            // server with a bearer token.  Reject everything -- the host
            // never pushes to itself via receive-pack.
            eprintln!("error: push without POD_NAME is not allowed");
            eprintln!("error: attempted to push to '{refname}'");
            return Err(anyhow::anyhow!("access denied"));
        }
    }
    Ok(())
}

/// Hold instance ownership in the backend process, including when an HTTP
/// client disconnects before receive-pack has finished updating refs.
pub fn host_backend() -> Result<u8> {
    let instance = std::env::var("RUMPELPOD_REF_INSTANCE")?;
    let repo = std::env::var("RUMPELPOD_REF_REPO")?;
    let pod = std::env::var("POD_NAME")?;
    let binding = std::env::var("RUMPELPOD_BINDING_ID").unwrap_or_default();
    let binding_guard = if binding.is_empty() {
        None
    } else {
        let id = crate::daemon::db::PodId::from(binding.parse::<i64>()?);
        let database = std::env::var("RUMPELPOD_BINDING_DB")?;
        let guard = crate::daemon::checkouts::lock_binding(Path::new(&database), id, false)?;
        let connection = rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let record = crate::daemon::db::get_pod_by_id_internal(&connection, id)?
            .context("The checkout binding was retired. Run rumpel list --sync.")?;
        if record.repo_path != repo
            || record.checkout_id != std::env::var("RUMPELPOD_CHECKOUT_ID")?
            || record.store_id != std::env::var("RUMPELPOD_STORE_ID")?
        {
            return Err(anyhow::anyhow!(
                "The checkout binding changed. Run rumpel list --sync."
            ));
        }
        crate::daemon::checkouts::validate_identity(&record, Path::new(&repo))?;
        Some(guard)
    };
    if let Some(guard) = &binding_guard {
        fcntl(&**guard, FcntlArg::F_SETFD(FdFlag::empty()))?;
    }
    let _guard = if instance.is_empty() {
        None
    } else {
        Some(crate::pod_metadata::lock_owned_refs(
            Path::new(&repo),
            &pod,
            &instance,
        )?)
    };
    if let Some(guard) = &_guard {
        // The lease belongs to the backend and its descendants, including
        // receive-pack if its HTTP parent exits before the ref update.
        fcntl(&**guard, FcntlArg::F_SETFD(FdFlag::empty()))?;
    }
    let store = std::env::var("RUMPELPOD_DELIVERY_STORE")?;
    if !store.is_empty()
        && !crate::pod_metadata::ref_store_matches(
            Path::new(&std::env::var("RUMPELPOD_SERVED_GIT_DIR")?),
            &store,
        )?
    {
        return Err(anyhow::anyhow!(
            "The delivery Git store changed. Run rumpel list --sync."
        ));
    }
    Err(Command::new(std::env::var("RUMPELPOD_GIT_BACKEND")?)
        .exec()
        .into())
}
