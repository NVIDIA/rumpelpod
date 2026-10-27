// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Build a "prepared" Docker image that pre-installs the rumpel binary,
//! an optional repo clone, and locally available coding agent CLIs on top of the
//! resolved devcontainer image. This avoids repeating expensive setup steps
//! every time a container is created.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use indoc::{formatdoc, indoc};
use nix::fcntl::{AtFlags, AT_FDCWD};
use nix::unistd::{Gid, Uid};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::async_command::AsyncCommandExt;
use crate::cli::PrepareImageCommand;
use crate::config::{ContainerEngine, Host, WorkspaceCloneMode};
use crate::image::{BuildOutputFn, BuildResult, BuildxMode, Image, OutputLine};
use crate::CommandExt;

/// GCS bucket hosting Claude Code releases (mirrors pod/pty.rs).
const CLAUDE_CODE_DIST_BUCKET: &str =
    "https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases";

/// Bump this when the Dockerfile template or provisioning changes in a way that
/// invalidates previously built prepared images.
const SCHEMA_VERSION: u32 = 14;

/// File baked into the prepared image listing the container env var
/// names the daemon resolved from `containerEnv` and `--env-file` at
/// launch time.  One sorted name per line.  Used by the pod server's
/// `/container-env` endpoint to filter the process environment down
/// to those keys, so `rumpel fork` can snapshot only user-configured
/// env vars without leaking incidental ones (PATH, HOME, ...).
pub const CONTAINER_ENV_KEYS_PATH: &str = "/opt/rumpelpod/container-env-keys";

/// Where the host .git dir is bind-mounted during `docker build`.
/// Must match the `--mount` target in `generate_dockerfile`.
const BUILD_GIT_DIR_PATH: &str = "/tmp/host-git-dir";

const CLI_DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CLI_DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Information about the Claude CLI on the local machine, used to pin
/// the exact version inside the prepared image.
struct LocalClaudeInfo {
    version: String,
}

/// Information about the Codex CLI on the local machine, used to pin the
/// exact version inside the prepared image.
struct LocalCodexInfo {
    version: String,
}

/// Information about the pi CLI on the local machine, used to pin the
/// exact version inside the prepared image.
struct LocalPiInfo {
    version: String,
}

/// Information about the Grok CLI on the local machine, used to pin the
/// exact version inside the prepared image.
struct LocalGrokInfo {
    version: String,
}

/// Local account IDs to assign to the effective container user.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RemoteUserIdUpdate {
    pub uid: u32,
    pub gid: u32,
}

/// npm package implementing the pi coding agent CLI.
const PI_NPM_PACKAGE: &str = "@earendil-works/pi-coding-agent";

/// Minimum Node.js version pi requires (major, minor, patch).
const PI_MIN_NODE: (u64, u64, u64) = (22, 19, 0);

/// Try to detect the Codex CLI on the local machine and return its version.
///
/// Uses the client-provided path so the daemon does not depend on its
/// own PATH. `codex --version` outputs e.g. `codex-cli 0.145.0`.
async fn detect_local_codex(codex_cli_path: Option<&Path>) -> Result<Option<LocalCodexInfo>> {
    let Some(bin) = codex_cli_path else {
        return Ok(None);
    };
    let output = Command::new(bin)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output_async()
        .await
        .with_context(|| format!("running {} --version", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!(
            "{} --version failed with {}: {}",
            bin.display(),
            output.status,
            stderr.trim()
        ));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let Some(version) = parse_codex_version(&raw) else {
        return Err(anyhow::anyhow!(
            "unsupported Codex version output from {}: {:?}",
            bin.display(),
            raw.trim()
        ));
    };
    Ok(Some(LocalCodexInfo {
        version: version.to_string(),
    }))
}

/// Extract the release version while rejecting output that cannot safely be
/// embedded in the generated Dockerfile and GitHub release URL.
fn parse_codex_version(raw: &str) -> Option<&str> {
    let mut tokens = raw.split_whitespace();
    if tokens.next() != Some("codex-cli") {
        return None;
    }
    let version = tokens.next()?;
    if tokens.next().is_some()
        || !version.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        || !version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+'))
    {
        return None;
    }
    Some(version)
}

/// Whether a Codex CLI is already available inside the build container.
fn container_has_codex() -> bool {
    let bin_path = Path::new(crate::daemon::CODEX_CONTAINER_BIN);
    if bin_path.exists() {
        return true;
    }

    Command::new("codex")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether a pi CLI is already available inside the build container.
fn container_has_pi() -> bool {
    let bin_path = Path::new(crate::daemon::PI_CONTAINER_BIN);
    if bin_path.exists() {
        return true;
    }

    Command::new("pi")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether a Grok CLI is already available inside the build container.
fn container_has_grok() -> bool {
    let bin_path = Path::new(crate::daemon::GROK_CONTAINER_BIN);
    if bin_path.exists() {
        return true;
    }

    Command::new("grok")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Try to detect the Grok CLI on the local machine and return its version.
///
/// Uses the client-provided path so the daemon does not depend on its
/// own PATH. `grok --version` outputs e.g. `grok 0.2.111 (94172f2aa4) [stable]`.
async fn detect_local_grok(grok_cli_path: Option<&Path>) -> Result<Option<LocalGrokInfo>> {
    let Some(bin) = grok_cli_path else {
        return Ok(None);
    };
    let output = Command::new(bin)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output_async()
        .await
        .with_context(|| format!("running {} --version", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!(
            "{} --version failed with {}: {}",
            bin.display(),
            output.status,
            stderr.trim()
        ));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let Some(version) = parse_grok_version(&raw) else {
        return Err(anyhow::anyhow!(
            "unsupported Grok version output from {}: {:?}",
            bin.display(),
            raw.trim()
        ));
    };
    Ok(Some(LocalGrokInfo {
        version: version.to_string(),
    }))
}

/// Extract the release version while rejecting output that cannot safely be
/// embedded in the generated Dockerfile and xAI download URL.
fn parse_grok_version(raw: &str) -> Option<&str> {
    let mut tokens = raw.split_whitespace();
    if tokens.next() != Some("grok") {
        return None;
    }
    let version = tokens.next()?;
    if !version.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        || !version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+'))
    {
        return None;
    }
    Some(version)
}

/// Build-time version string that changes whenever the source or git
/// state changes.  Used instead of hashing the (potentially huge)
/// binary at runtime.
const RUMPEL_VERSION_INFO: &str = env!("RUMPELPOD_VERSION_INFO");

/// Try to detect Claude CLI on the local machine and return its version.
///
/// Uses the client-provided path if available, falling back to a
/// PATH search (for backwards compatibility with older clients).
/// `claude --version` outputs e.g. "2.1.79 (Claude Code)"; we
/// extract just the semver portion.
async fn detect_local_claude(claude_cli_path: Option<&Path>) -> Option<LocalClaudeInfo> {
    let bin = match claude_cli_path {
        Some(path) => path.to_path_buf(),
        None => PathBuf::from("claude"),
    };
    let output = Command::new(&bin)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output_async()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    // Take only the first whitespace-delimited token (the version number).
    let version = raw.split_whitespace().next()?.to_string();
    if version.is_empty() {
        return None;
    }
    Some(LocalClaudeInfo { version })
}

/// Try to detect the pi CLI on the local machine and return its version.
///
/// Uses the client-provided path if available, falling back to a PATH
/// search.  `pi --version` may print the version anywhere in its output,
/// so pick the first whitespace token that looks like a version number
/// (starts with a digit, optionally after a leading `v`).
async fn detect_local_pi(pi_cli_path: Option<&Path>) -> Option<LocalPiInfo> {
    let bin = match pi_cli_path {
        Some(path) => path.to_path_buf(),
        None => PathBuf::from("pi"),
    };
    let output = Command::new(&bin)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output_async()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let version = raw
        .split_whitespace()
        .find(|token| {
            token
                .trim_start_matches('v')
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
        })?
        .trim_start_matches('v')
        .to_string();
    Some(LocalPiInfo { version })
}

/// Find all `rumpel-linux-{amd64,arm64}` binaries next to the running
/// executable.  Returns (filename, full_path) pairs.
///
/// Canonicalizes `current_exe` first because on macOS `current_exe`
/// preserves the invocation path (not the underlying inode), so a
/// rumpel installed via symlink would otherwise look in the symlink's
/// directory instead of the directory holding the real binary and
/// its cross-arch siblings.
fn find_rumpel_binaries() -> Result<Vec<(String, PathBuf)>> {
    let invocation = std::env::current_exe().context("resolving own binary path")?;
    let exe = std::fs::canonicalize(&invocation)
        .with_context(|| format!("canonicalizing {}", invocation.display()))?;
    let exe_dir = exe.parent().context("resolving executable directory")?;

    let mut binaries = Vec::new();
    for name in ["rumpel-linux-amd64", "rumpel-linux-arm64"] {
        let path = exe_dir.join(name);
        if path.exists() {
            binaries.push((name.to_string(), path));
        }
    }
    if binaries.is_empty() {
        return Err(anyhow::anyhow!(
            "no rumpel-linux-* binaries found next to {}",
            exe.display()
        ));
    }
    Ok(binaries)
}

pub(crate) fn find_rumpel_binary(architecture: &str) -> Result<PathBuf> {
    let filename = match architecture {
        "amd64" => "rumpel-linux-amd64",
        "arm64" => "rumpel-linux-arm64",
        _ => {
            return Err(anyhow::anyhow!(
                "unsupported architecture '{architecture}'; expected amd64 or arm64"
            ));
        }
    };
    find_rumpel_binaries()?
        .into_iter()
        .find(|(name, _)| name == filename)
        .map(|(_, path)| path)
        .with_context(|| format!("{filename} was not found next to the rumpel executable"))
}

/// Compute a deterministic tag for the prepared image.
///
/// Inputs hashed: base image tag, clone mode, rumpel version, container repo path,
/// user, coding agent CLI versions (if available),
/// schema version, and the resolved
/// `containerEnv` key set (names only, not values, so changing a value
/// in `--env-file` does not force a rebuild).
#[allow(clippy::too_many_arguments)]
fn compute_prepared_tag(
    base_image: &str,
    workspace_clone: WorkspaceCloneMode,
    container_repo_path: &Path,
    container_user: &str,
    user_id_update: Option<RemoteUserIdUpdate>,
    claude_info: Option<&LocalClaudeInfo>,
    pi_info: Option<&LocalPiInfo>,
    codex_info: Option<&LocalCodexInfo>,
    grok_info: Option<&LocalGrokInfo>,
    mount_targets: &[String],
    inject_system_prompt: bool,
    description_file: Option<&str>,
    raw_devcontainer_json: &str,
    container_env_keys: &[String],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(base_image.as_bytes());
    let clone_mode = match workspace_clone {
        WorkspaceCloneMode::Local => "local",
        WorkspaceCloneMode::Skip => "skip",
    };
    hasher.update(format!("\0workspace-clone={clone_mode}\0").as_bytes());
    hasher.update(RUMPEL_VERSION_INFO.as_bytes());
    hasher.update(container_repo_path.as_os_str().as_encoded_bytes());
    hasher.update(container_user.as_bytes());
    match user_id_update {
        Some(update) => {
            hasher.update([1]);
            hasher.update(update.uid.to_le_bytes());
            hasher.update(update.gid.to_le_bytes());
        }
        None => hasher.update([0]),
    }
    if let Some(info) = claude_info {
        hasher.update(info.version.as_bytes());
    }
    if let Some(info) = pi_info {
        hasher.update(info.version.as_bytes());
    }
    hasher.update(b"codex\0");
    if let Some(info) = codex_info {
        hasher.update(info.version.as_bytes());
    }
    hasher.update(b"\0");
    hasher.update(b"grok\0");
    if let Some(info) = grok_info {
        hasher.update(info.version.as_bytes());
    }
    hasher.update(b"\0");
    for target in mount_targets {
        hasher.update(target.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(SCHEMA_VERSION.to_le_bytes());
    hasher.update([u8::from(inject_system_prompt)]);
    if let Some(path) = description_file {
        hasher.update(path.as_bytes());
    }
    // The raw devcontainer.json is baked into the image.  Hash it so
    // the cache invalidates when any config field changes.
    hasher.update(raw_devcontainer_json.as_bytes());
    // Resolved containerEnv key names (after env-file resolution).
    // Hashing names only -- not values -- means rotating a secret in
    // an `--env-file` does not invalidate the image.  Adding or
    // removing a key does.
    for key in container_env_keys {
        hasher.update(key.as_bytes());
        hasher.update(b"\0");
    }
    hex::encode(&hasher.finalize()[..8])
}

/// Generate the Dockerfile content for the prepared image.
///
/// In local clone mode, a portable bare snapshot travels as `gateway-git/`
/// in the build context, exposed through the `gateway` stage and bind-mounted into
/// the prepare-image step, so its contents never end up in a layer of
/// the prepared image.  A named build context would avoid the copy but
/// Podman's remote API does not transfer additional build contexts, so
/// all engines share the in-context layout instead.
///
/// After the rumpel binary is installed, remaining setup (repo clone and
/// coding agent CLIs) is delegated to `rumpel prepare-image` so the logic
/// lives in Rust instead of shell.
#[allow(clippy::too_many_arguments)]
fn generate_dockerfile(
    base_image: &str,
    workspace_clone: WorkspaceCloneMode,
    container_repo_path: &Path,
    container_user: &str,
    user_id_update: Option<RemoteUserIdUpdate>,
    claude_info: Option<&LocalClaudeInfo>,
    pi_info: Option<&LocalPiInfo>,
    codex_info: Option<&LocalCodexInfo>,
    grok_info: Option<&LocalGrokInfo>,
    mount_targets: &[String],
    inject_system_prompt: bool,
    description_file: Option<&str>,
) -> String {
    let repo_path = container_repo_path.display();
    let rumpel = crate::daemon::RUMPEL_CONTAINER_BIN;

    let (gateway_stage, repo_mount, clone_mode) = match workspace_clone {
        WorkspaceCloneMode::Local => (
            indoc! {"
                FROM scratch AS gateway
                COPY gateway-git/ /

            "},
            format!("--mount=type=bind,from=gateway,target={BUILD_GIT_DIR_PATH} "),
            "local",
        ),
        WorkspaceCloneMode::Skip => ("", String::new(), "skip"),
    };

    let claude_flag = match claude_info {
        Some(info) => format!(" \\\n      --claude-version '{}'", info.version),
        None => String::new(),
    };

    let pi_flag = match pi_info {
        Some(info) => format!(" \\\n      --pi-version '{}'", info.version),
        None => String::new(),
    };

    let codex_flag = match codex_info {
        Some(info) => format!(" \\\n      --codex-version '{}'", info.version),
        None => String::new(),
    };

    let grok_flag = match grok_info {
        Some(info) => format!(" \\\n      --grok-version '{}'", info.version),
        None => String::new(),
    };

    let mount_target_flags: String = mount_targets
        .iter()
        .map(|t| format!(" \\\n      --mount-target '{t}'"))
        .collect();

    let system_prompt_flag = if inject_system_prompt {
        " \\\n      --inject-system-prompt"
    } else {
        ""
    };

    let description_flag = match description_file {
        Some(path) => format!(" \\\n      --description-file '{path}'"),
        None => String::new(),
    };

    let user_id_flags = match user_id_update {
        Some(update) => format!(
            " \\\n      --user-uid '{}' \\\n      --user-gid '{}'",
            update.uid, update.gid
        ),
        None => String::new(),
    };

    // Each flag above already carries its own ` \<newline>` prefix, so
    // concatenating them keeps the generated RUN line one-flag-per-line.
    // Assembling them here keeps the template below readable.
    let prepare_image_flags = format!(
        "{claude_flag}{pi_flag}{codex_flag}{grok_flag}\
         {mount_target_flags}{system_prompt_flag}{description_flag}{user_id_flags}"
    );

    // The image must end with the base image's original USER so that
    // the ENTRYPOINT/CMD runs as the user the base image intended.
    // This is distinct from the container user (remoteUser /
    // containerUser in devcontainer.json) which only affects exec
    // sessions -- switch_user() handles dropping to the container
    // user in-pod.
    formatdoc! {r#"
        {gateway_stage}FROM {base_image}

        ARG TARGETARCH
        ARG BASE_USER=root
        USER root

        COPY --chmod=755 rumpel-linux-${{TARGETARCH}} {rumpel}
        COPY devcontainer.json /opt/rumpelpod/devcontainer.json
        COPY container-env-keys {CONTAINER_ENV_KEYS_PATH}

        RUN {repo_mount}\
            {rumpel} prepare-image \
              --repo-path '{repo_path}' \
              --workspace-clone '{clone_mode}' \
              --user '{container_user}'{prepare_image_flags}

        USER ${{BASE_USER}}
    "#}
}

/// Assemble the build context directory with the Dockerfile and binaries.
///
/// Skip mode must not read or transfer the host Git directory, even when
/// the base image has no checkout.
#[allow(clippy::too_many_arguments)]
fn assemble_build_context(
    base_image: &str,
    workspace_clone: WorkspaceCloneMode,
    git_dir: &Path,
    binaries: &[(String, PathBuf)],
    container_repo_path: &Path,
    container_user: &str,
    user_id_update: Option<RemoteUserIdUpdate>,
    claude_info: Option<&LocalClaudeInfo>,
    pi_info: Option<&LocalPiInfo>,
    codex_info: Option<&LocalCodexInfo>,
    grok_info: Option<&LocalGrokInfo>,
    mount_targets: &[String],
    inject_system_prompt: bool,
    description_file: Option<&str>,
    raw_devcontainer_json: &str,
    container_env_keys: &[String],
) -> Result<tempfile::TempDir> {
    let dockerfile = generate_dockerfile(
        base_image,
        workspace_clone,
        container_repo_path,
        container_user,
        user_id_update,
        claude_info,
        pi_info,
        codex_info,
        grok_info,
        mount_targets,
        inject_system_prompt,
        description_file,
    );
    // TODO: BuildKit's incremental context transfer is keyed to the
    // context path, so a fresh temp dir per build means every
    // cache-miss build re-transfers the whole context, including
    // gateway-git/.  Staging at a stable per-repo path would enable
    // delta transfer for docker and k8s builders (podman's remote API
    // has no incremental filesync).  Only worth it if cache-miss
    // builds of large repos turn out to be frequent enough to hurt.
    let tmp = tempfile::tempdir().context("creating build context temp dir")?;
    fs::write(tmp.path().join("Dockerfile"), dockerfile)
        .context("writing Dockerfile to build context")?;
    for (name, path) in binaries {
        fs::copy(path, tmp.path().join(name)).with_context(|| {
            let path = path.display();
            format!("copying {path} to build context")
        })?;
    }

    fs::write(tmp.path().join("devcontainer.json"), raw_devcontainer_json)
        .context("writing devcontainer.json to build context")?;

    // One key per line, sorted by the caller.  Empty file is fine --
    // the COPY in the Dockerfile still creates the file inside the
    // image so the pod server can unconditionally read it.
    let mut keys_file = String::new();
    for key in container_env_keys {
        keys_file.push_str(key);
        keys_file.push('\n');
    }
    fs::write(tmp.path().join("container-env-keys"), keys_file)
        .context("writing container-env-keys to build context")?;

    match workspace_clone {
        WorkspaceCloneMode::Local => export_git_snapshot(git_dir, tmp.path())?,
        WorkspaceCloneMode::Skip => {}
    }

    Ok(tmp)
}

/// Export Git's reachable data rather than copying a private Git directory.
/// Linked worktrees keep their objects elsewhere, and a copied directory can
/// also retain alternates, credentials, hooks, or rumpelpod's checkout identity.
fn export_git_snapshot(git_dir: &Path, build_context: &Path) -> Result<()> {
    let resolved = fs::canonicalize(git_dir).with_context(|| {
        let dir = git_dir.display();
        format!("resolving git dir {dir}")
    })?;
    let source = git2::Repository::open(&resolved).context("opening source Git repository")?;
    let dest = build_context.join("gateway-git");
    let mut clone = Command::new("git");
    // Repository-specific process state must not redirect the destination's
    // object writes into a source store outside the build context.
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        clone.env_remove(key);
    }
    clone
        .args([
            "clone",
            "--mirror",
            "--no-local",
            "--template=",
            "--origin",
            "snapshot-source",
            "--",
        ])
        .arg(&resolved)
        .arg(&dest)
        .success()
        .context("exporting an independent Git snapshot for the image")?;
    Command::new("git")
        .args(["config", "--file"])
        .arg(dest.join("config"))
        .args(["--remove-section", "remote.snapshot-source"])
        .success()
        .context("removing the snapshot's source connection")?;

    let cache = source.commondir().join("lfs/objects");
    match fs::metadata(&cache) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(anyhow::anyhow!(
                "The Git LFS object cache is not a directory."
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("reading the Git LFS object cache"),
    }
    for oid in crate::git::lfs_oids_in_repository(&dest)? {
        let suffix = Path::new(&oid[..2]).join(&oid[2..4]).join(&oid);
        let mut input = match fs::File::open(cache.join(&suffix)) {
            Ok(file) => file,
            // Historical payloads can be intentionally absent from a partial
            // LFS cache. The build clone decides which payloads it needs.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading cached LFS object {oid}"))
            }
        };
        let target = dest.join("lfs/objects").join(suffix);
        fs::create_dir_all(target.parent().context("LFS object has no directory")?)?;
        let mut output = fs::File::create(&target)?;
        let mut digest = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
            output.write_all(&buffer[..count])?;
        }
        if hex::encode(digest.finalize()) != oid {
            return Err(anyhow::anyhow!(
                "Cached LFS object {oid} has unexpected contents."
            ));
        }
    }
    Ok(())
}

/// Tag an image by its sha256 digest so `docker build FROM` can reference it.
///
/// `docker build` cannot resolve bare `sha256:...` image IDs in FROM
/// lines.  Tagging it with a friendly name works around this.
async fn ensure_buildable_tag(
    image: &str,
    docker_host: &Host,
    docker_socket: Option<&Path>,
) -> Result<String> {
    if !image.starts_with("sha256:") {
        return Ok(image.to_string());
    }
    let friendly = format!("rumpelpod-base-{}", &image[7..23]);
    let mut cmd = Command::new("docker");
    match docker_host.image_builder() {
        Some(ContainerEngine::Docker) | Some(ContainerEngine::Auto) | None => {}
        Some(ContainerEngine::Podman) => {
            cmd = Command::new("podman");
        }
    }
    crate::image::apply_docker_host(&mut cmd, docker_host, docker_socket);
    cmd.args(["tag", image, &friendly]);
    let status = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status_async()
        .await
        .context("tagging base image for prepared build")?;
    if !status.success() {
        return Err(anyhow::anyhow!(
            "failed to tag image '{image}' as '{friendly}'"
        ));
    }
    Ok(friendly)
}

/// Build (or reuse a cached) prepared image on top of `base_image`.
///
/// The prepared image includes the rumpel binary, a git clone of the
/// repo from the host `.git` dir when enabled, and optionally the Claude CLI.
///
/// Returns a `BuildResult` indicating the final image tag and whether
/// a build actually ran.
#[allow(clippy::too_many_arguments)]
/// Build a prepared image on top of `base_image`.
///
/// Two user concepts are in play:
///
/// - **image user** (`image_user`): the USER directive from the base
///   image's Dockerfile.  Read from the image config.
///
/// - **container user** (`container_user`): the user who owns the
///   workspace and runs commands at runtime.  Comes from
///   `remoteUser`/`containerUser` in devcontainer.json, falling back
///   to `image_user` when neither is set.  Baked into the image at
///   `/opt/rumpelpod/user` so `container-exec` and `container-serve`
///   can switch to it at runtime.
pub async fn build_prepared_image_async(
    base_image: &Image,
    repo_root: &Path,
    docker_host: &Host,
    git_dir: &Path,
    workspace_clone: WorkspaceCloneMode,
    container_repo_path: &Path,
    container_user: Option<&str>,
    requested_user_id_update: Option<RemoteUserIdUpdate>,
    mount_targets: &[String],
    claude_cli_path: Option<&Path>,
    codex_cli_path: Option<&Path>,
    pi_cli_path: Option<&Path>,
    grok_cli_path: Option<&Path>,
    docker_socket: Option<&Path>,
    inject_system_prompt: bool,
    description_file: Option<&str>,
    raw_devcontainer_json: &str,
    container_env_keys: &[String],
    build_options: &[String],
    ssh_auth_sock: Option<&Path>,
    mut on_output: Option<BuildOutputFn>,
) -> Result<BuildResult> {
    let claude_info = detect_local_claude(claude_cli_path).await;
    let pi_info = detect_local_pi(pi_cli_path).await;
    let codex_info = detect_local_codex(codex_cli_path).await?;
    let grok_info = detect_local_grok(grok_cli_path).await?;

    let mode = BuildxMode::from_host(docker_host, docker_socket);

    let image_user =
        crate::image::inspect_image_user_async(&base_image.0, docker_host, docker_socket).await?;

    let buildable_base = match &mode {
        BuildxMode::Load {
            docker_host,
            docker_socket,
            ..
        } => ensure_buildable_tag(&base_image.0, docker_host, *docker_socket).await?,
        BuildxMode::Push { .. } => base_image.0.clone(),
    };

    // Resolve the container user: explicit from devcontainer.json,
    // or fall back to the image's own USER.
    let container_user = container_user.unwrap_or(&image_user);

    // A numeric user reference would stop resolving after its UID changed.
    // Root already owns bind-mounted paths whenever elevated access is
    // permitted, so neither case benefits from rewriting the account files.
    let user_id_update = if container_user == "root"
        || container_user.bytes().all(|byte| byte.is_ascii_digit())
    {
        if requested_user_id_update.is_some() && container_user != "root" {
            let warning = format!(
                "warning: updateRemoteUserUID cannot update numeric container user '{container_user}'"
            );
            match on_output.as_mut() {
                Some(output) => output(OutputLine::Stderr(warning)),
                None => eprintln!("{warning}"),
            }
        }
        None
    } else {
        requested_user_id_update
    };

    // On k8s, kubectl exec has no --user flag, so we enter the
    // container as the image's USER.  switch_user() can only drop
    // privileges (root -> non-root) or no-op (already the right
    // user).  Any other combination is unsupported.
    if matches!(docker_host, Host::Kubernetes { .. })
        && image_user != "root"
        && container_user != image_user
    {
        return Err(anyhow::anyhow!(
            "Kubernetes does not support containerUser/remoteUser '{container_user}' \
             when the image USER is '{image_user}' (not root).\n\
             Either set the image USER to root or remove the \
             containerUser/remoteUser override from devcontainer.json."
        ));
    }

    let tag = compute_prepared_tag(
        &base_image.0,
        workspace_clone,
        container_repo_path,
        container_user,
        user_id_update,
        claude_info.as_ref(),
        pi_info.as_ref(),
        codex_info.as_ref(),
        grok_info.as_ref(),
        mount_targets,
        inject_system_prompt,
        description_file,
        raw_devcontainer_json,
        container_env_keys,
    );

    // Check cache: for Push mode, check the registry first, then
    // fall back to a local copy that just needs pushing.  For Load
    // mode, check the target docker host.
    match &mode {
        BuildxMode::Push { registry, .. } => {
            let push_tag = format!("{registry}:{tag}");
            if crate::image::registry_image_exists_async(&push_tag).await? {
                return Ok(BuildResult {
                    image: Image(mode.output_tag(&tag)),
                    built: false,
                });
            }
        }
        BuildxMode::Load {
            docker_host,
            docker_socket,
            ..
        } => {
            let local_tag = mode.output_tag(&tag);
            if crate::image::image_exists_async(&local_tag, docker_host, *docker_socket).await {
                return Ok(BuildResult {
                    image: Image(local_tag),
                    built: false,
                });
            }
        }
    }

    let build_ctx = assemble_build_context(
        &buildable_base,
        workspace_clone,
        git_dir,
        &find_rumpel_binaries()?,
        container_repo_path,
        container_user,
        user_id_update,
        claude_info.as_ref(),
        pi_info.as_ref(),
        codex_info.as_ref(),
        grok_info.as_ref(),
        mount_targets,
        inject_system_prompt,
        description_file,
        raw_devcontainer_json,
        container_env_keys,
    )?;
    let mut extra_args = vec![format!("--build-arg=BASE_USER={image_user}")];
    extra_args.extend(build_options.iter().cloned());
    let _build_agent = crate::ssh_agent::configure_build_ssh(repo_root, &mut extra_args).await?;

    let dockerfile = build_ctx.path().join("Dockerfile");

    crate::image::run_buildx_build_async(
        &tag,
        &dockerfile,
        build_ctx.path(),
        &mode,
        &extra_args,
        on_output,
        ssh_auth_sock,
    )
    .await?;

    Ok(BuildResult {
        image: Image(mode.output_tag(&tag)),
        built: true,
    })
}

// ---------------------------------------------------------------------------
// `rumpel prepare-image` subcommand -- runs inside the container at build time
// ---------------------------------------------------------------------------

const PASSWD_PATH: &str = "/etc/passwd";
const GROUP_PATH: &str = "/etc/group";

fn parse_account_file(
    contents: &str,
    path: &str,
    expected_fields: usize,
) -> Result<Vec<Vec<String>>> {
    let mut records = Vec::new();
    for (index, line) in contents.lines().enumerate() {
        if line.is_empty() {
            return Err(anyhow::anyhow!(
                "{path} contains an empty record at line {}",
                index + 1
            ));
        }
        let fields: Vec<String> = line.split(':').map(str::to_string).collect();
        if fields.len() != expected_fields {
            return Err(anyhow::anyhow!(
                "{path} has {} fields at line {}, expected {expected_fields}",
                fields.len(),
                index + 1
            ));
        }
        records.push(fields);
    }
    if records.is_empty() {
        return Err(anyhow::anyhow!("{path} is empty"));
    }
    Ok(records)
}

fn serialize_account_file(records: &[Vec<String>]) -> String {
    let mut contents = String::new();
    for record in records {
        contents.push_str(&record.join(":"));
        contents.push('\n');
    }
    contents
}

fn parse_account_id(value: &str, path: &str, line: usize, field: &str) -> Result<u32> {
    value
        .parse::<u32>()
        .with_context(|| format!("{path} has invalid {field} '{}' at line {line}", value))
}

fn translate_root_filesystem_ownership(
    old_uid: u32,
    old_gid: u32,
    new_uid: u32,
    new_gid: u32,
) -> Result<()> {
    let root = Path::new("/");
    let root_device = fs::symlink_metadata(root)
        .context("reading container root filesystem metadata")?
        .dev();

    for entry in WalkDir::new(root)
        .follow_links(false)
        .same_file_system(true)
    {
        let entry = entry.context("walking container root filesystem")?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(path).with_context(|| {
            let path = path.display();
            format!("reading ownership for '{path}'")
        })?;
        // same_file_system prevents descent, while this check also leaves
        // the mounted directory entry itself unchanged.
        if metadata.dev() != root_device {
            continue;
        }
        let owner =
            (old_uid != new_uid && metadata.uid() == old_uid).then_some(Uid::from_raw(new_uid));
        let group =
            (old_gid != new_gid && metadata.gid() == old_gid).then_some(Gid::from_raw(new_gid));
        if owner.is_none() && group.is_none() {
            continue;
        }
        nix::unistd::fchownat(AT_FDCWD, path, owner, group, AtFlags::AT_SYMLINK_NOFOLLOW)
            .with_context(|| {
                let path = path.display();
                format!("translating ownership for '{path}'")
            })?;
    }
    Ok(())
}

fn update_remote_user_ids(user: &str, requested: RemoteUserIdUpdate) -> Result<()> {
    if user == "root" {
        return Ok(());
    }
    if user.bytes().all(|byte| byte.is_ascii_digit()) {
        eprintln!("warning: updateRemoteUserUID cannot update numeric container user '{user}'");
        return Ok(());
    }

    let passwd_contents = fs::read_to_string(PASSWD_PATH).context("reading /etc/passwd")?;
    let group_contents = fs::read_to_string(GROUP_PATH).context("reading /etc/group")?;
    let mut passwd = parse_account_file(&passwd_contents, PASSWD_PATH, 7)?;
    let mut group = parse_account_file(&group_contents, GROUP_PATH, 4)?;

    let matching_users: Vec<usize> = passwd
        .iter()
        .enumerate()
        .filter_map(|(index, record)| (record[0] == user).then_some(index))
        .collect();
    let user_index = match matching_users.as_slice() {
        [index] => *index,
        [] => {
            return Err(anyhow::anyhow!(
                "container user '{user}' was not found in /etc/passwd"
            ));
        }
        _ => {
            return Err(anyhow::anyhow!(
                "container user '{user}' has duplicate records in /etc/passwd"
            ));
        }
    };

    let old_uid = parse_account_id(&passwd[user_index][2], PASSWD_PATH, user_index + 1, "UID")?;
    let old_gid = parse_account_id(&passwd[user_index][3], PASSWD_PATH, user_index + 1, "GID")?;
    if old_uid == 0 {
        return Ok(());
    }

    for (index, record) in passwd.iter().enumerate() {
        let uid = parse_account_id(&record[2], PASSWD_PATH, index + 1, "UID")?;
        if index != user_index && uid == requested.uid {
            let existing_user = &record[0];
            return Err(anyhow::anyhow!(
                "cannot update container user '{user}' to UID {} because it belongs to user '{existing_user}'; set updateRemoteUserUID to false to keep the image IDs",
                requested.uid
            ));
        }
    }

    let mut conflicting_group = None;
    for (index, record) in group.iter().enumerate() {
        let gid = parse_account_id(&record[2], GROUP_PATH, index + 1, "GID")?;
        if old_gid != requested.gid && gid == requested.gid {
            conflicting_group = Some(record[0].clone());
            break;
        }
    }
    let new_gid = match conflicting_group {
        Some(existing_group) => {
            eprintln!(
                "warning: keeping container user '{user}' at GID {old_gid} because requested GID {} belongs to group '{existing_group}'",
                requested.gid
            );
            old_gid
        }
        None => requested.gid,
    };

    if old_uid == requested.uid && old_gid == new_gid {
        return Ok(());
    }

    if old_gid != new_gid {
        for (index, record) in group.iter_mut().enumerate() {
            let gid = parse_account_id(&record[2], GROUP_PATH, index + 1, "GID")?;
            if gid == old_gid {
                record[2] = new_gid.to_string();
            }
        }
        fs::write(GROUP_PATH, serialize_account_file(&group)).context("updating /etc/group")?;
    }

    passwd[user_index][2] = requested.uid.to_string();
    passwd[user_index][3] = new_gid.to_string();
    fs::write(PASSWD_PATH, serialize_account_file(&passwd)).context("updating /etc/passwd")?;

    translate_root_filesystem_ownership(old_uid, old_gid, requested.uid, new_gid)?;

    let resolved = crate::switch_user::resolve_user(user)?;
    if resolved.uid.as_raw() != requested.uid || resolved.gid.as_raw() != new_gid {
        return Err(anyhow::anyhow!(
            "container user '{user}' resolved to {}:{}, expected {}:{new_gid} after updating account files",
            resolved.uid,
            resolved.gid,
            requested.uid
        ));
    }

    eprintln!(
        "updated container user '{user}' from {old_uid}:{old_gid} to {}:{new_gid}",
        requested.uid
    );
    Ok(())
}

/// Prepare a workspace and install the requested coding agent CLIs.
///
/// Invoked as a Dockerfile RUN step after the rumpel binary itself has
/// been copied in.  Replaces what used to be shell scripting.
///
/// `cmd.user` is the **container user** -- the user who will own the
/// workspace and run commands at runtime (from remoteUser/containerUser,
/// or the image's USER if neither is set).  This is distinct from the
/// **image user** (the USER directive in the Dockerfile), which controls
/// who runs the entrypoint.  The two coincide when devcontainer.json
/// does not set remoteUser/containerUser.
pub fn run_prepare_image(cmd: &PrepareImageCommand) -> Result<()> {
    match (cmd.user_uid, cmd.user_gid) {
        (Some(uid), Some(gid)) => {
            update_remote_user_ids(&cmd.user, RemoteUserIdUpdate { uid, gid })?;
        }
        (None, None) => {}
        (Some(_), None) | (None, Some(_)) => {
            return Err(anyhow::anyhow!(
                "--user-uid and --user-gid must be provided together"
            ));
        }
    }

    if crate::which("git").is_none() {
        return Err(anyhow::anyhow!(
            "the devcontainer image does not have git installed, \
             add it to your Dockerfile (e.g. `apt-get install -y git`)"
        ));
    }

    let mut has_repo = cmd
        .repo_path
        .join(".git")
        .try_exists()
        .context("checking for a baked repository")?;
    if !has_repo {
        match cmd.workspace_clone {
            WorkspaceCloneMode::Local => {
                Command::new("git")
                    .args(["clone", &format!("file://{BUILD_GIT_DIR_PATH}")])
                    .arg(&cmd.repo_path)
                    .success()
                    .context("cloning repository from build-time git dir")?;
                has_repo = true;
            }
            WorkspaceCloneMode::Skip => {
                // Startup runs as the container user, who must own the workspace
                // even when its parent directory is only writable by root.
                fs::create_dir_all(&cmd.repo_path).context("creating workspace directory")?;
            }
        }
    }

    // If the base image already had a .git (e.g. from COPY), it may
    // contain host-side hooks that reference binaries outside the
    // container.  Remove them so the pod server can install its own.
    if has_repo {
        remove_host_hooks(&cmd.repo_path)?;
    }

    // Ensure the repo is owned by the container user.  The base image
    // may have created it under a different UID (e.g. COPY --chown).
    // Trailing colon makes chown use the user's primary group.
    let user_colon = format!("{}:", cmd.user);
    let status = Command::new("chown")
        .args(["-R", &user_colon])
        .arg(&cmd.repo_path)
        .status()
        .context("setting repository ownership")?;
    if !status.success() {
        return Err(anyhow::anyhow!("chown failed"));
    }

    // Git commands during preparation run as root, while the workspace
    // belongs to the container user. Trust this path for both users.
    let repo_path_str = cmd.repo_path.display().to_string();
    let status = Command::new("git")
        .args([
            "config",
            "--system",
            "--add",
            "safe.directory",
            &repo_path_str,
        ])
        .status()
        .context("setting safe.directory")?;
    if !status.success() {
        return Err(anyhow::anyhow!("git config safe.directory failed"));
    }

    if let Some(ref version) = cmd.claude_version {
        install_claude_cli(version)?;
    }

    if let Some(ref version) = cmd.pi_version {
        install_pi_cli(version)?;
    }

    if let Some(ref version) = cmd.codex_version {
        install_codex_cli(version)?;
    }

    if let Some(ref version) = cmd.grok_version {
        install_grok_cli(version)?;
    }

    if cmd.inject_system_prompt {
        write_system_prompt(cmd.description_file.as_deref())?;
        if container_has_codex() {
            write_codex_system_prompt(&cmd.user, cmd.description_file.as_deref())?;
        }
        if container_has_pi() {
            write_pi_system_prompt(&cmd.user, cmd.description_file.as_deref())?;
        }
        if container_has_grok() {
            write_grok_system_prompt(&cmd.user, cmd.description_file.as_deref())?;
        }
    }

    // Record the resolved container user so container-exec and
    // container-serve can switch to it at runtime.
    fs::write(crate::switch_user::USER_FILE, &cmd.user)
        .context("writing container user to /opt/rumpelpod/user")?;

    // Let the container user write to /opt/rumpelpod (e.g. the server token
    // file).  The binary keeps its 755 permissions regardless of owner.
    let user_and_group = format!("{user}:", user = cmd.user);
    let status = Command::new("chown")
        .args(["-R", &user_and_group, "/opt/rumpelpod"])
        .status()
        .context("setting /opt/rumpelpod ownership")?;
    if !status.success() {
        return Err(anyhow::anyhow!("chown /opt/rumpelpod failed"));
    }

    create_mount_targets(&cmd.mount_targets, &cmd.user)?;

    Ok(())
}

/// Pre-create each mount target directory owned by the container user.
///
/// Docker synthesizes a root-owned directory at the mount target when
/// one does not already exist in the image, so a fresh volume or tmpfs
/// ends up root-owned and unwritable by a non-root image USER.  For
/// volumes, the initial permissions are also copied from the target
/// directory, so pre-creating it with the right owner fixes both the
/// mount point itself and the volume contents on first use.
fn create_mount_targets(targets: &[String], user: &str) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }

    let pw = crate::switch_user::resolve_user(user)?;

    for target in targets {
        fs::create_dir_all(target)
            .with_context(|| format!("creating mount target dir '{target}'"))?;
        std::os::unix::fs::chown(target, Some(pw.uid.as_raw()), Some(pw.gid.as_raw()))
            .with_context(|| format!("chowning mount target '{target}' to '{user}'"))?;
    }
    Ok(())
}

/// Generate the system prompt describing the rumpelpod environment.
///
/// When `description_file` is Some, includes instructions telling the
/// agent to write the merge commit message into that file.
pub fn system_prompt(description_file: Option<&str>) -> String {
    let mut prompt = indoc! {"
        You are running inside a rumpelpod, an isolated devcontainer.

        Git remotes:
        `host/` has branches from the host repo.
        `rumpelpod/` has branches from other pods on the same repo.

        Always commit your changes. The user interacts with your work via git, not by looking at the working tree.
        Committing automatically attempts to push to the host repo.
        Host disconnections are expected; automatic Git sync resumes on reconnect.
        Fetching from these remotes is not automatic; run `git fetch` explicitly when you need updates.
    "}
    .to_string();

    if let Some(path) = description_file {
        prompt.push_str(&formatdoc! {"

            Commit a `{path}` file at the repo root, formatted like a git commit message, that describes your branch for the merge commit message.
            Create it with your first commit and update it as your work evolves.
            The host will use its contents as the merge commit message and remove the file after merging.
        "});
    }

    prompt
}

/// Write /etc/claude-code/CLAUDE.md so Claude understands the container
/// layout and git remote conventions.
fn write_system_prompt(description_file: Option<&str>) -> Result<()> {
    let dir = Path::new("/etc/claude-code");
    fs::create_dir_all(dir).context("creating /etc/claude-code")?;
    fs::write(dir.join("CLAUDE.md"), system_prompt(description_file))
        .context("writing /etc/claude-code/CLAUDE.md")
}

/// Append the rumpelpod system prompt to the container user's
/// `~/.codex/AGENTS.md`.  Codex loads this global instructions file for
/// every session regardless of cwd; a repo-tree AGENTS.md would only be
/// read inside the project root, and a filesystem-root `/AGENTS.md` is
/// above the project root and never read.  Appends rather than
/// overwrites so a base image's existing file is preserved.
fn write_codex_system_prompt(user: &str, description_file: Option<&str>) -> Result<()> {
    let pw = crate::switch_user::resolve_user(user)?;
    let codex_dir = pw.dir.join(".codex");
    fs::create_dir_all(&codex_dir).with_context(|| {
        let d = codex_dir.display();
        format!("creating {d}")
    })?;
    let path = codex_dir.join("AGENTS.md");

    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| {
            let p = path.display();
            format!("opening {p} for append")
        })?;
    let prompt = system_prompt(description_file);
    // Separate from any existing content with a blank line.
    if path.metadata().is_ok_and(|m| m.len() > 0) {
        file.write_all(b"\n")
            .context("writing AGENTS.md separator")?;
    }
    file.write_all(prompt.as_bytes())
        .context("writing rumpelpod prompt to AGENTS.md")?;
    drop(file);

    std::os::unix::fs::chown(&codex_dir, Some(pw.uid.as_raw()), Some(pw.gid.as_raw()))
        .with_context(|| {
            let d = codex_dir.display();
            format!("chowning {d}")
        })?;
    std::os::unix::fs::chown(&path, Some(pw.uid.as_raw()), Some(pw.gid.as_raw())).with_context(
        || {
            let p = path.display();
            format!("chowning {p}")
        },
    )
}

/// Append the rumpelpod system prompt to ~/.pi/agent/SYSTEM.md (the
/// container user's home) so pi understands the container layout and
/// git remote conventions.
///
/// pi reads its global system prompt from the per-user agent dir, so
/// this is written under the container user's home rather than a fixed
/// path like claude/codex.  Appends rather than overwrites so a base
/// image's existing file is preserved.  The whole ~/.pi subtree is
/// chowned to the container user so the runtime config copy (which
/// runs as that user) can write auth/settings alongside it.
fn write_pi_system_prompt(user: &str, description_file: Option<&str>) -> Result<()> {
    let pw = crate::switch_user::resolve_user(user)?;
    let agent_dir = pw.dir.join(".pi/agent");
    let agent_dir_display = agent_dir.display();
    fs::create_dir_all(&agent_dir).with_context(|| format!("creating {agent_dir_display}"))?;
    let system_md = agent_dir.join("SYSTEM.md");
    let system_md_display = system_md.display();

    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&system_md)
        .with_context(|| format!("opening {system_md_display} for append"))?;
    let prompt = system_prompt(description_file);
    // Separate from any existing content with a blank line.
    if system_md.metadata().is_ok_and(|m| m.len() > 0) {
        file.write_all(b"\n")
            .context("writing SYSTEM.md separator")?;
    }
    file.write_all(prompt.as_bytes())
        .with_context(|| format!("writing rumpelpod prompt to {system_md_display}"))?;
    drop(file);

    let pi_root = pw.dir.join(".pi");
    let user_colon = format!("{user}:");
    let status = Command::new("chown")
        .args(["-R", &user_colon])
        .arg(&pi_root)
        .status()
        .context("setting ~/.pi ownership")?;
    if !status.success() {
        return Err(anyhow::anyhow!("chown ~/.pi failed"));
    }
    Ok(())
}

/// Write the rumpelpod system prompt to ~/.grok/rules/rumpelpod.md so
/// grok understands the container layout and git remote conventions.
fn write_grok_system_prompt(user: &str, description_file: Option<&str>) -> Result<()> {
    let pw = crate::switch_user::resolve_user(user)?;
    let rules_dir = pw.dir.join(".grok/rules");
    let rules_dir_display = rules_dir.display();
    fs::create_dir_all(&rules_dir).with_context(|| format!("creating {rules_dir_display}"))?;
    let path = rules_dir.join("rumpelpod.md");
    let path_display = path.display();
    fs::write(&path, system_prompt(description_file))
        .with_context(|| format!("writing rumpelpod prompt to {path_display}"))?;

    let grok_root = pw.dir.join(".grok");
    let user_colon = format!("{user}:");
    let status = Command::new("chown")
        .args(["-R", &user_colon])
        .arg(&grok_root)
        .status()
        .context("setting ~/.grok ownership")?;
    if !status.success() {
        return Err(anyhow::anyhow!("chown ~/.grok failed"));
    }
    Ok(())
}

fn download_cli_asset(url: &str, label: &str) -> Result<Vec<u8>> {
    download_cli_asset_with_timeouts(
        url,
        label,
        CLI_DOWNLOAD_CONNECT_TIMEOUT,
        CLI_DOWNLOAD_READ_TIMEOUT,
    )
}

fn cli_download_client_with_timeouts(
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<reqwest::Client> {
    // Release assets can be large enough for active slow transfers to exceed
    // a total request deadline; read_timeout still fails stalled transfers.
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
        .build()
        .context("building CLI download HTTP client")
}

fn download_cli_asset_with_timeouts(
    url: &str,
    label: &str,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<Vec<u8>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building CLI download runtime")?;

    runtime.block_on(async {
        let client = cli_download_client_with_timeouts(connect_timeout, read_timeout)?;
        let response = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("downloading {label} from {url}"))?;
        let response = response
            .error_for_status()
            .with_context(|| format!("downloading {label} from {url}"))?;
        let data = response
            .bytes()
            .await
            .with_context(|| format!("reading {label} from {url}"))?;

        Ok(data.to_vec())
    })
}

/// Download and install the Claude CLI at a specific version.
///
/// Skips if a `claude` binary is already present.
fn install_claude_cli(version: &str) -> Result<()> {
    let bin_path = Path::new(crate::daemon::CLAUDE_CONTAINER_BIN);
    if bin_path.exists() {
        return Ok(());
    }
    if Command::new("claude")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Ok(());
    }

    let platform = match std::env::consts::ARCH {
        "x86_64" => "linux-x64",
        "aarch64" => "linux-arm64",
        other => return Err(anyhow::anyhow!("unsupported architecture '{other}'")),
    };

    let url = format!("{CLAUDE_CODE_DIST_BUCKET}/{version}/{platform}/claude");
    let data = download_cli_asset(&url, "Claude CLI binary")?;

    if let Some(parent) = bin_path.parent() {
        fs::create_dir_all(parent).context("creating /opt/rumpelpod/bin")?;
    }
    fs::write(bin_path, &data).context("writing Claude CLI binary")?;
    fs::set_permissions(bin_path, fs::Permissions::from_mode(0o755))
        .context("making Claude CLI binary executable")?;

    Ok(())
}

fn install_codex_cli(version: &str) -> Result<()> {
    ensure_codex_daemon_ps()?;
    // The musl releases run independently of the devcontainer's libc.
    let target = match std::env::consts::ARCH {
        "x86_64" => "x86_64-unknown-linux-musl",
        "aarch64" => "aarch64-unknown-linux-musl",
        other => return Err(anyhow::anyhow!("unsupported architecture '{other}'")),
    };

    let asset = format!("codex-package-{target}.tar.gz");
    let url = format!("https://github.com/openai/codex/releases/download/rust-v{version}/{asset}");
    let data = download_cli_asset(&url, "Codex package")?;

    // Codex locates its manifest and bundled tools relative to the executable.
    // Keep the complete package separate from rumpel's other binaries and state
    // so Codex package discovery cannot include unrelated files.
    let package_dir = Path::new("/opt/rumpelpod/codex");
    fs::create_dir_all("/opt/rumpelpod").context("creating /opt/rumpelpod")?;
    let staging = tempfile::tempdir_in("/opt/rumpelpod").context("staging Codex package")?;
    let decoder = flate2::read::GzDecoder::new(&data[..]);
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(staging.path())
        .with_context(|| format!("extracting {asset}"))?;
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(staging.path().join("codex-package.json"))
            .context("reading Codex package manifest")?,
    )
    .context("parsing Codex package manifest")?;
    if manifest["layoutVersion"] != 1
        || manifest["version"] != version
        || manifest["target"] != target
        || manifest["variant"] != "codex"
        || manifest["entrypoint"] != "bin/codex"
        || manifest["resourcesDir"] != "codex-resources"
        || manifest["pathDir"] != "codex-path"
    {
        return Err(anyhow::anyhow!(
            "unexpected Codex package manifest for {version} ({target}): {manifest}"
        ));
    }
    for executable in [
        "bin/codex",
        "bin/codex-code-mode-host",
        "codex-path/rg",
        "codex-resources/bwrap",
    ] {
        let metadata = fs::metadata(staging.path().join(executable))
            .with_context(|| format!("checking Codex package executable {executable}"))?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(anyhow::anyhow!(
                "Codex package executable {executable} is not an executable file"
            ));
        }
    }

    fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o755))
        .context("making Codex package accessible to pod users")?;
    match fs::remove_dir_all(package_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("replacing Codex package"),
    }
    fs::rename(staging.path(), package_dir).context("installing Codex package")?;

    fs::create_dir_all("/opt/rumpelpod/bin").context("creating /opt/rumpelpod/bin")?;
    for (name, destination) in [
        ("codex", crate::daemon::CODEX_CONTAINER_BIN),
        (
            "codex-code-mode-host",
            crate::daemon::CODEX_CODE_MODE_HOST_CONTAINER_BIN,
        ),
    ] {
        match fs::remove_file(destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("replacing {destination}")),
        }
        std::os::unix::fs::symlink(package_dir.join("bin").join(name), destination)
            .with_context(|| format!("linking {destination} to Codex package"))?;
    }
    Ok(())
}

/// Native Codex uses ps to identify its detached processes. BusyBox ps lacks
/// these options even though the musl Codex binary itself runs on Alpine.
fn ensure_codex_daemon_ps() -> Result<()> {
    if codex_daemon_ps_works()? {
        return Ok(());
    }
    if crate::which("apt-get").is_some() {
        run_pkg_install("apt-get", &[&["update"], &["install", "-y", "procps"]])?;
    } else if crate::which("apk").is_some() {
        run_pkg_install("apk", &[&["add", "--no-cache", "procps"]])?;
    } else {
        return Err(anyhow::anyhow!(
            "Codex's native daemon requires procps ps; install procps (procps-ng on some distributions) in the devcontainer image"
        ));
    }
    if !codex_daemon_ps_works()? {
        return Err(anyhow::anyhow!(
            "installed ps does not support Codex's native daemon"
        ));
    }
    Ok(())
}

fn codex_daemon_ps_works() -> Result<bool> {
    let output = match Command::new("ps")
        .args([
            "-p",
            &std::process::id().to_string(),
            "-o",
            "stat=",
            "-o",
            "lstart=",
        ])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("checking ps for Codex's native daemon"),
    };
    Ok(output.status.success() && !output.stdout.is_empty())
}

/// Install the pi coding agent CLI at a specific version via npm.
///
/// pi is a Node.js program (not a self-contained binary like claude or
/// codex), so this first provisions a new-enough Node runtime, then
/// `npm install -g`s the pinned package under /opt/rumpelpod (yielding
/// /opt/rumpelpod/bin/pi).  Skips if a `pi` binary is already present.
fn install_pi_cli(version: &str) -> Result<()> {
    if container_has_pi() {
        return Ok(());
    }

    let node_bin_dir = ensure_node()?;

    // Prepend the resolved node bin dir so npm's `#!/usr/bin/env node`
    // shim resolves and npm's own `node` spawns use this runtime.
    let path_env = match std::env::var_os("PATH") {
        Some(existing) => {
            let mut p = node_bin_dir.clone().into_os_string();
            p.push(":");
            p.push(existing);
            p
        }
        None => node_bin_dir.clone().into_os_string(),
    };

    let npm = node_bin_dir.join("npm");
    let npm = if npm.exists() {
        npm
    } else {
        PathBuf::from("npm")
    };

    let spec = format!("{PI_NPM_PACKAGE}@{version}");
    let status = Command::new(&npm)
        .args([
            "install",
            "-g",
            "--prefix",
            "/opt/rumpelpod",
            // pi publishes an npm-shrinkwrap, so install scripts are not
            // needed; skipping them mirrors pi's own installer.
            "--ignore-scripts",
            "--no-fund",
            "--no-audit",
            "--loglevel=error",
        ])
        .arg(&spec)
        .env("PATH", &path_env)
        .status()
        .with_context(|| format!("running npm install for {spec}"))?;
    if !status.success() {
        return Err(anyhow::anyhow!("npm install {spec} failed"));
    }

    let bin_path = Path::new(crate::daemon::PI_CONTAINER_BIN);
    if !bin_path.exists() {
        let bin_path = bin_path.display();
        return Err(anyhow::anyhow!(
            "pi binary missing at {bin_path} after npm install"
        ));
    }
    Ok(())
}

/// Ensure a Node.js runtime that satisfies pi's minimum version is
/// available, returning the directory containing its `node`/`npm`.
///
/// Mirrors pi's `install.sh` Linux logic: prefer an already-usable
/// `node`, then the base image's package manager (apt or apk), and fall
/// back to a standalone Node download when the packaged version is too
/// old (as on debian stable).  Fails hard if none of these yield a
/// new-enough runtime.
fn ensure_node() -> Result<PathBuf> {
    if let Some(dir) = usable_node_bin_dir() {
        return Ok(dir);
    }

    // Install via the base image's package manager, then re-check: the
    // packaged node may still be too old, in which case we fall through
    // to the standalone download.
    if crate::which("apt-get").is_some() {
        run_pkg_install(
            "apt-get",
            &[&["update"], &["install", "-y", "nodejs", "npm"]],
        )?;
        if let Some(dir) = usable_node_bin_dir() {
            return Ok(dir);
        }
    } else if crate::which("apk").is_some() {
        run_pkg_install("apk", &[&["add", "--no-cache", "nodejs", "npm"]])?;
        if let Some(dir) = usable_node_bin_dir() {
            return Ok(dir);
        }
    }

    install_node_standalone()
}

/// Run a sequence of package-manager invocations (e.g. apt-get update,
/// then install).  Errors if any step fails.
fn run_pkg_install(manager: &str, arg_sets: &[&[&str]]) -> Result<()> {
    for args in arg_sets {
        let status = Command::new(manager)
            .args(*args)
            .status()
            .with_context(|| format!("running {manager} to install agent dependencies"))?;
        if !status.success() {
            return Err(anyhow::anyhow!("{manager} {args:?} failed"));
        }
    }
    Ok(())
}

/// Return the directory holding `node`/`npm` if a new-enough Node.js is
/// already on PATH, else None.
fn usable_node_bin_dir() -> Option<PathBuf> {
    let node = crate::which("node")?;
    crate::which("npm")?;
    let output = Command::new(&node)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout);
    if !node_version_at_least(&version, PI_MIN_NODE) {
        return None;
    }
    node.parent().map(Path::to_path_buf)
}

/// Whether `version` (e.g. "v22.20.0") is at least `min`.
fn node_version_at_least(version: &str, min: (u64, u64, u64)) -> bool {
    let mut parts = version.trim().trim_start_matches('v').split('.');
    let parse = |p: Option<&str>| -> Option<u64> {
        p.map(|s| s.trim_matches(|c: char| !c.is_ascii_digit()))
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse().ok())
    };
    let Some(major) = parse(parts.next()) else {
        return false;
    };
    let minor = parse(parts.next()).unwrap_or(0);
    let patch = parse(parts.next()).unwrap_or(0);
    (major, minor, patch) >= min
}

/// Download and unpack a standalone Node.js v22.x into /opt/rumpelpod,
/// symlinking node/npm/npx onto the default PATH so pi's npm shim
/// resolves at runtime.  Returns the directory holding the binaries.
///
/// Uses the official `.tar.gz` (not `.tar.xz`) so extraction reuses the
/// already-vendored flate2 + tar crates without an xz dependency.
fn install_node_standalone() -> Result<PathBuf> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => return Err(anyhow::anyhow!("unsupported architecture '{other}'")),
    };

    // Resolve the exact latest-v22.x filename from SHASUMS256.txt rather
    // than pinning a Node patch release that may be pruned from the
    // mirror (mirrors pi's install.sh).
    let base = "https://nodejs.org/dist/latest-v22.x";
    let shasums = download_cli_asset(&format!("{base}/SHASUMS256.txt"), "Node.js checksums")?;
    let shasums = String::from_utf8_lossy(&shasums);
    let suffix = format!("-linux-{arch}.tar.gz");
    let filename = shasums
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .find(|name| name.starts_with("node-v") && name.ends_with(&suffix))
        .ok_or_else(|| anyhow::anyhow!("no Node.js linux-{arch} tarball in SHASUMS256.txt"))?
        .to_string();

    let data = download_cli_asset(&format!("{base}/{filename}"), "Node.js tarball")?;

    let dest = Path::new("/opt/rumpelpod");
    let decoder = flate2::read::GzDecoder::new(&data[..]);
    let mut archive = tar::Archive::new(decoder);
    archive.unpack(dest).context("extracting Node.js tarball")?;

    // The tarball unpacks to <dest>/node-v<ver>-linux-<arch>/.
    let top = filename.trim_end_matches(".tar.gz");
    let bin_dir = dest.join(top).join("bin");

    for name in ["node", "npm", "npx"] {
        let target = bin_dir.join(name);
        if !target.exists() {
            continue;
        }
        let link = Path::new("/usr/local/bin").join(name);
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).context("creating /usr/local/bin")?;
        }
        // Replace any stale (too-old) binary the package manager left.
        match fs::remove_file(&link) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let link = link.display();
                return Err(anyhow::Error::from(e).context(format!("removing {link}")));
            }
        }
        std::os::unix::fs::symlink(&target, &link).with_context(|| {
            let link = link.display();
            format!("symlinking {link} -> Node.js binary")
        })?;
    }

    Ok(bin_dir)
}

/// Download and install the specified Grok CLI release for this architecture.
///
/// Skips only when the requested version is already present. A different Grok
/// supplied by the base image must not change the prepared pod's version.
/// xAI publishes a single statically-linked binary per platform (no archive),
/// so the download is written straight to the target path.
fn install_grok_cli(version: &str) -> Result<()> {
    let bin_path = Path::new(crate::daemon::GROK_CONTAINER_BIN);
    if bin_path.exists() {
        if grok_version_at(bin_path).as_deref() == Some(version) {
            return Ok(());
        }
    } else if grok_version_at(Path::new("grok")).as_deref() == Some(version) {
        return Ok(());
    }

    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => return Err(anyhow::anyhow!("unsupported architecture '{other}'")),
    };

    let url = format!("https://x.ai/cli/grok-{version}-linux-{arch}");
    let data = download_cli_asset(&url, "Grok CLI binary")?;

    if let Some(parent) = bin_path.parent() {
        fs::create_dir_all(parent).context("creating /opt/rumpelpod/bin")?;
    }
    fs::write(bin_path, &data).context("writing grok binary")?;
    fs::set_permissions(bin_path, fs::Permissions::from_mode(0o755))
        .context("making grok binary executable")?;

    Ok(())
}

fn grok_version_at(bin: &Path) -> Option<String> {
    let output = Command::new(bin)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    Some(parse_grok_version(&raw)?.to_string())
}

/// Strip host-side hook lines that were baked into the image (e.g. via
/// `COPY` in the Dockerfile).  Host hooks reference binary paths that
/// do not exist inside the container.  Only the exact lines produced
/// by the host hook shim are removed; any user hook code is preserved.
fn remove_host_hooks(repo_path: &Path) -> Result<()> {
    let hooks_dir = repo_path.join(".git/hooks");
    if !hooks_dir.is_dir() {
        return Ok(());
    }

    for entry in fs::read_dir(&hooks_dir).context("reading hooks directory")? {
        let entry = entry.context("reading hooks entry")?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let cleaned = crate::gateway::strip_host_hooks(&content);
        if cleaned == content {
            continue;
        }
        // If the file is now just a shebang (no real code), remove it
        // entirely so the pod server knows this is a first entry and
        // can sanitize malformed checkouts.
        let has_code = cleaned
            .lines()
            .any(|l| !l.is_empty() && !l.starts_with("#!"));
        if has_code {
            fs::write(&path, cleaned).with_context(|| {
                let path = path.display();
                format!("rewriting hook {path}")
            })?;
        } else {
            fs::remove_file(&path).with_context(|| {
                let path = path.display();
                format!("removing empty hook {path}")
            })?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn workspace_clone_skip_context_does_not_read_host_git() {
        let temp = tempfile::tempdir().expect("create test directory");
        let git_dir = temp.path().join("missing-host-git");
        let binary = temp.path().join("rumpel");
        fs::write(&binary, "test binary").expect("write binary fixture");
        let context = assemble_build_context(
            "example:latest",
            WorkspaceCloneMode::Skip,
            &git_dir,
            &[("rumpel-linux-amd64".to_string(), binary)],
            Path::new("/workspace"),
            "root",
            None,
            None,
            None,
            None,
            None,
            &[],
            false,
            None,
            "{}",
            &[],
        )
        .expect("skip builds must not need the host Git directory");
        assert!(!context.path().join("gateway-git").exists());
        let dockerfile = fs::read_to_string(context.path().join("Dockerfile"))
            .expect("read generated Dockerfile");
        assert!(!dockerfile.contains("gateway"), "{dockerfile}");
        assert!(!dockerfile.contains(BUILD_GIT_DIR_PATH), "{dockerfile}");
    }

    #[test]
    fn workspace_clone_local_snapshot_is_independent_of_worktrees_and_alternates() {
        let temporary = tempfile::tempdir().unwrap();
        let upstream = temporary.path().join("upstream");
        let source = temporary.path().join("source");
        let linked = temporary.path().join("linked");
        Command::new("git")
            .args(["init", "--initial-branch=main"])
            .arg(&upstream)
            .success()
            .unwrap();
        fs::write(upstream.join("marker.txt"), "main\n").unwrap();
        Command::new("git")
            .args(["add", "marker.txt"])
            .current_dir(&upstream)
            .success()
            .unwrap();
        Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--no-gpg-sign",
                "-m",
                "Main source",
            ])
            .current_dir(&upstream)
            .success()
            .unwrap();
        Command::new("git")
            .args(["clone", "--shared", "--template="])
            .arg(&upstream)
            .arg(&source)
            .success()
            .unwrap();
        assert!(source.join(".git/objects/info/alternates").exists());
        Command::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "-b",
                "linked",
            ])
            .arg(&linked)
            .current_dir(&source)
            .success()
            .unwrap();
        fs::write(linked.join("marker.txt"), "linked\n").unwrap();
        let payload = b"snapshot LFS data\n";
        let oid = hex::encode(Sha256::digest(payload));
        fs::write(
            linked.join("payload.bin"),
            formatdoc! {"
            version https://git-lfs.github.com/spec/v1
            oid sha256:{oid}
            size {size}
        ", size = payload.len()},
        )
        .unwrap();
        Command::new("git")
            .args(["add", "marker.txt", "payload.bin"])
            .current_dir(&linked)
            .success()
            .unwrap();
        Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--no-gpg-sign",
                "-m",
                "Linked source",
            ])
            .current_dir(&linked)
            .success()
            .unwrap();
        let linked_repo = git2::Repository::open(&linked).unwrap();
        let linked_head = linked_repo.head().unwrap().target().unwrap();
        let source_repo = git2::Repository::open(&source).unwrap();
        let common = source_repo.commondir();
        fs::write(
            common.join("rumpelpod-client.json"),
            "private checkout identity",
        )
        .unwrap();
        source_repo
            .config()
            .unwrap()
            .set_str(
                "http.https://private.example/.extraHeader",
                "Authorization: Bearer private-header",
            )
            .unwrap();
        let lfs_object = common
            .join("lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(&oid);
        fs::create_dir_all(lfs_object.parent().unwrap()).unwrap();
        fs::write(&lfs_object, payload).unwrap();
        let unused_oid = hex::encode(Sha256::digest(b"uncommitted private payload"));
        let unused = common
            .join("lfs/objects")
            .join(&unused_oid[..2])
            .join(&unused_oid[2..4])
            .join(&unused_oid);
        fs::create_dir_all(unused.parent().unwrap()).unwrap();
        fs::write(unused, b"uncommitted private payload").unwrap();
        let mut snapshots = Vec::new();
        for detached in [false, true] {
            if detached {
                linked_repo.set_head_detached(linked_head).unwrap();
                let names: Vec<_> = source_repo
                    .references()
                    .unwrap()
                    .map(|reference| reference.unwrap().name().unwrap().to_string())
                    .collect();
                for name in names {
                    source_repo.find_reference(&name).unwrap().delete().unwrap();
                }
            }
            let context = tempfile::tempdir_in(temporary.path()).unwrap();
            export_git_snapshot(linked_repo.path(), context.path()).unwrap();
            let snapshot = context.path().join("gateway-git");
            let repository = git2::Repository::open_bare(&snapshot).unwrap();
            assert_eq!(repository.head().unwrap().target(), Some(linked_head));
            assert!(repository.is_bare());
            assert!(!snapshot.join("commondir").exists());
            assert!(!snapshot.join("worktrees").exists());
            assert!(!snapshot.join("objects/info/alternates").exists());
            assert!(!snapshot.join("rumpelpod-client.json").exists());
            let config = fs::read_to_string(snapshot.join("config")).unwrap();
            assert!(!config.contains("private-header"));
            assert!(!config.contains("snapshot-source"));
            assert!(!config.contains(source.to_str().unwrap()));
            let copied = snapshot
                .join("lfs/objects")
                .join(&oid[..2])
                .join(&oid[2..4])
                .join(&oid);
            assert_eq!(fs::read(copied).unwrap(), payload);
            assert!(!snapshot
                .join("lfs/objects")
                .join(&unused_oid[..2])
                .join(&unused_oid[2..4])
                .join(&unused_oid)
                .exists());
            snapshots.push(context);
        }
        // Neither snapshot may retain a dependency on either object store.
        fs::remove_dir_all(&source).unwrap();
        fs::remove_dir_all(&upstream).unwrap();
        for (index, context) in snapshots.iter().enumerate() {
            let snapshot = context.path().join("gateway-git");
            Command::new("git")
                .arg("--git-dir")
                .arg(&snapshot)
                .args(["fsck", "--full", "--no-reflogs"])
                .success()
                .unwrap();
            let checkout = temporary.path().join(format!("checkout-{index}"));
            Command::new("git")
                .args(["clone", "--no-local", "--template="])
                .arg(&snapshot)
                .arg(&checkout)
                .success()
                .unwrap();
            assert_eq!(fs::read(checkout.join("marker.txt")).unwrap(), b"linked\n");
        }
    }

    #[test]
    fn codex_version_changes_prepared_image_tag() {
        let first = LocalCodexInfo {
            version: "0.145.0".to_string(),
        };
        let second = LocalCodexInfo {
            version: "0.146.0".to_string(),
        };
        let tag = |codex_info| {
            compute_prepared_tag(
                "example:latest",
                WorkspaceCloneMode::Local,
                Path::new("/workspace"),
                "root",
                None,
                None,
                None,
                Some(codex_info),
                None,
                &[],
                false,
                None,
                "{}",
                &[],
            )
        };

        assert_ne!(tag(&first), tag(&second));
    }

    #[test]
    fn grok_version_changes_prepared_image_tag() {
        let first = LocalGrokInfo {
            version: "0.2.111".to_string(),
        };
        let second = LocalGrokInfo {
            version: "0.2.112".to_string(),
        };
        let tag = |grok_info| {
            compute_prepared_tag(
                "example:latest",
                WorkspaceCloneMode::Local,
                Path::new("/workspace"),
                "root",
                None,
                None,
                None,
                None,
                Some(grok_info),
                &[],
                false,
                None,
                "{}",
                &[],
            )
        };

        assert_ne!(tag(&first), tag(&second));
    }

    #[test]
    fn grok_version_parser_accepts_release_versions() {
        assert_eq!(
            parse_grok_version("grok 0.2.111 (94172f2aa4) [stable]\n"),
            Some("0.2.111")
        );
        assert_eq!(parse_grok_version("grok 0.2.111\n"), Some("0.2.111"));
        assert_eq!(
            parse_grok_version("grok 0.3.0-rc.1 extra\n"),
            Some("0.3.0-rc.1")
        );
        assert_eq!(parse_grok_version("0.2.111\n"), None);
        assert_eq!(parse_grok_version("grok ../../latest\n"), None);
        assert_eq!(parse_grok_version("grok\n"), None);
    }

    #[test]
    fn grok_detection_rejects_unrecognized_version_output() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let bin = dir.path().join("grok");
        fs::write(&bin, "#!/bin/sh\necho 'unexpected output'\n").expect("write fake grok");
        let mut permissions = fs::metadata(&bin).expect("stat fake grok").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&bin, permissions).expect("chmod fake grok");

        let result = crate::async_runtime::block_on(detect_local_grok(Some(&bin)));
        let Err(error) = result else {
            panic!("unrecognized Grok version output should fail detection");
        };
        assert!(
            error
                .to_string()
                .contains("unsupported Grok version output"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn grok_version_is_passed_to_prepare_image() {
        let info = LocalGrokInfo {
            version: "9.9.9".to_string(),
        };
        let dockerfile = generate_dockerfile(
            "example:latest",
            WorkspaceCloneMode::Local,
            Path::new("/workspace"),
            "root",
            None,
            None,
            None,
            None,
            Some(&info),
            &[],
            false,
            None,
        );
        assert!(
            dockerfile.contains("--grok-version '9.9.9'"),
            "dockerfile should pin the detected grok version: {dockerfile}"
        );
        assert!(
            !dockerfile.contains("--install-grok"),
            "dockerfile should not use the unversioned grok flag: {dockerfile}"
        );
    }

    #[test]
    fn codex_version_parser_accepts_release_versions_only() {
        assert_eq!(parse_codex_version("codex-cli 0.146.0\n"), Some("0.146.0"));
        assert_eq!(
            parse_codex_version("codex-cli 0.147.0-alpha.2\n"),
            Some("0.147.0-alpha.2")
        );
        assert_eq!(parse_codex_version("0.146.0\n"), None);
        assert_eq!(parse_codex_version("codex-cli 0.146.0 extra\n"), None);
        assert_eq!(parse_codex_version("codex-cli ../../latest\n"), None);
    }

    #[test]
    fn codex_detection_rejects_unrecognized_version_output() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let bin = dir.path().join("codex");
        fs::write(&bin, "#!/bin/sh\necho 'unexpected output'\n").expect("write fake codex");
        let mut permissions = fs::metadata(&bin).expect("stat fake codex").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&bin, permissions).expect("chmod fake codex");

        let result = crate::async_runtime::block_on(detect_local_codex(Some(&bin)));
        let Err(error) = result else {
            panic!("unrecognized Codex version output should fail detection");
        };
        assert!(
            error
                .to_string()
                .contains("unsupported Codex version output"),
            "unexpected error: {error:#}"
        );
    }

    fn serve_slow_active_body(mut stream: TcpStream) -> std::io::Result<()> {
        let mut request = [0_u8; 1024];
        let _bytes_read = stream.read(&mut request)?;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n")?;
        stream.flush()?;

        for byte in b"hello" {
            thread::sleep(Duration::from_millis(50));
            stream.write_all(&[*byte])?;
            stream.flush()?;
        }

        Ok(())
    }

    #[test]
    fn cli_download_client_allows_slow_active_body() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test listener");
        let addr = listener.local_addr().expect("read test listener addr");
        let server = thread::spawn(move || -> std::io::Result<()> {
            let (stream, _) = listener.accept()?;
            serve_slow_active_body(stream)
        });

        let start = Instant::now();
        let url = format!("http://{addr}/cli");
        let data = download_cli_asset_with_timeouts(
            &url,
            "test CLI body",
            Duration::from_secs(1),
            Duration::from_millis(120),
        )
        .expect("download test response body");

        assert_eq!(&data[..], b"hello");
        assert!(
            start.elapsed() >= Duration::from_millis(200),
            "response completed before the test exceeded the read timeout"
        );
        server
            .join()
            .expect("test server thread panicked")
            .expect("test server failed");
    }
}
