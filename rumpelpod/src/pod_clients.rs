// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};

use crate::pod::types::RegisterClientRequest;
use crate::CommandExt;

pub const WORKSPACE_FILE: &str = "/opt/rumpelpod/workspace.json";
const ALIAS_UPDATE_ENV: &str = "RUMPELPOD_ALIAS_UPDATE";

fn primary_id() -> Result<Option<String>> {
    let bytes = match fs::read(WORKSPACE_FILE) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let repo: PathBuf = serde_json::from_slice(&bytes)?;
    repo_primary_id(&repo)
}

fn repo_primary_id(repo: &Path) -> Result<Option<String>> {
    let config = repo.join(".git/config");
    if !config.try_exists()? {
        return Ok(None);
    }
    let output = Command::new("git")
        .args(["config", "--file"])
        .arg(config)
        .args(["--get", "rumpelpod.primary-client"])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(Some(String::from_utf8(output.stdout)?.trim().to_string())),
        Some(1) => Ok(None),
        _ => Err(anyhow::anyhow!("reading pod primary client failed")),
    }
}

pub fn is_primary(client: &crate::pod_metadata::ClientRoute) -> Result<bool> {
    Ok(primary_id()?.map_or(client.primary, |id| id == client.id))
}

pub fn primary_route() -> Result<Option<RegisterClientRequest>> {
    for request in registrations()? {
        if is_primary(&request.client)? {
            return Ok(Some(request));
        }
    }
    Ok(None)
}

fn lock() -> Result<Flock<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open("/opt/rumpelpod/clients.lock")?;
    Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, error)| error.into())
}

pub fn registrations() -> Result<Vec<RegisterClientRequest>> {
    let mut clients = Vec::new();
    for entry in fs::read_dir("/opt/rumpelpod")? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("client-") && name.ends_with(".json") {
            clients.push(serde_json::from_reader(File::open(entry.path())?)?);
        }
    }
    Ok(clients)
}

fn git_config(repo: &Path, key: &str, value: &str) -> Result<()> {
    // Configuration may contain route credentials; do not include argv in errors.
    let output = Command::new("git")
        .args(["config", "--local", "--replace-all", key, value])
        .current_dir(repo)
        .output()?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "cannot update pod Git configuration ({key})"
        ));
    }
    Ok(())
}

pub fn register(repo: &Path, pod: &str, request: &RegisterClientRequest) -> Result<bool> {
    let _lock = lock()?;
    let primary = register_locked(repo, pod, request)?;
    register_submodules_locked(repo, pod, request)?;
    Ok(primary)
}

fn register_submodules_locked(
    repo: &Path,
    pod: &str,
    request: &RegisterClientRequest,
) -> Result<()> {
    for submodule in crate::gateway::detect_submodules(repo) {
        let mut route = request.clone();
        route.base_url = format!("{}/submodules/{}", request.base_url, submodule.displaypath);
        register_locked(&repo.join(&submodule.displaypath), pod, &route)?;
    }
    if is_primary(&request.client)? {
        crate::pod::git_setup::refresh_gateway_urls_impl(
            &crate::pod::git_setup::GitGatewayRefreshRequest {
                repo_path: repo.to_path_buf(),
                base_url: request.base_url.clone(),
                token: request.client.token.clone(),
            },
        )?;
    }
    Ok(())
}

fn register_locked(repo: &Path, pod: &str, request: &RegisterClientRequest) -> Result<bool> {
    for existing in registrations()? {
        if existing.client.id != request.client.id && existing.client.name == request.client.name {
            return Err(anyhow::anyhow!(
                "client name '{}' is already used by another checkout; set clientName",
                request.client.name
            ));
        }
    }
    let id = &request.client.id;
    let name = &request.client.name;
    if id.is_empty()
        || !id.bytes().all(|c| c.is_ascii_alphanumeric())
        || name.contains(['@', '/'])
        || !git2::Reference::is_valid_name(&format!("refs/host/{name}"))
    {
        return Err(anyhow::anyhow!("invalid client registration"));
    }
    let url = format!("{}/rumpelpod.git", request.base_url);
    let authorization = format!("Authorization: Bearer {}", request.client.token);
    git_config(repo, &format!("http.{url}.extraHeader"), &authorization)?;
    git_config(repo, &format!("http.{url}.followRedirects"), "false")?;
    for (remote, fetch) in [
        (
            format!("host@{name}"),
            format!("+refs/heads/*:refs/host/*@{name}"),
        ),
        (
            format!("rumpelpod@{name}"),
            format!("+refs/rumpelpod/*:refs/remotes/rumpelpod@{name}/*"),
        ),
    ] {
        let owner = Command::new("git")
            .args([
                "config",
                "--get",
                &format!("remote.{remote}.rumpelpod-client"),
            ])
            .current_dir(repo)
            .output()?;
        match owner.status.code() {
            Some(0) if String::from_utf8(owner.stdout)?.trim() == id => {}
            Some(0) => {
                return Err(anyhow::anyhow!(
                    "remote {remote} belongs to another checkout"
                ))
            }
            Some(1) => {
                let remotes = Command::new("git")
                    .arg("remote")
                    .current_dir(repo)
                    .success()?;
                if String::from_utf8(remotes)?.lines().any(|r| r == remote) {
                    return Err(anyhow::anyhow!(
                        "refusing to replace existing remote {remote}"
                    ));
                }
            }
            _ => return Err(anyhow::anyhow!("cannot inspect remote ownership")),
        }
        git_config(repo, &format!("remote.{remote}.rumpelpod-client"), id)?;
        git_config(repo, &format!("remote.{remote}.url"), &url)?;
        git_config(repo, &format!("remote.{remote}.fetch"), &fetch)?;
        if remote.starts_with("host@") {
            Command::new("git")
                .args([
                    "config",
                    "--add",
                    &format!("remote.{remote}.fetch"),
                    &format!("+refs/rumpelpod/host-head:refs/host/HEAD@{name}"),
                ])
                .current_dir(repo)
                .success()?;
            git_config(repo, &format!("remote.{remote}.pushurl"), "PUSH_DISABLED")?;
        } else {
            git_config(
                repo,
                &format!("remote.{remote}.push"),
                &format!("+refs/heads/*:refs/rumpelpod/*@{pod}"),
            )?;
        }
    }
    let first_primary = repo_primary_id(repo)?.is_none();
    let primary = is_primary(&request.client)?;
    if primary {
        set_default_remote(repo, request)?;
        refresh_aliases_locked(repo, name, first_primary)?;
    }
    Ok(primary)
}

pub fn make_primary(repo: &Path, pod: &str, id: &str) -> Result<RegisterClientRequest> {
    let request = registrations()?
        .into_iter()
        .find(|r| r.client.id == id)
        .context("client is not registered with this pod")?;
    // A fetch invokes the alias hook, which takes the client lock itself.
    let remote = format!("host@{}", request.client.name);
    Command::new("git")
        .args(["fetch", &remote])
        .current_dir(repo)
        .success()?;
    let _lock = lock()?;
    let current = registrations()?
        .into_iter()
        .find(|r| r.client.id == id)
        .context("client disappeared during primary selection")?;
    if current.base_url != request.base_url || current.client.token != request.client.token {
        return Err(anyhow::anyhow!(
            "client route changed during primary selection; retry"
        ));
    }
    set_default_remote(repo, &request)?;
    register_locked(repo, pod, &request)?;
    register_submodules_locked(repo, pod, &request)?;
    let url = url::Url::parse(&request.base_url)?;
    crate::port_file::write_atomic(
        Path::new(crate::port_file::TUNNEL_PORT_FILE),
        url.port().context("client tunnel has no port")?,
    )?;
    Ok(request)
}

// Publish URL, destination refspecs, and primary identity together. A fetch
// already in flight retains its old client's destination namespace.
fn set_default_remote(repo: &Path, request: &RegisterClientRequest) -> Result<()> {
    let config = crate::gateway::resolve_git_dir(repo)?.join("config");
    let path = config.with_extension("lock");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let result = (|| -> Result<()> {
        file.write_all(&fs::read(&config)?)?;
        let name = &request.client.name;
        let url = format!("{}/rumpelpod.git", request.base_url);
        for (key, value) in [
            ("remote.host.url", url.as_str()),
            ("remote.rumpelpod.url", url.as_str()),
            (
                "remote.host.fetch",
                &format!("+refs/heads/*:refs/host/*@{name}"),
            ),
            ("rumpelpod.primary-client", request.client.id.as_str()),
        ] {
            Command::new("git")
                .args(["config", "--file"])
                .arg(&path)
                .args(["--replace-all", key, value])
                .current_dir(repo)
                .success()?;
        }
        Command::new("git")
            .args(["config", "--file"])
            .arg(&path)
            .args([
                "--add",
                "remote.host.fetch",
                &format!("+refs/rumpelpod/host-head:refs/host/HEAD@{name}"),
            ])
            .current_dir(repo)
            .success()?;
        File::open(&path)?.sync_all()?;
        fs::rename(&path, &config)?;
        Ok(())
    })();
    if result.is_err() {
        if let Err(error) = fs::remove_file(&path) {
            eprintln!("removing failed Git configuration lock: {error}");
        }
    }
    result
}

fn refs(repo: &Path, prefix: &str) -> Result<BTreeMap<String, String>> {
    let bytes = Command::new("git")
        .args(["for-each-ref", "--format=%(refname) %(objectname)", prefix])
        .current_dir(repo)
        .success()?;
    String::from_utf8(bytes)?
        .lines()
        .map(|line| {
            let (name, oid) = line.split_once(' ').context("invalid Git ref listing")?;
            Ok((name.to_string(), oid.to_string()))
        })
        .collect()
}

fn refresh_aliases_locked(repo: &Path, client: &str, seed: bool) -> Result<()> {
    let canonical = fs::canonicalize(repo)?;
    let repo = canonical.as_path();
    let prefix = "refs/remotes/host/";
    let live = refs(repo, prefix)?;
    if seed {
        for (reference, oid) in &live {
            let branch = reference
                .strip_prefix(prefix)
                .context("unexpected host ref")?;
            Command::new("git")
                .args(["update-ref", &format!("refs/host/{branch}@{client}"), oid])
                .env(ALIAS_UPDATE_ENV, "1")
                .current_dir(repo)
                .success()?;
        }
    }
    let suffix = format!("@{client}");
    let desired: BTreeMap<_, _> = refs(repo, "refs/host/")?
        .into_keys()
        .filter_map(|reference| {
            let branch = reference
                .strip_prefix("refs/host/")?
                .strip_suffix(&suffix)?;
            if branch.contains('@') {
                return None;
            }
            Some((format!("{prefix}{branch}"), reference))
        })
        .collect();
    let hash = hex::encode(Sha256::digest(repo.as_os_str().as_encoded_bytes()));
    let aliases_file = PathBuf::from(format!("/opt/rumpelpod/aliases-{hash}.json"));
    let mut previous: Vec<String> = match fs::read(&aliases_file) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    previous.extend(live.into_keys());
    previous.sort();
    previous.dedup();
    let mut owned = previous.clone();
    owned.extend(desired.keys().cloned());
    owned.sort();
    owned.dedup();
    // Retain dangling and partially created names so pruning and retries can
    // remove them even when for-each-ref omits their missing targets.
    write_json(&aliases_file, &owned)?;
    for name in previous.into_iter().rev() {
        Command::new("git")
            .args(["update-ref", "--no-deref", "-d", &name])
            .env(ALIAS_UPDATE_ENV, "1")
            .current_dir(repo)
            .success()?;
    }
    for (name, target) in &desired {
        Command::new("git")
            .args(["symbolic-ref", name, target])
            .env(ALIAS_UPDATE_ENV, "1")
            .current_dir(repo)
            .success()?;
    }
    write_json(&aliases_file, &desired.into_keys().collect::<Vec<_>>())?;
    Ok(())
}

fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("missing state directory")?)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub fn refresh_aliases(repo: &Path, updates: &[(String, String, String)]) -> Result<()> {
    if std::env::var_os(ALIAS_UPDATE_ENV).is_some()
        || !updates
            .iter()
            .any(|(_, _, name)| name.starts_with("refs/host/"))
    {
        return Ok(());
    }
    let _lock = lock()?;
    if let Some(primary) = primary_route()? {
        let suffix = format!("@{}", primary.client.name);
        if updates.iter().any(|(_, _, name)| name.ends_with(&suffix)) {
            refresh_aliases_locked(repo, &primary.client.name, false)?;
        }
    }
    Ok(())
}

pub fn sync(repo: &Path, pod: &str, client_id: Option<&str>) -> Result<()> {
    let remotes = Command::new("git")
        .arg("remote")
        .current_dir(repo)
        .success()?;
    let remotes = String::from_utf8(remotes)?;
    let mut targets: Vec<_> = remotes
        .lines()
        .filter(|r| r.starts_with("rumpelpod@"))
        .collect();
    if targets.is_empty() {
        targets.push("rumpelpod");
    }
    let mut failures = Vec::new();
    let mut matched = false;
    for remote in targets {
        if let Some(id) = client_id {
            let owner = Command::new("git")
                .args([
                    "config",
                    "--get",
                    &format!("remote.{remote}.rumpelpod-client"),
                ])
                .current_dir(repo)
                .success()?;
            if String::from_utf8(owner)?.trim() != id {
                continue;
            }
        }
        matched = true;
        let skip_lfs = match crate::git::prepare_lfs_for_rumpelpod_push(repo, pod, remote) {
            Ok(skip) => skip,
            Err(error) => {
                failures.push(format!("{remote}: {error:#}"));
                continue;
            }
        };
        let refspec = format!("+refs/heads/*:refs/rumpelpod/*@{pod}");
        let output = Command::new("git")
            .env("GIT_LFS_SKIP_PUSH", if skip_lfs { "1" } else { "0" })
            .args(["push", "--force", "--prune", "--quiet", remote, &refspec])
            .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
            .env("GIT_HTTP_LOW_SPEED_TIME", "5")
            .current_dir(repo)
            .output()
            .context("synchronizing pod branches")?;
        if !output.status.success() {
            failures.push(format!(
                "{remote}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
            continue;
        }
        let branch = format!("refs/heads/{pod}");
        let exists = Command::new("git")
            .args(["show-ref", "--verify", "--quiet", &branch])
            .current_dir(repo)
            .status()?;
        let shortcut = match exists.code() {
            Some(0) => format!("+{branch}:refs/rumpelpod/{pod}"),
            Some(1) => {
                let output = Command::new("git")
                    .args([
                        "ls-remote",
                        "--exit-code",
                        remote,
                        &format!("refs/rumpelpod/{pod}"),
                    ])
                    .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
                    .env("GIT_HTTP_LOW_SPEED_TIME", "5")
                    .current_dir(repo)
                    .output()?;
                match output.status.code() {
                    Some(0) => format!(":refs/rumpelpod/{pod}"),
                    Some(2) => continue,
                    _ => {
                        failures.push(format!("{remote}: could not inspect primary shortcut"));
                        continue;
                    }
                }
            }
            _ => return Err(anyhow::anyhow!("checking primary branch failed")),
        };
        let output = Command::new("git")
            .env("GIT_LFS_SKIP_PUSH", if skip_lfs { "1" } else { "0" })
            .args(["push", "--quiet", remote, &shortcut])
            .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
            .env("GIT_HTTP_LOW_SPEED_TIME", "5")
            .current_dir(repo)
            .output()?;
        if !output.status.success() {
            failures.push(format!(
                "{remote}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    if !matched {
        return Err(anyhow::anyhow!("checkout has no registered Git route"));
    }
    if !failures.is_empty() {
        return Err(anyhow::anyhow!("{}", failures.join("; ")));
    }
    Ok(())
}
