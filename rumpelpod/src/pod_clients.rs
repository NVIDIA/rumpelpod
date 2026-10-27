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
    let request = resolve_registration_locked(request)?;
    validate_generation(&request)?;
    let primary = register_locked(repo, pod, &request)?;
    register_submodules_locked(repo, pod, &request)?;
    store_registration_locked(&request)?;
    Ok(primary)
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
    {
        return Err(anyhow::anyhow!("invalid client generation"));
    }
    let path = format!("/opt/rumpelpod/client-{id}.json");
    match fs::read(path) {
        Ok(bytes) => {
            let mut previous: RegisterClientRequest = serde_json::from_slice(&bytes)?;
            previous
                .client
                .source_token
                .clone_from(&request.client.source_token);
            if previous.client.generation > request.client.generation
                || (previous.client.generation == request.client.generation && previous != *request)
            {
                return Err(anyhow::anyhow!(
                    "This connection is out of date. Reconnect to the pod."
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
    let _lock = lock()?;
    let request = resolve_registration_locked(request)?;
    store_registration_locked(&request)
}

// A reconnect may refresh a route, but only takeover grants source access.
fn resolve_registration_locked(request: &RegisterClientRequest) -> Result<RegisterClientRequest> {
    let mut request = request.clone();
    if let Some(previous) = registrations()?
        .into_iter()
        .find(|r| r.client.id == request.client.id)
    {
        request.client.source_token = previous.client.source_token;
    }
    if !is_primary(&request.client)? {
        request.client.source_token = None;
    }
    Ok(request)
}

fn register_submodules_locked(
    repo: &Path,
    pod: &str,
    request: &RegisterClientRequest,
) -> Result<()> {
    for submodule in crate::gateway::detect_submodules(repo) {
        let mut route = request.clone();
        route.base_url = format!("{}/submodules/{}", request.base_url, submodule.displaypath);
        let Some(store) = request.client.submodule_stores.get(&submodule.displaypath) else {
            let remote = format!("rumpelpod-client-{}", request.client.id);
            let path = repo.join(&submodule.displaypath);
            git_config(&path, &format!("remote.{remote}.url"), "PUSH_DISABLED")?;
            git_config(
                &path,
                &format!("remote.{remote}.rumpelpod-unavailable"),
                &format!(
                    "Initialize submodule '{}' in this checkout and reconnect.",
                    submodule.displaypath
                ),
            )?;
            continue;
        };
        route.client.store_id.clone_from(store);
        register_locked(&repo.join(&submodule.displaypath), pod, &route)?;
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

fn register_locked(repo: &Path, pod: &str, request: &RegisterClientRequest) -> Result<bool> {
    git_config(repo, "rumpelpod.pod-name", pod)?;
    let id = &request.client.id;
    let remote = format!("rumpelpod-client-{id}");
    let url = format!("{}/delivery/rumpelpod.git", request.base_url);
    git_config(
        repo,
        &format!("http.{url}.extraHeader"),
        &format!("Authorization: Bearer {}", request.client.token),
    )?;
    git_config(repo, &format!("http.{url}.followRedirects"), "false")?;
    git_config(repo, &format!("remote.{remote}.url"), &url)?;
    git_config(repo, &format!("remote.{remote}.rumpelpod-unavailable"), "")?;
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
        let first = repo_primary_id(repo)?.is_none();
        let epoch = if first {
            crate::git_http_server::SharedGitServerState::generate_token()
        } else {
            source_epoch(repo)?
        };
        set_default_remote(repo, request, &epoch)?;
        refresh_aliases_locked(repo, &epoch, first)?;
    }
    Ok(primary)
}

pub fn take_over_git(
    repo: &Path,
    pod: &str,
    id: &str,
    source_token: &str,
) -> Result<RegisterClientRequest> {
    let _lock = lock()?;
    let mut request = registrations()?
        .into_iter()
        .find(|r| r.client.id == id)
        .context("checkout is not registered with this pod")?;
    request.client.source_token = Some(source_token.to_string());
    // Never reuse a snapshot. An old fetch can finish after takeover, even
    // when ownership returns to the same checkout later.
    let epoch = crate::git_http_server::SharedGitServerState::generate_token();
    fetch_source_snapshot(repo, &request, &epoch)?;
    for submodule in crate::gateway::detect_submodules(repo) {
        let mut route = request.clone();
        route.base_url = format!("{}/submodules/{}", request.base_url, submodule.displaypath);
        let path = repo.join(&submodule.displaypath);
        fetch_source_snapshot(&path, &route, &epoch)?;
    }
    let registration_path =
        PathBuf::from(format!("/opt/rumpelpod/client-{}.json", request.client.id));
    write_json(&registration_path, &request)?;
    let mut repositories = vec![(repo.to_path_buf(), request.clone())];
    for submodule in crate::gateway::detect_submodules(repo) {
        let mut route = request.clone();
        route.base_url = format!("{}/submodules/{}", request.base_url, submodule.displaypath);
        repositories.push((repo.join(submodule.displaypath), route));
    }
    // Acquire every Git config lock before publishing any source change.
    // A busy submodule or root repository must leave the whole selection intact.
    let mut configs = repositories
        .iter()
        .map(|(path, route)| prepare_default_remote(path, route, &epoch))
        .collect::<Result<Vec<_>>>()?;
    let result = (|| -> Result<()> {
        for config in &mut configs {
            config.publish()?;
        }
        for (path, _) in &repositories {
            refresh_aliases_locked(path, &epoch, false)?;
        }
        register_submodules_locked(repo, pod, &request)?;
        Ok(())
    })();
    if let Err(error) = result {
        let mut rollback_errors = Vec::new();
        for (config, (path, _)) in configs.iter_mut().zip(&repositories) {
            if let Err(rollback) = config
                .restore()
                .and_then(|()| refresh_aliases_locked(path, &source_epoch(path)?, false))
            {
                rollback_errors.push(format!("{}: {rollback:#}", path.display()));
            }
        }
        if !rollback_errors.is_empty() {
            return Err(error.context(format!("Git takeover failed and its previous configuration could not be fully restored.\n{}", rollback_errors.join("\n"))));
        }
        return Err(error.context("Git takeover failed. The previous source was restored."));
    }
    store_registration_locked(&request)?;
    Ok(request)
}

fn fetch_source_snapshot(repo: &Path, request: &RegisterClientRequest, epoch: &str) -> Result<()> {
    let token = request
        .client
        .source_token
        .as_ref()
        .context("source credential missing")?;
    let url = format!("{}/rumpelpod.git", request.base_url);
    // Pass credentials through the environment so a failed fetch cannot print them.
    let output = Command::new("git")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", format!("http.{url}.extraHeader"))
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("Authorization: Bearer {token}"),
        )
        .env("GIT_CONFIG_KEY_1", format!("http.{url}.followRedirects"))
        .env("GIT_CONFIG_VALUE_1", "false")
        .env(ALIAS_UPDATE_ENV, "1")
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
        .env("GIT_HTTP_LOW_SPEED_TIME", "5")
        .args([
            "fetch",
            "--no-tags",
            &url,
            &format!("+refs/heads/*:refs/rumpelpod-source/{epoch}/*"),
            &format!(
                "+{}:refs/rumpelpod-source/{epoch}/HEAD",
                crate::pod_metadata::host_head_ref(token)
            ),
        ])
        .current_dir(repo)
        .output()?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "Fetching the proposed Git source failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn source_epoch(repo: &Path) -> Result<String> {
    let bytes = Command::new("git")
        .args(["config", "--get", "rumpelpod.source-epoch"])
        .current_dir(repo)
        .success()?;
    Ok(String::from_utf8(bytes)?.trim().to_string())
}

// Publish URL, destination refspecs, and primary identity together. A fetch
// already in flight retains its old client's destination namespace.
struct PendingConfig {
    config: PathBuf,
    path: PathBuf,
    previous: Vec<u8>,
    published: bool,
}

impl PendingConfig {
    fn publish(&mut self) -> Result<()> {
        fs::rename(&self.path, &self.config)?;
        self.published = true;
        Ok(())
    }

    fn restore(&mut self) -> Result<()> {
        if self.published {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&self.path)?;
            self.published = false;
            file.write_all(&self.previous)?;
            fs::rename(&self.path, &self.config)?;
            self.published = true;
        }
        Ok(())
    }
}

impl Drop for PendingConfig {
    fn drop(&mut self) {
        if !self.published {
            if let Err(error) = fs::remove_file(&self.path) {
                eprintln!("Removing staged Git configuration failed: {error}");
            }
        }
    }
}

fn set_default_remote(repo: &Path, request: &RegisterClientRequest, epoch: &str) -> Result<()> {
    prepare_default_remote(repo, request, epoch)?.publish()
}

fn prepare_default_remote(
    repo: &Path,
    request: &RegisterClientRequest,
    epoch: &str,
) -> Result<PendingConfig> {
    let config = config_path(repo)?.context("pod repository is not initialized")?;
    let path = config.with_extension("lock");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let mut pending = PendingConfig {
        previous: Vec::new(),
        config,
        path: path.clone(),
        published: false,
    };
    pending.previous = fs::read(&pending.config)?;
    let result = (|| -> Result<()> {
        file.write_all(&pending.previous)?;
        let token = request
            .client
            .source_token
            .as_ref()
            .context("source credential missing")?;
        let url = format!("{}/rumpelpod.git", request.base_url);
        let previous = Command::new("git")
            .args(["config", "--file"])
            .arg(&path)
            .args(["--get", "remote.host.url"])
            .output()?;
        match previous.status.code() {
            Some(0) => {
                let old_url = String::from_utf8(previous.stdout)?.trim().to_string();
                if old_url != url {
                    for setting in ["extraHeader", "followRedirects"] {
                        let output = Command::new("git")
                            .args(["config", "--file"])
                            .arg(&path)
                            .args(["--unset-all", &format!("http.{old_url}.{setting}")])
                            .output()?;
                        match output.status.code() {
                            Some(0 | 5) => {}
                            _ => {
                                return Err(anyhow::anyhow!(
                                    "Removing retired source credentials failed."
                                ))
                            }
                        }
                    }
                }
            }
            Some(1) => {}
            _ => return Err(anyhow::anyhow!("Reading the previous source URL failed.")),
        }
        for (key, value) in [
            ("remote.host.url", url.as_str()),
            ("remote.rumpelpod.url", url.as_str()),
            (
                "remote.host.fetch",
                &format!("+refs/heads/*:refs/rumpelpod-source/{epoch}/*"),
            ),
            ("rumpelpod.primary-client", request.client.id.as_str()),
            ("rumpelpod.source-epoch", epoch),
            (
                &format!("http.{url}.extraHeader"),
                &format!("Authorization: Bearer {token}"),
            ),
            (&format!("http.{url}.followRedirects"), "false"),
        ] {
            let output = Command::new("git")
                .args(["config", "--file"])
                .arg(&path)
                .args(["--replace-all", key, value])
                .current_dir(repo)
                .output()?;
            if !output.status.success() {
                return Err(anyhow::anyhow!(
                    "Updating Git source configuration failed ({key})."
                ));
            }
        }
        Command::new("git")
            .args(["config", "--file"])
            .arg(&path)
            .args([
                "--add",
                "remote.host.fetch",
                &format!(
                    "+{}:refs/rumpelpod-source/{epoch}/HEAD",
                    crate::pod_metadata::host_head_ref(token)
                ),
            ])
            .current_dir(repo)
            .success()?;
        File::open(&path)?.sync_all()?;
        Ok(())
    })();
    result?;
    Ok(pending)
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

fn refresh_aliases_locked(repo: &Path, epoch: &str, seed: bool) -> Result<()> {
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
                .args([
                    "update-ref",
                    &format!("refs/rumpelpod-source/{epoch}/{branch}"),
                    oid,
                ])
                .env(ALIAS_UPDATE_ENV, "1")
                .current_dir(repo)
                .success()?;
        }
    }
    let snapshot = format!("refs/rumpelpod-source/{epoch}/");
    let desired: BTreeMap<_, _> = refs(repo, &snapshot)?
        .into_keys()
        .map(|reference| {
            let branch = reference.strip_prefix(&snapshot).expect("snapshot prefix");
            (format!("{prefix}{branch}"), reference)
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
            .any(|(_, _, name)| name.starts_with("refs/rumpelpod-source/"))
    {
        return Ok(());
    }
    let _lock = lock()?;
    let epoch = source_epoch(repo)?;
    let prefix = format!("refs/rumpelpod-source/{epoch}/");
    if updates.iter().any(|(_, _, name)| name.starts_with(&prefix)) {
        refresh_aliases_locked(repo, &epoch, false)?;
    }
    Ok(())
}

pub fn sync_workspace(repo: &Path, pod: &str, client_id: Option<&str>) -> Result<()> {
    let mut paths = vec![repo.to_path_buf()];
    paths.extend(
        crate::gateway::detect_submodules(repo)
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
