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

pub fn record_workspace(repo: &Path) -> Result<()> {
    write_json(Path::new(WORKSPACE_FILE), &repo.to_path_buf())
}

fn primary_id() -> Result<Option<String>> {
    let bytes = match fs::read(WORKSPACE_FILE) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let repo: PathBuf = serde_json::from_slice(&bytes)?;
    repo_primary_id(&repo)
}

// Read gitfiles directly so bootstrap can find configuration in submodules
// and linked worktrees before repository setup has finished.
fn config_path(repo: &Path) -> Result<Option<PathBuf>> {
    let git = repo.join(".git");
    let metadata = match fs::metadata(&git) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let git = if metadata.is_dir() {
        git
    } else {
        let file = fs::read_to_string(&git)?;
        let value = file
            .strip_prefix("gitdir: ")
            .context("invalid pod gitfile")?
            .trim_end_matches(['\r', '\n']);
        repo.join(value)
    };
    let common = match fs::read_to_string(git.join("commondir")) {
        Ok(path) => git.join(path.trim_end_matches(['\r', '\n'])),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => git,
        Err(error) => return Err(error.into()),
    };
    Ok(Some(common.join("config")))
}

fn repo_primary_id(repo: &Path) -> Result<Option<String>> {
    let Some(config) = config_path(repo)? else {
        return Ok(None);
    };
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
    match fs::read(crate::pod_metadata::MANIFEST_PATH) {
        Ok(bytes) => {
            let manifest: crate::pod_metadata::Manifest = serde_json::from_slice(&bytes)?;
            Ok(manifest.creator_client == client.id)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Kubernetes bootstrap has no creation manifest.
            Ok(primary_id()?.map_or(client.primary, |id| id == client.id))
        }
        Err(error) => Err(error.into()),
    }
}

pub fn primary_route() -> Result<Option<RegisterClientRequest>> {
    for request in registrations()? {
        if is_primary(&request.client)? {
            return Ok(Some(request));
        }
    }
    Ok(None)
}

fn lock(exclusive: bool) -> Result<Flock<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open("/opt/rumpelpod/clients.lock")?;
    Flock::lock(
        file,
        if exclusive {
            FlockArg::LockExclusive
        } else {
            FlockArg::LockShared
        },
    )
    .map_err(|(_, error)| error.into())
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

pub(crate) fn git_config_value(repo: &Path, key: &str) -> Result<Option<String>> {
    let output = Command::new("git")
        .args(["config", "--local", "--get", key])
        .current_dir(repo)
        .output()?;
    match output.status.code() {
        Some(0) => Ok(Some(String::from_utf8(output.stdout)?.trim().to_string())),
        Some(1) => Ok(None),
        _ => Err(anyhow::anyhow!(
            "Reading pod Git configuration failed ({key})."
        )),
    }
}

pub fn register(repo: &Path, pod: &str, request: &RegisterClientRequest) -> Result<bool> {
    let _lock = lock(true)?;
    register_request_locked(repo, pod, request)
}

fn register_request_locked(
    repo: &Path,
    pod: &str,
    request: &RegisterClientRequest,
) -> Result<bool> {
    let request = resolve_registration_locked(request)?;
    validate_generation(&request)?;
    let primary = register_locked(repo, pod, &request, None)?;
    register_submodules_locked(repo, pod, &request)?;
    store_registration_locked(&request)?;
    Ok(primary)
}

pub fn refresh_capabilities(
    repo: &Path,
    pod: &str,
    capabilities: &crate::pod_metadata::ClientCapabilities,
) -> Result<()> {
    let _lock = lock(true)?;
    let mut request = registrations()?
        .into_iter()
        .find(|request| request.client.id == capabilities.id)
        .context("This checkout is not connected to the pod.")?;
    // Explicit sync can discover newly initialized submodules without replacing
    // the transport or accepting a new source identity or credential.
    if capabilities.generation < request.client.capabilities_generation {
        return Err(anyhow::anyhow!(
            "This checkout's connection state is out of date. Retry the command."
        ));
    }
    request.client.capabilities_generation = capabilities.generation;
    request.client.store_id.clone_from(&capabilities.store_id);
    request
        .client
        .submodule_stores
        .clone_from(&capabilities.submodule_stores);
    register_request_locked(repo, pod, &request)?;
    Ok(())
}

fn validate_generation(request: &RegisterClientRequest) -> Result<()> {
    let id = &request.client.id;
    if id.is_empty()
        || !id.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || request.client.store_id.is_empty()
        || !request
            .client
            .store_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
        || request.client.generation == 0
        || request.client.capabilities_generation == 0
    {
        return Err(anyhow::anyhow!("invalid client generation"));
    }
    let path = format!("/opt/rumpelpod/client-{id}.json");
    match fs::read(path) {
        Ok(bytes) => {
            let previous: RegisterClientRequest = serde_json::from_slice(&bytes)?;
            let same_transport = previous.base_url == request.base_url
                && previous.client.token == request.client.token
                && previous.client.source_token == request.client.source_token
                && previous.client.primary == request.client.primary;
            let same_capabilities = previous.client.store_id == request.client.store_id
                && previous.client.submodule_stores == request.client.submodule_stores;
            if previous.client.generation > request.client.generation
                || (previous.client.generation == request.client.generation && !same_transport)
                || previous.client.capabilities_generation > request.client.capabilities_generation
                || (previous.client.capabilities_generation
                    == request.client.capabilities_generation
                    && !same_capabilities)
            {
                return Err(anyhow::anyhow!(
                    "This checkout's connection state is out of date. Retry the command."
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn store_registration_locked(request: &RegisterClientRequest) -> Result<()> {
    validate_generation(request)?;
    let path = PathBuf::from(format!("/opt/rumpelpod/client-{}.json", request.client.id));
    write_json(&path, request)?;
    if is_primary(&request.client)? {
        let url = url::Url::parse(&request.base_url)?;
        crate::port_file::write_atomic(
            Path::new(crate::port_file::TUNNEL_PORT_FILE),
            url.port().context("client route has no port")?,
        )?;
    }
    Ok(())
}

pub fn store_bootstrap_route(request: &RegisterClientRequest) -> Result<()> {
    let _lock = lock(true)?;
    let request = resolve_registration_locked(request)?;
    store_registration_locked(&request)
}

// Reconnection restores the creator's route without granting another checkout
// access to source branches.
fn resolve_registration_locked(request: &RegisterClientRequest) -> Result<RegisterClientRequest> {
    let mut request = request.clone();
    if !is_primary(&request.client)? {
        request.client.source_token = None;
    }
    if let Some(previous) = registrations()?
        .into_iter()
        .find(|registered| registered.client.id == request.client.id)
    {
        // Tunnel startup can finish after an explicit sync refresh. Transport
        // admission must not discard capabilities published in the meantime.
        if previous.client.capabilities_generation > request.client.capabilities_generation {
            request.client.capabilities_generation = previous.client.capabilities_generation;
            request.client.store_id = previous.client.store_id;
            request.client.submodule_stores = previous.client.submodule_stores;
        }
    }
    Ok(request)
}

fn register_submodules_locked(
    repo: &Path,
    pod: &str,
    request: &RegisterClientRequest,
) -> Result<()> {
    for submodule in crate::gateway::try_detect_submodules(repo)? {
        let mut route = request.clone();
        let Some(store) = request.client.submodule_stores.get(&submodule.displaypath) else {
            let remote = format!("rumpelpod-client-{}", request.client.id);
            let path = repo.join(&submodule.displaypath);
            git_config(&path, &format!("remote.{remote}.url"), "PUSH_DISABLED")?;
            git_config(
                &path,
                &format!("remote.{remote}.rumpelpod-unavailable"),
                &format!(
                    "Initialize submodule '{}' in this checkout, then run rumpel list --sync.",
                    submodule.displaypath
                ),
            )?;
            continue;
        };
        route.client.store_id.clone_from(store);
        register_locked(
            &repo.join(&submodule.displaypath),
            pod,
            &route,
            Some(&submodule.displaypath),
        )?;
    }
    if is_primary(&request.client)? {
        crate::pod::git_setup::refresh_gateway_urls_impl(
            &crate::pod::git_setup::GitGatewayRefreshRequest {
                repo_path: repo.to_path_buf(),
                base_url: request.base_url.clone(),
                token: request
                    .client
                    .source_token
                    .clone()
                    .context("source credential missing")?,
            },
        )?;
    }
    Ok(())
}

fn register_locked(
    repo: &Path,
    pod: &str,
    request: &RegisterClientRequest,
    submodule: Option<&str>,
) -> Result<bool> {
    git_config(repo, "rumpelpod.pod-name", pod)?;
    let id = &request.client.id;
    let remote = format!("rumpelpod-client-{id}");
    // A failed configuration write must not publish a new URL alongside the
    // previous store's lock identity or LFS acknowledgments.
    git_config(
        repo,
        &format!("remote.{remote}.rumpelpod-unavailable"),
        "Client registration did not finish. Reconnect or run rumpel list --sync.",
    )?;
    let store_key = format!("remote.{remote}.rumpelpod-store");
    if git_config_value(repo, &store_key)?.is_some_and(|store| store != request.client.store_id) {
        // A replacement store has not acknowledged any of the old store's LFS
        // payloads, even if its route and checkout identity are unchanged.
        for name in refs(repo, &format!("refs/remotes/{remote}/"))?.keys() {
            Command::new("git")
                .args(["update-ref", "-d", name])
                .current_dir(repo)
                .success()?;
        }
    }
    let url = crate::git_http::repository_url(
        &request.base_url,
        submodule,
        Some(&request.client.store_id),
    )?;
    git_config(
        repo,
        &format!("http.{url}.extraHeader"),
        &format!("Authorization: Bearer {}", request.client.token),
    )?;
    git_config(repo, &format!("http.{url}.followRedirects"), "false")?;
    git_config(repo, &format!("remote.{remote}.url"), &url)?;
    git_config(repo, &format!("remote.{remote}.rumpelpod-client"), id)?;
    git_config(
        repo,
        &format!("remote.{remote}.rumpelpod-store"),
        &request.client.store_id,
    )?;
    // Git updates these tracking refs after a push. Only this destination's
    // acknowledged objects may justify skipping an LFS upload.
    git_config(
        repo,
        &format!("remote.{remote}.fetch"),
        &format!("+refs/rumpelpod/*:refs/remotes/{remote}/*"),
    )?;
    git_config(
        repo,
        &format!("remote.{remote}.push"),
        &format!("+refs/heads/*:refs/rumpelpod/*@{pod}"),
    )?;
    let primary = is_primary(&request.client)?;
    if primary {
        git_config(repo, "rumpelpod.primary-client", id)?;
        if git_config_value(repo, "rumpelpod.source-store")?.is_none() {
            git_config(repo, "rumpelpod.source-store", &request.client.store_id)?;
        }
    }
    // A previously unavailable submodule becomes usable only after its route
    // and destination identity have both been installed.
    git_config(repo, &format!("remote.{remote}.rumpelpod-unavailable"), "")?;
    Ok(primary)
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

fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("missing state directory")?)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub fn sync_workspace(repo: &Path, pod: &str, client_id: Option<&str>) -> Result<()> {
    let mut paths = vec![repo.to_path_buf()];
    paths.extend(
        crate::gateway::try_detect_submodules(repo)?
            .into_iter()
            .map(|sub| repo.join(sub.displaypath)),
    );
    let failures = std::thread::scope(|scope| {
        let workers: Vec<_> = paths
            .iter()
            .map(|path| (path, scope.spawn(move || sync(path, pod, client_id))))
            .collect();
        workers
            .into_iter()
            .filter_map(|(path, worker)| match worker.join() {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{}: {error:#}", path.display())),
                Err(_) => Some(format!("{}: delivery task panicked", path.display())),
            })
            .collect::<Vec<_>>()
    });
    if !failures.is_empty() {
        return Err(anyhow::anyhow!("{}", failures.join("\n")));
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
        .filter(|r| r.starts_with("rumpelpod-client-"))
        .collect();
    if targets.is_empty() {
        targets.push("rumpelpod");
    }
    if let Some(id) = client_id {
        targets.retain(|remote| remote.strip_prefix("rumpelpod-client-") == Some(id));
    }
    if targets.is_empty() {
        return Err(anyhow::anyhow!(
            "This checkout has no registered Git delivery route."
        ));
    }
    // A slow or offline recipient must not delay delivery to other checkouts.
    let failures = std::thread::scope(|scope| {
        let workers: Vec<_> = targets
            .into_iter()
            .map(|remote| (remote, scope.spawn(move || sync_target(repo, pod, remote))))
            .collect();
        workers
            .into_iter()
            .filter_map(|(remote, worker)| match worker.join() {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{remote}: {error:#}")),
                Err(_) => Some(format!("{remote}: delivery task panicked")),
            })
            .collect::<Vec<_>>()
    });
    if !failures.is_empty() {
        return Err(anyhow::anyhow!("{}", failures.join("\n")));
    }
    Ok(())
}

fn sync_target(repo: &Path, pod: &str, remote: &str) -> Result<()> {
    // Configuration and LFS acknowledgments must describe the same store for
    // the entire delivery, including while a capability refresh is waiting.
    let _registration = lock(false)?;
    let unavailable = Command::new("git")
        .args([
            "config",
            "--get",
            &format!("remote.{remote}.rumpelpod-unavailable"),
        ])
        .current_dir(repo)
        .output()?;
    match unavailable.status.code() {
        Some(0) => {
            let reason = String::from_utf8(unavailable.stdout)?;
            if !reason.trim().is_empty() {
                return Err(anyhow::anyhow!("{}", reason.trim()));
            }
        }
        Some(1) => {}
        _ => return Err(anyhow::anyhow!("Reading delivery availability failed.")),
    }
    let git_dir =
        fs::canonicalize(config_path(repo)?.context("pod repository is not initialized")?)?;
    let output = Command::new("git")
        .args([
            "config",
            "--get",
            &format!("remote.{remote}.rumpelpod-store"),
        ])
        .current_dir(repo)
        .output()?;
    let store = match output.status.code() {
        Some(0) => String::from_utf8(output.stdout)?.trim().to_string(),
        Some(1) if remote == "rumpelpod" => "bootstrap".to_string(),
        Some(1) => return Err(anyhow::anyhow!("Delivery destination identity is missing.")),
        _ => {
            return Err(anyhow::anyhow!(
                "Reading delivery destination identity failed."
            ))
        }
    };
    let hash = hex::encode(Sha256::digest(format!("{}:{store}", git_dir.display())));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(format!("/opt/rumpelpod/delivery-{hash}.lock"))?;
    // Linked worktrees can share destination refs through different routes.
    // Capture tips after the previous delivery to that store finishes, so
    // an older snapshot cannot overwrite a newer commit through another route.
    let _lock = Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, error)| error)?;
    let heads: BTreeMap<_, _> = refs(repo, "refs/heads/")?
        .into_iter()
        .map(|(name, oid)| (name.trim_start_matches("refs/heads/").to_string(), oid))
        .collect();
    let prefix = format!("refs/rumpelpod-delivery/{hash}/");
    for (name, _) in refs(repo, &prefix)? {
        if !heads.contains_key(name.strip_prefix(&prefix).expect("snapshot prefix")) {
            Command::new("git")
                .args(["update-ref", "-d", &name])
                .current_dir(repo)
                .success()?;
        }
    }
    for (branch, oid) in &heads {
        Command::new("git")
            .args(["update-ref", &format!("{prefix}{branch}"), oid])
            .current_dir(repo)
            .success()?;
    }
    let skip_lfs = crate::git::prepare_lfs_for_rumpelpod_push(repo, remote, &heads)?;
    let refspec = format!("+{prefix}*:refs/rumpelpod/*@{pod}");
    let output = Command::new("git")
        .env("GIT_LFS_SKIP_PUSH", if skip_lfs { "1" } else { "0" })
        .args(["push", "--force", "--prune", "--quiet", remote, &refspec])
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
        .env("GIT_HTTP_LOW_SPEED_TIME", "5")
        .current_dir(repo)
        .output()
        .context("delivering pod branches")?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let exists = heads.contains_key(pod);
    let shortcut = if exists {
        format!("+{prefix}{pod}:refs/rumpelpod/{pod}")
    } else {
        format!(":refs/rumpelpod/{pod}")
    };
    // A recipient can share refs with another worktree, so absence of our
    // tracking ref does not prove that its shortcut is already gone.
    let output = Command::new("git")
        .env("GIT_LFS_SKIP_PUSH", if skip_lfs { "1" } else { "0" })
        .env("LC_ALL", "C")
        .args(["push", "--quiet", remote, &shortcut])
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
        .env("GIT_HTTP_LOW_SPEED_TIME", "5")
        .current_dir(repo)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let absent =
            format!("error: unable to delete 'refs/rumpelpod/{pod}': remote ref does not exist");
        if exists || !stderr.lines().any(|line| line == absent) {
            return Err(anyhow::anyhow!("{}", stderr.trim()));
        }
    }
    Ok(())
}
