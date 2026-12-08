// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};

use crate::daemon::db::PodProtocol;
use crate::pod::types::RegisterClientRequest;

pub const WORKSPACE_FILE: &str = "/opt/rumpelpod/workspace.json";

const PROTOCOL_FILE: &str = "/opt/rumpelpod/tunnel-protocol";

pub(crate) fn tunnel_protocol() -> Result<PodProtocol> {
    match fs::read_to_string(PROTOCOL_FILE)?.as_str() {
        "single" => Ok(PodProtocol::Legacy),
        "multi" => Ok(PodProtocol::MultiClient),
        other => Err(anyhow::anyhow!("unknown tunnel protocol '{other}'")),
    }
}

/// A single-client tunnel owns the shared gateway port. It must never replace a
/// multiclient pod's primary route, including while the server is restarting.
pub(crate) fn bind_tunnel_protocol(protocol: PodProtocol) -> Result<()> {
    let path = Path::new(PROTOCOL_FILE);
    if !path.try_exists()? {
        if protocol == PodProtocol::Legacy
            && (Path::new(crate::pod_metadata::MANIFEST_PATH).try_exists()?
                || !registrations()?.is_empty())
        {
            return Err(anyhow::anyhow!("This pod requires a multiclient tunnel."));
        }
        let mut file = tempfile::NamedTempFile::new_in("/opt/rumpelpod")?;
        file.write_all(match protocol {
            PodProtocol::Legacy => b"single",
            PodProtocol::MultiClient => b"multi",
        })?;
        if let Err(error) = file.persist_noclobber(path) {
            if error.error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
    }
    if tunnel_protocol()? != protocol {
        return Err(anyhow::anyhow!(
            "This pod was created with a different tunnel protocol."
        ));
    }
    Ok(())
}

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
    let repository = match git2::Repository::open(repo) {
        Ok(repository) => repository,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    optional_config(&repository.config()?, "rumpelpod.primary-client")
}

fn optional_config(config: &git2::Config, key: &str) -> Result<Option<String>> {
    match config.get_string(key) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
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

pub fn register(repo: &Path, pod: &str, request: &RegisterClientRequest) -> Result<bool> {
    // Discovery may run Git. Finish it before taking the local publication guard.
    let mut repositories = vec![(repo.to_path_buf(), None)];
    repositories.extend(
        crate::gateway::try_detect_submodules(repo)?
            .into_iter()
            .map(|sub| (repo.join(&sub.displaypath), Some(sub.displaypath))),
    );
    publish(request, &repositories, pod)
}

pub fn refresh_capabilities(
    repo: &Path,
    pod: &str,
    capabilities: &crate::pod_metadata::ClientCapabilities,
) -> Result<()> {
    let mut request = registrations()?
        .into_iter()
        .find(|request| request.client.id == capabilities.id)
        .context("This checkout is not connected to the pod.")?;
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
    register(repo, pod, &request)?;
    Ok(())
}

fn publish(
    request: &RegisterClientRequest,
    repositories: &[(PathBuf, Option<String>)],
    pod: &str,
) -> Result<bool> {
    let primary = is_primary(&request.client)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open("/opt/rumpelpod/clients.lock")?;
    // Only local publication is serialized. A competing publisher retries;
    // neither an unavailable tunnel nor Git hooks can hold up registration.
    let _guard = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| {
        anyhow::anyhow!("Client registration is busy. Retry the command. ({error})")
    })?;
    let request = resolve_registration(request)?;
    validate_generation(&request)?;
    for (repo, submodule) in repositories {
        configure(repo, pod, &request, submodule.as_deref(), primary)?;
    }
    write_json(
        &PathBuf::from(format!("/opt/rumpelpod/client-{}.json", request.client.id)),
        &request,
    )?;
    if primary {
        let url = url::Url::parse(&request.base_url)?;
        crate::port_file::write_atomic(
            Path::new(crate::port_file::TUNNEL_PORT_FILE),
            url.port().context("client route has no port")?,
        )?;
    }
    Ok(primary)
}

pub fn store_bootstrap_route(request: &RegisterClientRequest) -> Result<()> {
    publish(request, &[], "")?;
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

// Reconnection restores the creator's route without granting another checkout
// access to source branches.
fn resolve_registration(request: &RegisterClientRequest) -> Result<RegisterClientRequest> {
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

fn set_remote_url(config: &mut git2::Config, key: &str, url: &str) -> Result<()> {
    if let Some(old) = optional_config(config, key)?.filter(|old| old != url) {
        // A retired port may belong to an unrelated server after reconnect.
        for setting in ["extraHeader", "followRedirects"] {
            match config.remove(&format!("http.{old}.{setting}")) {
                Ok(()) => {}
                Err(error) if error.code() == git2::ErrorCode::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    config.set_str(key, url)?;
    Ok(())
}

fn configure(
    repo: &Path,
    pod: &str,
    request: &RegisterClientRequest,
    submodule: Option<&str>,
    primary: bool,
) -> Result<()> {
    let repository = git2::Repository::open(repo)?;
    let mut config = git2::Config::open(&repository.commondir().join("config"))?;
    let id = &request.client.id;
    let remote = format!("remote.rumpelpod-client-{id}");
    config.set_str("rumpelpod.pod-name", pod)?;
    let store = match submodule {
        Some(path) => request.client.submodule_stores.get(path),
        None => Some(&request.client.store_id),
    };
    if let Some(store) = store {
        let url = crate::git_http::repository_url(&request.base_url, submodule, Some(store))?;
        config.set_str(
            &format!("http.{url}.extraHeader"),
            &format!("Authorization: Bearer {}", request.client.token),
        )?;
        config.set_bool(&format!("http.{url}.followRedirects"), false)?;
        set_remote_url(&mut config, &format!("{remote}.url"), &url)?;
        config.set_str(
            &format!("{remote}.push"),
            &format!("+refs/heads/*:refs/rumpelpod/*@{pod}"),
        )?;
        config.set_str(&format!("{remote}.rumpelpod-store"), store)?;
        if primary && optional_config(&config, "rumpelpod.source-store")?.is_none() {
            config.set_str("rumpelpod.source-store", store)?;
        }
    } else {
        set_remote_url(&mut config, &format!("{remote}.url"), "PUSH_DISABLED")?;
    }
    if primary {
        config.set_str("rumpelpod.primary-client", id)?;
        let url = crate::git_http::repository_url(&request.base_url, submodule, None)?;
        let token = request
            .client
            .source_token
            .as_ref()
            .context("source credential missing")?;
        config.set_str(
            &format!("http.{url}.extraHeader"),
            &format!("Authorization: Bearer {token}"),
        )?;
        config.set_bool(&format!("http.{url}.followRedirects"), false)?;
        set_remote_url(&mut config, "remote.host.url", &url)?;
        set_remote_url(&mut config, "remote.rumpelpod.url", &url)?;
    }
    Ok(())
}

fn refs(repo: &Path, prefix: &str) -> Result<BTreeMap<String, String>> {
    let repository = git2::Repository::open(repo)?;
    let mut refs = BTreeMap::new();
    for reference in repository.references()? {
        let reference = reference?;
        let name = reference.name().context("non-UTF-8 Git ref")?;
        if name.starts_with(prefix) {
            let oid = reference
                .resolve()?
                .target()
                .context("Git ref has no target")?;
            refs.insert(name.to_string(), oid.to_string());
        }
    }
    Ok(refs)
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
    let repository = git2::Repository::open(repo)?;
    let repo = repository
        .workdir()
        .context("pod repository has no worktree")?;
    if tunnel_protocol()? == PodProtocol::Legacy {
        return push_snapshot(
            repo,
            pod,
            "single-client",
            "rumpelpod",
            &[],
            "refs/remotes/rumpelpod/",
            true,
        );
    }
    let workspace: PathBuf = serde_json::from_slice(&fs::read(WORKSPACE_FILE)?)?;
    let relative = repo
        .strip_prefix(&workspace)
        .context("repository is outside the pod workspace")?;
    let submodule = if relative.as_os_str().is_empty() {
        None
    } else {
        Some(relative.to_str().context("non-UTF-8 submodule path")?)
    };
    let clients: Vec<_> = registrations()?
        .into_iter()
        .filter(|request| client_id.is_none_or(|id| request.client.id == id))
        .collect();
    if clients.is_empty() {
        return Err(anyhow::anyhow!(
            "This checkout has no registered Git delivery route."
        ));
    }
    let failures = std::thread::scope(|scope| {
        let workers: Vec<_> = clients
            .iter()
            .map(|request| scope.spawn(move || sync_target(repo, pod, submodule, request)))
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| match worker.join() {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(_) => Some("delivery task panicked".to_string()),
            })
            .collect::<Vec<_>>()
    });
    if !failures.is_empty() {
        return Err(anyhow::anyhow!("{}", failures.join("\n")));
    }
    Ok(())
}

fn sync_target(
    repo: &Path,
    pod: &str,
    submodule: Option<&str>,
    request: &RegisterClientRequest,
) -> Result<()> {
    let store = match submodule {
        Some(path) => request.client.submodule_stores.get(path).with_context(|| {
            format!(
                "Initialize submodule '{path}' in checkout {}, then run rumpel list --sync.",
                request.client.id
            )
        })?,
        None => &request.client.store_id,
    };
    let repository = git2::Repository::open(repo)?;
    let remote = format!("rumpelpod-delivery-{store}");
    let url = crate::git_http::repository_url(&request.base_url, submodule, Some(store))?;
    let acknowledgments = format!("refs/rumpelpod-ack/{store}/");
    let config = vec![
        (format!("remote.{remote}.url"), url.clone()),
        (
            format!("remote.{remote}.fetch"),
            format!("+refs/rumpelpod/*:{acknowledgments}*"),
        ),
        (format!("http.{url}.extraHeader"), String::new()),
        (
            format!("http.{url}.extraHeader"),
            format!("Authorization: Bearer {}", request.client.token),
        ),
        (format!("http.{url}.followRedirects"), "false".into()),
    ];
    let source = is_primary(&request.client)?
        && optional_config(&repository.config()?, "rumpelpod.source-store")?.as_ref()
            == Some(store);
    push_snapshot(repo, pod, store, &remote, &config, &acknowledgments, source)
}

fn push_snapshot(
    repo: &Path,
    pod: &str,
    store: &str,
    remote: &str,
    config: &[(String, String)],
    acknowledgments: &str,
    source: bool,
) -> Result<()> {
    let repository = git2::Repository::open(repo)?;
    let git_dir = fs::canonicalize(repository.commondir())?;
    let hash = hex::encode(Sha256::digest(format!("{}:{store}", git_dir.display())));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(format!("/opt/rumpelpod/delivery-{hash}.lock"))?;
    // Busy recipients fail explicitly; they cannot block registration or let
    // an older captured snapshot overwrite a newer delivery to the same store.
    let _guard = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| {
        anyhow::anyhow!("Delivery to Git store {store} is busy. Retry sync. ({error})")
    })?;
    let heads: BTreeMap<_, _> = refs(repo, "refs/heads/")?
        .into_iter()
        .map(|(name, oid)| (name.trim_start_matches("refs/heads/").to_string(), oid))
        .collect();
    let prefix = format!("refs/rumpelpod-delivery/{hash}/");
    for (name, _) in refs(repo, &prefix)? {
        if !heads.contains_key(name.strip_prefix(&prefix).expect("snapshot prefix")) {
            repository.find_reference(&name)?.delete()?;
        }
    }
    for (branch, oid) in &heads {
        repository.reference(
            &format!("{prefix}{branch}"),
            git2::Oid::from_str(oid)?,
            true,
            "delivery snapshot",
        )?;
    }
    let skip_lfs = crate::git::prepare_lfs_for_rumpelpod_push(
        repo,
        remote,
        &heads,
        config,
        acknowledgments,
        source,
    )?;
    let refspec = format!("+{prefix}*:refs/rumpelpod/*@{pod}");
    let output = crate::git::configured_git(repo, config)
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
    let output = crate::git::configured_git(repo, config)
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
