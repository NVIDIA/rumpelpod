// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::daemon::protocol::PodName;
use crate::devcontainer::DevContainer;
use crate::executor::PodId;

pub const LABEL_REPO: &str = "dev.rumpelpod.repo_name";
pub const LABEL_SCHEMA: &str = "dev.rumpelpod.schema";
pub const MANIFEST_PATH: &str = "/opt/rumpelpod/manifest.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRoute {
    pub id: String,
    pub store_id: String,
    pub submodule_stores: HashMap<String, String>,
    pub source_token: Option<String>,
    pub token: String,
    pub primary: bool,
    pub generation: u64,
    pub capabilities_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCapabilities {
    pub id: String,
    pub generation: u64,
    pub store_id: String,
    pub submodule_stores: HashMap<String, String>,
}

impl ClientCapabilities {
    pub fn capture(repo: &Path) -> Result<Self> {
        let identity = client_identity(repo, true)?;
        let submodule_stores = crate::gateway::try_detect_submodules(repo)?
            .into_iter()
            .map(|submodule| {
                let store = ref_store_id(&repo.join(&submodule.displaypath))?;
                Ok((submodule.displaypath, store))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        Ok(Self {
            id: identity.id,
            generation: identity.generation,
            store_id: ref_store_id(repo)?,
            submodule_stores,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct ClientIdentity {
    pub id: String,
    pub secret: String,
    pub generation: u64,
}

pub fn client_identity(repo: &Path, advance: bool) -> Result<ClientIdentity> {
    let directory = crate::gateway::resolve_git_dir(repo)?;
    identity_in(&directory, advance)
}

pub fn ref_store_id(repo: &Path) -> Result<String> {
    let repository = git2::Repository::open(repo)?;
    Ok(identity_in(repository.commondir(), false)?.id)
}

fn identity_in(directory: &Path, advance: bool) -> Result<ClientIdentity> {
    let path = directory.join("rumpelpod-client.json");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join("rumpelpod-client.lock"))?;
    let _lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| {
        anyhow::anyhow!("Checkout identity is busy. Retry the command. ({error})")
    })?;
    let (mut identity, created): (ClientIdentity, bool) = match fs::read(&path) {
        Ok(bytes) => (serde_json::from_slice(&bytes)?, false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
            ClientIdentity {
                id: crate::git_http_server::SharedGitServerState::generate_token(),
                secret: crate::git_http_server::SharedGitServerState::generate_token(),
                generation: 0,
            },
            true,
        ),
        Err(error) => return Err(error.into()),
    };
    if identity.id.is_empty() || !identity.id.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return Err(anyhow::anyhow!("invalid checkout identity"));
    }
    if advance {
        identity.generation = identity
            .generation
            .checked_add(1)
            .context("client generation exhausted")?;
    }
    if advance || created {
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&serde_json::to_vec(&identity)?)?;
        file.as_file().sync_all()?;
        file.persist(&path)?;
    }
    Ok(identity)
}

// Backend labels and local ownership records identify the instance without
// publishing the pod's API credential.
pub fn instance_id(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))[..32].to_string()
}

// Keep route credentials outside the disposable daemon database. A reconnect
// after inventory reconstruction must still reach the same source checkout.
pub fn source_token(repo: &Path, instance: &str) -> Result<String> {
    Ok(source_token_for(&client_identity(repo, false)?, instance))
}

pub fn source_token_for(identity: &ClientIdentity, instance: &str) -> String {
    hex::encode(Sha256::digest(format!(
        "source:{}:{instance}",
        identity.secret
    )))
}

/// Authentication and prepared commands must not create an identity when the
/// checkout at a previously registered path has been removed or replaced.
pub fn read_client_identity(repo: &Path) -> Result<Option<ClientIdentity>> {
    let repository = match git2::Repository::open(repo) {
        Ok(repository) => repository,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match fs::read(repository.path().join("rumpelpod-client.json")) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn checkout_matches(repo: &Path, checkout_id: &str, store_id: &str) -> Result<bool> {
    if checkout_id.is_empty() || store_id.is_empty() {
        return Ok(false);
    }
    let Some(identity) = read_client_identity(repo)? else {
        return Ok(false);
    };
    if identity.id != checkout_id {
        return Ok(false);
    }
    let repository = git2::Repository::open(repo)?;
    let bytes = match fs::read(repository.commondir().join("rumpelpod-client.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    Ok(serde_json::from_slice::<ClientIdentity>(&bytes)?.id == store_id)
}

pub(crate) fn ref_store_matches(git_dir: &Path, expected: &str) -> Result<bool> {
    let repository = git2::Repository::open(git_dir)?;
    let bytes = match fs::read(repository.commondir().join("rumpelpod-client.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    Ok(serde_json::from_slice::<ClientIdentity>(&bytes)?.id == expected)
}

pub fn delivery_token(source_token: &str) -> String {
    hex::encode(Sha256::digest(format!("delivery:{source_token}")))
}

pub fn repo_name(path: &Path) -> Result<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Scope {
        repo_name: Option<String>,
    }
    let configured = match fs::read_to_string(path.join(".rumpelpod.json")) {
        Ok(json) => {
            json5::from_str::<Scope>(&json)
                .context("reading repository namespace")?
                .repo_name
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let name = match configured {
        Some(name) => name,
        None => path
            .file_name()
            .and_then(|n| n.to_str())
            .context("repository needs a UTF-8 directory name or an explicit repoName")?
            .to_string(),
    };
    if name.is_empty()
        || name.trim() != name
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(anyhow::anyhow!("invalid repoName {name:?}"));
    }
    Ok(name)
}

pub fn pod_id(pod: &PodName, path: &Path) -> Result<PodId> {
    let name = repo_name(path)?;
    Ok(crate::executor::pod_id_for(pod, &name))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub initialized: bool,
    pub git_initialized: bool,
    pub schema: u32,
    pub repo_name: String,
    pub pod_name: String,
    pub instance: String,
    pub created_at: String,
    pub creator_version: String,
    pub source_repo_path: PathBuf,
    pub image: String,
    pub raw_devcontainer: String,
    pub devcontainer: DevContainer,
    pub workspace: PathBuf,
    pub local_env: HashMap<String, String>,
    pub token: String,
    pub agent_service: String,
    pub compose_config: String,
    pub compose_project: String,
    pub compose_override: String,
    pub creator_client: String,
}

pub fn mark_initialized() -> Result<()> {
    update_manifest(|manifest| manifest.initialized = true)
}

pub fn mark_git_initialized() -> Result<()> {
    update_manifest(|manifest| manifest.git_initialized = true)
}

fn update_manifest(update: impl FnOnce(&mut Manifest)) -> Result<()> {
    let bytes = match fs::read(MANIFEST_PATH) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut manifest: Manifest = serde_json::from_slice(&bytes)?;
    update(&mut manifest);
    let mut file = tempfile::NamedTempFile::new_in("/opt/rumpelpod")?;
    file.write_all(&serde_json::to_vec(&manifest)?)?;
    file.as_file().sync_all()?;
    file.persist(MANIFEST_PATH)?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct RefOwner {
    repo_name: String,
    host: crate::config::Host,
    instance: String,
}

fn ref_owner_path(repo: &Path, pod: &str) -> Result<PathBuf> {
    PodName::new(pod).map_err(anyhow::Error::msg)?;
    let repository = git2::Repository::open(repo)?;
    let directory = repository.commondir().join("rumpelpod-ref-owners");
    fs::create_dir_all(&directory)?;
    Ok(directory.join(pod))
}

pub fn ref_owner_snapshot(repo: &Path, pod: &str) -> Result<Option<Vec<u8>>> {
    match fs::read(ref_owner_path(repo, pod)?) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn ref_guard(repo: &Path, pod: &str, mode: FlockArg) -> Result<Flock<std::fs::File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(ref_owner_path(repo, pod)?.with_extension("lock"))?;
    Flock::lock(file, mode).map_err(|(_, error)| {
        anyhow::anyhow!("Pod '{pod}' refs are busy. Retry the command. ({error})")
    })
}

pub fn claim_refs(
    repo: &Path,
    host: &crate::config::Host,
    pod: &str,
    instance: &str,
    expected: &Option<Vec<u8>>,
) -> Result<()> {
    claim_scoped_refs(repo, &repo_name(repo)?, host, pod, instance, expected)
}

pub(crate) fn claim_scoped_refs(
    repo: &Path,
    namespace: &str,
    host: &crate::config::Host,
    pod: &str,
    instance: &str,
    expected: &Option<Vec<u8>>,
) -> Result<()> {
    let owner = RefOwner {
        repo_name: namespace.to_owned(),
        host: host.clone(),
        instance: instance.to_string(),
    };
    let bytes = serde_json::to_vec(&owner)?;
    // Refreshing an existing binding must not interrupt its active transfers.
    if ref_owner_snapshot(repo, pod)?.as_ref() == Some(&bytes) {
        return Ok(());
    }
    let _guard = ref_guard(repo, pod, FlockArg::LockExclusiveNonblock)?;
    let previous = ref_owner_snapshot(repo, pod)?;
    // The caller captures this before engine inspection or creation. A delayed
    // reply cannot take ownership back from a newer container instance.
    if &previous != expected {
        return Err(anyhow::anyhow!(
            "Pod '{pod}' ref ownership changed during discovery or creation. Retry the command."
        ));
    }
    if let Some(previous) = previous {
        let previous: RefOwner = serde_json::from_slice(&previous)?;
        if previous.repo_name != owner.repo_name || previous.host != owner.host {
            return Err(anyhow::anyhow!("pod '{pod}' refs already belong to another repository namespace or host. Choose another pod name or independent clone"));
        }
    }
    let path = ref_owner_path(repo, pod)?;
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("missing ref owner directory")?)?;
    file.write_all(&bytes)?;
    file.persist(path)?;
    Ok(())
}

pub(crate) fn refs_allow_discovery(
    snapshot: Option<&[u8]>,
    namespace: &str,
    host: &crate::config::Host,
    instance: &str,
) -> Result<bool> {
    let Some(bytes) = snapshot else {
        return Ok(true);
    };
    let owner: RefOwner = serde_json::from_slice(bytes)?;
    Ok(owner.repo_name == namespace && owner.host == *host && owner.instance == instance)
}

pub fn owns_refs(repo: &Path, pod: &str, instance: &str) -> Result<bool> {
    match ref_owner_snapshot(repo, pod)? {
        Some(bytes) => Ok(serde_json::from_slice::<RefOwner>(&bytes)?.instance == instance),
        None => Ok(false),
    }
}

// Ownership stays fixed through backend completion. Shared readers permit
// concurrent submodule transfers; replacement fails rather than waiting on I/O.
pub fn lock_owned_refs(repo: &Path, pod: &str, instance: &str) -> Result<Flock<std::fs::File>> {
    let guard = ref_guard(repo, pod, FlockArg::LockSharedNonblock)?;
    if !owns_refs(repo, pod, instance)? {
        return Err(anyhow::anyhow!(
            "This pod instance no longer owns the checkout refs."
        ));
    }
    Ok(guard)
}

pub fn clean_owned_refs(
    repo: &Path,
    pod: &str,
    instance: &str,
    clean: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let _guard = ref_guard(repo, pod, FlockArg::LockExclusiveNonblock)?;
    if owns_refs(repo, pod, instance)? {
        clean()?;
        fs::remove_file(ref_owner_path(repo, pod)?)?;
    }
    Ok(())
}

impl Manifest {
    pub fn validate(&self, repo: &str, pod: &str) -> Result<()> {
        if self.schema != 1 {
            return Err(anyhow::anyhow!(
                "unsupported pod metadata schema {}",
                self.schema
            ));
        }
        if self.repo_name != repo || self.pod_name != pod {
            return Err(anyhow::anyhow!(
                "pod metadata does not match requested repository and name"
            ));
        }
        if self.token.is_empty() || self.instance != instance_id(&self.token) {
            return Err(anyhow::anyhow!("invalid pod instance metadata"));
        }
        Ok(())
    }
}
