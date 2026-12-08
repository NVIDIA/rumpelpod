// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The `Executor` itself.
//!
//! Dispatches backend-agnostic pod ops to a docker or kubernetes
//! implementation.  Callers interact only with this type; the
//! backend variant is an internal detail.

use std::collections::HashMap;
use std::io::Cursor;
use std::os::unix::process::CommandExt as UnixCommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;

use anyhow::{Context, Result};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, ListParams};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Command as TokioCommand;

use crate::async_command::{AsyncCommandExt, ProcessGroup};
use crate::config::{ContainerEngine, Host};
use crate::daemon::default_docker_socket;
use crate::daemon::host_connection::HostConnection;
use crate::daemon::protocol::PodStatus;
use crate::k8s::K8sClient;

use super::spec::MountType;
use super::{
    ExecOutput, ExecRequest, ExecStreams, PodId, PodSpec, LABEL_DOCKER_POD_NAME,
    LABEL_K8S_POD_NAME, LABEL_K8S_REPO_HASH,
};

#[derive(Clone)]
pub struct Executor {
    inner: Inner,
}

#[derive(Clone)]
enum Inner {
    Docker(DockerBackend),
    Kubernetes(K8sBackend),
}

#[derive(Clone)]
struct DockerBackend {
    engine: ContainerEngine,
    cli_target: DockerCliTarget,
    /// Keeps a CLI-side podman SSH proxy alive for as long as this
    /// executor.  Daemon-side executors point at the per-connection
    /// proxy instead, which outlives them.
    _podman_ssh_proxy: Option<Arc<crate::executor::PodmanSshProxy>>,
}

#[derive(Clone)]
struct K8sBackend {
    client: K8sClient,
}

#[derive(Clone)]
enum DockerCliTarget {
    Local,
    UnixSocket(std::path::PathBuf),
    Ssh { uri: String },
}

impl Executor {
    pub async fn launch_with_manifest(
        &self,
        id: &PodId,
        spec: PodSpec,
        manifest: &crate::pod_metadata::Manifest,
    ) -> Result<String> {
        match &self.inner {
            Inner::Docker(backend) => {
                docker_launch_with_manifest(backend, id, spec, Some(manifest)).await
            }
            Inner::Kubernetes(_) => Err(anyhow::anyhow!(
                "pod metadata is not supported on Kubernetes"
            )),
        }
    }

    pub async fn write_manifest(
        &self,
        container: &str,
        manifest: &crate::pod_metadata::Manifest,
    ) -> Result<()> {
        match &self.inner {
            Inner::Docker(backend) => docker_write_manifest(backend, container, manifest).await,
            Inner::Kubernetes(_) => Err(anyhow::anyhow!(
                "container metadata copies require a Docker engine"
            )),
        }
    }

    pub async fn read_manifest(
        &self,
        container: &str,
    ) -> Result<(crate::pod_metadata::Manifest, String)> {
        let backend = match &self.inner {
            Inner::Docker(backend) => backend,
            Inner::Kubernetes(_) => {
                return Err(anyhow::anyhow!(
                    "pod discovery is not supported on Kubernetes"
                ))
            }
        };
        let output = backend
            .command()
            .args(["inspect", container])
            .success_async()
            .await?;
        let values: Vec<serde_json::Value> = serde_json::from_slice(&output)?;
        let value = values.first().context("container inspection was empty")?;
        let labels = value["Config"]["Labels"]
            .as_object()
            .context("container has no pod labels")?;
        let repo = labels
            .get(crate::pod_metadata::LABEL_REPO)
            .and_then(|v| v.as_str())
            .context("missing repository namespace label")?;
        let name = labels
            .get(LABEL_DOCKER_POD_NAME)
            .and_then(|v| v.as_str())
            .context("missing pod name label")?;
        let instance = labels
            .get(super::LABEL_CREATION)
            .and_then(|v| v.as_str())
            .context("missing pod instance label")?;
        let container_id = value["Id"]
            .as_str()
            .context("missing container ID")?
            .to_string();
        let path = crate::pod_metadata::MANIFEST_PATH;
        let output = backend
            .command()
            .args(["cp", &format!("{container}:{path}"), "-"])
            .output_async()
            .await
            .context("reading pod creation metadata")?;
        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "pod creation metadata unavailable: {}",
                docker_stderr(&output)
            ));
        }
        let mut archive = tar::Archive::new(Cursor::new(output.stdout));
        let mut entries = archive.entries()?;
        let entry = entries.next().context("pod metadata archive was empty")??;
        let manifest: crate::pod_metadata::Manifest =
            serde_json::from_reader(entry).context("parsing pod creation metadata")?;
        manifest.validate(repo, name)?;
        if !manifest.compose_config.is_empty() {
            for (label, expected) in [
                (
                    "com.docker.compose.service",
                    manifest.agent_service.as_str(),
                ),
                (
                    "com.docker.compose.project",
                    manifest.compose_project.as_str(),
                ),
            ] {
                if expected.is_empty()
                    || labels.get(label).and_then(|value| value.as_str()) != Some(expected)
                {
                    return Err(anyhow::anyhow!(
                        "Compose metadata does not match the workspace container's labels."
                    ));
                }
            }
        }
        if manifest.instance != instance {
            return Err(anyhow::anyhow!(
                "pod instance label does not match its metadata"
            ));
        }
        if entries.next().is_some() {
            return Err(anyhow::anyhow!(
                "unexpected entries in pod metadata archive"
            ));
        }
        Ok((manifest, container_id))
    }
    /// Connect to a docker daemon over a unix socket.
    pub fn docker(socket: &std::path::Path, engine: ContainerEngine) -> Result<Self> {
        if engine == ContainerEngine::Auto {
            panic!("docker() called with unresolved container engine auto");
        }
        Ok(Self {
            inner: Inner::Docker(DockerBackend {
                engine,
                cli_target: DockerCliTarget::UnixSocket(socket.to_path_buf()),
                _podman_ssh_proxy: None,
            }),
        })
    }

    /// Connect to a docker daemon through Docker's SSH transport.
    pub fn docker_ssh(ssh_destination: &str) -> Result<Self> {
        let uri = format!("ssh://{ssh_destination}");
        Ok(Self {
            inner: Inner::Docker(DockerBackend {
                engine: ContainerEngine::Docker,
                cli_target: DockerCliTarget::Ssh { uri },
                _podman_ssh_proxy: None,
            }),
        })
    }

    /// Use the local Podman store directly.
    pub fn podman() -> Result<Self> {
        Ok(Self {
            inner: Inner::Docker(DockerBackend {
                engine: ContainerEngine::Podman,
                cli_target: DockerCliTarget::Local,
                _podman_ssh_proxy: None,
            }),
        })
    }

    /// Connect to a remote Podman service through a fresh SSH proxy
    /// owned by this executor.  The daemon uses the per-connection
    /// proxy via [`Self::new_async`] instead; this is for CLI-side use where
    /// no `HostConnection` exists.
    pub fn podman_ssh(ssh_destination: &str) -> Result<Self> {
        let proxy = Arc::new(crate::executor::PodmanSshProxy::start(ssh_destination)?);
        Ok(Self::podman_proxied(proxy))
    }

    /// Connect to a remote Podman service through an already-running
    /// SSH proxy.
    pub fn podman_proxied(proxy: Arc<crate::executor::PodmanSshProxy>) -> Self {
        Self {
            inner: Inner::Docker(DockerBackend {
                engine: ContainerEngine::Podman,
                cli_target: DockerCliTarget::UnixSocket(proxy.socket_path().to_path_buf()),
                _podman_ssh_proxy: Some(proxy),
            }),
        }
    }

    /// Connect to a Docker host without going through the daemon's
    /// `HostConnection` registry.  Used by CLI-side interactive exec
    /// after the daemon has already launched or reconnected the pod.
    pub fn container_host(host: &Host) -> Result<Self> {
        match host {
            Host::Localhost {
                engine: ContainerEngine::Docker,
            } => Self::docker(&default_docker_socket(), ContainerEngine::Docker),
            Host::Localhost {
                engine: ContainerEngine::Podman,
            } => Self::podman(),
            Host::Localhost {
                engine: ContainerEngine::Auto,
            } => {
                panic!("container_host called with unresolved container engine auto")
            }
            Host::Ssh {
                ssh_destination,
                engine: ContainerEngine::Docker,
            } => Self::docker_ssh(ssh_destination),
            Host::Ssh {
                ssh_destination,
                engine: ContainerEngine::Podman,
            } => Self::podman_ssh(ssh_destination),
            Host::Ssh {
                engine: ContainerEngine::Auto,
                ..
            } => {
                panic!("container_host called with unresolved container engine auto")
            }
            Host::Kubernetes { .. } => {
                panic!("container_host called on Kubernetes host")
            }
        }
    }

    /// Connect to a kubernetes cluster via kubeconfig.
    pub fn kubernetes(context: &str, namespace: &str) -> Result<Self> {
        Ok(Self {
            inner: Inner::Kubernetes(K8sBackend {
                client: K8sClient::new(context, namespace)?,
            }),
        })
    }

    /// Build an executor for a given host connection.
    ///
    /// Verifies the host connection before constructing the backend
    /// client.  Failure surfaces to the caller so commands like
    /// `rumpel enter` can report the underlying transport error
    /// directly.
    pub async fn new_async(conn: &HostConnection) -> Result<Self> {
        match conn {
            HostConnection::Localhost(local) => {
                local
                    .ensure_connected_async()
                    .await
                    .context("opening local engine connection")?;
                match local.engine() {
                    ContainerEngine::Docker => {
                        Self::docker(&default_docker_socket(), ContainerEngine::Docker)
                    }
                    ContainerEngine::Podman => Self::podman(),
                    ContainerEngine::Auto => {
                        panic!("localhost connection has unresolved container engine auto")
                    }
                }
            }
            HostConnection::Ssh(ssh) => {
                ssh.ensure_connected_async()
                    .await
                    .context("opening ssh engine transport")?;
                match ssh.engine() {
                    ContainerEngine::Docker => Self::docker_ssh(ssh.destination()),
                    ContainerEngine::Podman => Ok(Self::podman_proxied(ssh.podman_proxy()?)),
                    ContainerEngine::Auto => {
                        panic!("ssh connection has unresolved container engine auto")
                    }
                }
            }
            HostConnection::Kubernetes(k) => {
                let client = k
                    .ensure_client_async()
                    .await
                    .context("opening k8s connection")?;
                Ok(Self {
                    inner: Inner::Kubernetes(K8sBackend { client }),
                })
            }
        }
    }

    /// Create the pod, start it, and wait until it is running.
    ///
    /// On kubernetes this polls for the `Running` phase, surfacing
    /// container-level errors (e.g. ImagePullBackOff).  On docker,
    /// `docker start` is synchronous and no wait is needed.
    ///
    /// Returns the backend's identifier for the new pod: the docker
    /// container id, or the kubernetes pod name.
    pub async fn launch_async(&self, id: &PodId, spec: PodSpec) -> Result<String> {
        match &self.inner {
            Inner::Docker(d) => {
                if !spec.k8s_only.is_empty() {
                    anyhow::bail!(
                        "k8s-only spec fields (node_selector/tolerations) set on a docker launch"
                    );
                }
                docker_launch(d, id, spec).await
            }
            Inner::Kubernetes(k) => {
                if !spec.docker_only.is_empty() {
                    anyhow::bail!(
                        "docker-only spec fields (init/devices/network/security_opt/port_bindings) \
                         set on a kubernetes launch"
                    );
                }
                k8s_launch(k, id, spec).await?;
                Ok(id.as_str().to_string())
            }
        }
    }

    /// Remove a pod.  Idempotent: succeeds if the pod is already gone.
    pub fn delete<T: AsRef<str> + ?Sized>(&self, id: &T) -> Result<()> {
        crate::async_runtime::block_on(self.delete_async(id))
    }

    pub async fn delete_async<T: AsRef<str> + ?Sized>(&self, id: &T) -> Result<()> {
        match &self.inner {
            Inner::Docker(d) => docker_delete(d, id.as_ref()).await,
            Inner::Kubernetes(k) => k.client.delete_pod_async(id.as_ref()).await,
        }
    }

    pub(crate) async fn delete_creation_async(&self, creation: &str) -> Result<()> {
        match &self.inner {
            Inner::Docker(backend) => {
                let filter = format!("label={}={creation}", super::LABEL_CREATION);
                for (list, remove) in [
                    (vec!["ps", "-aq"], vec!["rm", "-f", "-v"]),
                    (vec!["network", "ls", "-q"], vec!["network", "rm"]),
                ] {
                    let output = backend
                        .command()
                        .args(list)
                        .args(["--filter", &filter])
                        .success_async()
                        .await?;
                    for id in String::from_utf8(output)?.lines() {
                        let output = backend
                            .command()
                            .args(&remove)
                            .arg(id)
                            .output_async()
                            .await?;
                        if !output.status.success() && !docker_not_found(&output) {
                            let error = docker_stderr(&output);
                            return Err(anyhow::anyhow!(
                                "removing creation resource {id}: {error}"
                            ));
                        }
                    }
                }
                Ok(())
            }
            Inner::Kubernetes(backend) => backend.client.delete_creation_async(creation).await,
        }
    }

    pub(crate) async fn check_legacy_compose_volumes(&self, project: &str) -> Result<()> {
        let backend = match &self.inner {
            Inner::Docker(backend) => backend,
            Inner::Kubernetes(_) => {
                return Err(anyhow::anyhow!(
                    "Compose volumes cannot belong to Kubernetes"
                ))
            }
        };
        // 0.16 named volumes have reusable names and no creation identity.
        // Leaving the binding permits a retry after deliberate manual cleanup.
        crate::control::bounded("checking 0.16 Compose volumes", async {
            let filter = format!("label=com.docker.compose.project={project}");
            let volumes = backend.command().args(["volume", "ls", "-q", "--filter", &filter]).success_async().await?;
            let volumes = String::from_utf8(volumes)?;
            if !volumes.trim().is_empty() {
                return Err(anyhow::anyhow!("0.16 Compose volumes have no verifiable creation identity and were retained: {}. Inspect and remove only intended leftover volumes, then retry delete, or use delete --forget to retain them and forget the pod.", volumes.split_whitespace().collect::<Vec<_>>().join(", ")));
            }
            Ok(())
        }).await
    }

    /// Resolve a saved creation binding before a legacy name can be used for
    /// control operations. Docker names can be reused after external deletion.
    pub(crate) async fn resolve_instance_id_async(
        &self,
        id: &str,
        instance: &str,
    ) -> Result<Option<String>> {
        crate::control::bounded("checking pod creation identity", async {
            let (identifier, labels) = match &self.inner {
                Inner::Docker(backend) => {
                    let Some(container) = docker_inspect_container_async(backend, id).await? else {
                        return Ok(None);
                    };
                    let labels = container
                        .config
                        .and_then(|config| config.labels)
                        .context("container has no creation labels")?;
                    (container.id.context("container has no backend ID")?, labels)
                }
                Inner::Kubernetes(backend) => {
                    let pods: kube::Api<k8s_openapi::api::core::v1::Pod> = kube::Api::namespaced(
                        backend.client.client().clone(),
                        backend.client.namespace(),
                    );
                    let Some(pod) = pods.get_opt(id).await? else {
                        return Ok(None);
                    };
                    (
                        pod.metadata.name.context("pod has no backend name")?,
                        pod.metadata
                            .labels
                            .context("pod has no creation labels")?
                            .into_iter()
                            .collect(),
                    )
                }
            };
            if labels.get(super::LABEL_CREATION).map(String::as_str) != Some(instance) {
                return Err(anyhow::anyhow!(
                    "Container '{id}' no longer matches this pod's saved creation identity."
                ));
            }
            Ok(Some(identifier))
        })
        .await
    }

    /// Current pod status.  Returns `Gone` when the pod no longer
    /// exists on the backend.
    pub fn status<T: AsRef<str> + ?Sized>(&self, id: &T) -> Result<PodStatus> {
        crate::async_runtime::block_on(self.status_async(id))
    }

    pub async fn status_async<T: AsRef<str> + ?Sized>(&self, id: &T) -> Result<PodStatus> {
        crate::control::bounded("container inspection", async {
            match &self.inner {
                Inner::Docker(d) => docker_status(d, id.as_ref()).await,
                Inner::Kubernetes(k) => k.client.get_pod_status_async(id.as_ref()).await,
            }
        })
        .await
    }

    /// Run a command inside the pod, wait for it to finish, and
    /// collect output.  Enters as the image's USER on both backends;
    /// there is no override, matching k8s's constraint.
    pub async fn exec_async<T: AsRef<str> + ?Sized>(
        &self,
        id: &T,
        req: ExecRequest,
    ) -> Result<ExecOutput> {
        match &self.inner {
            Inner::Docker(d) => docker_exec(d, id.as_ref(), req).await,
            Inner::Kubernetes(k) => k8s_exec(k, id.as_ref(), req).await,
        }
    }

    /// Start a command inside the pod without waiting for it to
    /// finish or collecting output.  Used for long-lived in-pod
    /// servers (e.g. container-serve).  Docker uses `detach: true`;
    /// kubernetes fakes it by backgrounding under `sh -c`, which
    /// means stdin/stdout/stderr are all discarded.
    pub async fn exec_detached_async<T: AsRef<str> + ?Sized>(
        &self,
        id: &T,
        req: ExecRequest,
    ) -> Result<()> {
        match &self.inner {
            Inner::Docker(d) => docker_exec_detached(d, id.as_ref(), req).await,
            Inner::Kubernetes(k) => k8s_exec_detached(k, id.as_ref(), req).await,
        }
    }

    /// Start a command inside the pod and return split stdin/stdout/stderr
    /// streams.  The session stays live until the returned `ExecStreams`
    /// is dropped.
    pub async fn exec_streaming<T: AsRef<str> + ?Sized>(
        &self,
        id: &T,
        cmd: Vec<String>,
    ) -> Result<ExecStreams> {
        match &self.inner {
            Inner::Docker(d) => docker_exec_streaming(d, id.as_ref(), cmd).await,
            Inner::Kubernetes(k) => k8s_exec_streaming(k, id.as_ref(), cmd).await,
        }
    }

    /// Stop a running pod without removing it.  Errors on
    /// kubernetes, which has no analogue -- the only way to stop
    /// a k8s pod is to delete it.
    pub fn stop<T: AsRef<str> + ?Sized>(&self, id: &T) -> Result<()> {
        crate::async_runtime::block_on(self.stop_async(id))
    }

    pub async fn stop_async<T: AsRef<str> + ?Sized>(&self, id: &T) -> Result<()> {
        match &self.inner {
            Inner::Docker(d) => docker_stop(d, id.as_ref()).await,
            Inner::Kubernetes(_) => {
                anyhow::bail!("stop not supported on kubernetes, delete the pod instead")
            }
        }
    }

    /// Start a stopped pod.  Errors on kubernetes for the same
    /// reason as `stop`.
    pub async fn start_async<T: AsRef<str> + ?Sized>(&self, id: &T) -> Result<()> {
        match &self.inner {
            Inner::Docker(d) => docker_start(d, id.as_ref()).await,
            Inner::Kubernetes(_) => {
                anyhow::bail!("start not supported on kubernetes, launch a new pod instead")
            }
        }
    }

    /// Whether `image` is present on the backend.
    ///
    /// On kubernetes the cluster's image inventory is not globally
    /// visible to the client, so this is always `Ok(true)`: callers
    /// using this as a preflight against a missing fork image trust
    /// the cluster's pull behavior and let any failure surface at
    /// pod start.
    pub async fn image_present_async(&self, image: &str) -> Result<bool> {
        crate::control::bounded("image inspection", async {
            match &self.inner {
                Inner::Docker(d) => docker_image_present(d, image).await,
                Inner::Kubernetes(_) => Ok(true),
            }
        })
        .await
    }

    /// Interactive exec that inherits the caller's stdio.
    ///
    /// Shells out to `docker` or `kubectl` because native CLIs handle
    /// TTY wiring for stdin/stdout.  Blocks until the remote process exits.
    ///
    /// `opts.user_root` is docker-only; kubernetes has no analogue and
    /// silently ignores it (matching how `Executor::exec` handles
    /// image USER).
    pub fn exec_interactive<T: AsRef<str> + ?Sized>(
        &self,
        id: &T,
        cmd: &[String],
        opts: ExecInteractiveOptions,
    ) -> Result<std::process::ExitStatus> {
        match &self.inner {
            Inner::Docker(d) => docker_exec_interactive(d, id.as_ref(), cmd, opts),
            Inner::Kubernetes(k) => k8s_exec_interactive(k, id.as_ref(), cmd, opts),
        }
    }

    /// Enumerate rumpelpod-managed pods for a given repo path.
    ///
    /// Filters by a backend-specific repo label (namespace on Docker,
    /// repo-hash on kubernetes).  Returns a map keyed by logical pod
    /// name (from the `rumpelpod-name` label) with the pod's status
    /// and backend identifier.  Pods without the name label are
    /// skipped rather than reported as unnamed.
    pub async fn list_by_repo(&self, repo_path: &Path) -> Result<HashMap<String, PodBackendInfo>> {
        match &self.inner {
            Inner::Docker(backend) => {
                let repo_name = crate::pod_metadata::repo_name(repo_path)?;
                let label = crate::pod_metadata::LABEL_REPO;
                let filter = format!("label={label}={repo_name}");
                match backend.engine {
                    ContainerEngine::Docker => docker_list_by_repo(backend, &filter).await,
                    ContainerEngine::Podman => podman_list_by_repo(backend, &filter).await,
                    ContainerEngine::Auto => unreachable!("executor engine must be resolved"),
                }
            }
            Inner::Kubernetes(k) => k8s_list_by_repo(k, repo_path).await,
        }
    }
}

/// Info about a single pod returned by [`Executor::list_by_repo`].
#[derive(Debug, Clone)]
pub struct PodBackendInfo {
    pub status: PodStatus,
    /// Backend's identifier for the pod: docker container id on docker,
    /// pod name on kubernetes.
    pub container_id: String,
    pub(crate) creation: String,
}

/// Options for [`Executor::exec_interactive`].
#[derive(Default, Clone, Copy)]
pub struct ExecInteractiveOptions {
    /// Allocate a pseudo-TTY (docker's/kubectl's `-t`).  Set when the
    /// caller's own stdin is a terminal.
    pub tty: bool,
    /// Enter the container as root (docker's `--user root`).  No
    /// kubectl analogue; the executor enters as the image USER there.
    pub user_root: bool,
}

impl DockerBackend {
    fn command(&self) -> Command {
        let mut command = Command::new(self.engine.binary_name());
        self.apply_target(&mut command);
        command
    }

    fn tokio_command(&self) -> TokioCommand {
        let mut command = TokioCommand::new(self.engine.binary_name());
        self.apply_tokio_target(&mut command);
        command.as_std_mut().process_group(0);
        command.kill_on_drop(true);
        command
    }

    fn apply_target(&self, command: &mut Command) {
        match self.engine {
            ContainerEngine::Docker => match &self.cli_target {
                DockerCliTarget::Local => {}
                DockerCliTarget::UnixSocket(socket) => {
                    let socket = socket.display().to_string();
                    command.args(["-H", &format!("unix://{socket}")]);
                }
                DockerCliTarget::Ssh { uri } => {
                    command.args(["-H", uri]);
                }
            },
            ContainerEngine::Podman => match &self.cli_target {
                DockerCliTarget::Local => {}
                DockerCliTarget::UnixSocket(socket) => {
                    let socket = socket.display().to_string();
                    command.args(["--url", &format!("unix://{socket}")]);
                }
                DockerCliTarget::Ssh { .. } => {
                    panic!("podman ssh targets use a local proxy socket, not an ssh:// CLI target")
                }
            },
            ContainerEngine::Auto => {
                panic!("container engine auto remained after resolve")
            }
        }
    }

    fn apply_tokio_target(&self, command: &mut TokioCommand) {
        match self.engine {
            ContainerEngine::Docker => match &self.cli_target {
                DockerCliTarget::Local => {}
                DockerCliTarget::UnixSocket(socket) => {
                    let socket = socket.display().to_string();
                    command.args(["-H", &format!("unix://{socket}")]);
                }
                DockerCliTarget::Ssh { uri } => {
                    command.args(["-H", uri]);
                }
            },
            ContainerEngine::Podman => match &self.cli_target {
                DockerCliTarget::Local => {}
                DockerCliTarget::UnixSocket(socket) => {
                    let socket = socket.display().to_string();
                    command.args(["--url", &format!("unix://{socket}")]);
                }
                DockerCliTarget::Ssh { .. } => {
                    panic!("podman ssh targets use a local proxy socket, not an ssh:// CLI target")
                }
            },
            ContainerEngine::Auto => {
                panic!("container engine auto remained after resolve")
            }
        }
    }
}

#[derive(Deserialize)]
struct DockerContainerInspect {
    #[serde(rename = "Id")]
    id: Option<String>,
    #[serde(rename = "Config")]
    config: Option<DockerContainerConfig>,
    #[serde(rename = "State")]
    state: Option<DockerContainerState>,
}

#[derive(Deserialize)]
struct DockerContainerConfig {
    #[serde(rename = "Labels")]
    labels: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct DockerContainerState {
    #[serde(rename = "Running")]
    running: Option<bool>,
}

fn docker_not_found(output: &std::process::Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    stderr.contains("no such container")
        || stderr.contains("no such image")
        || stderr.contains("no such object")
        || stderr.contains("not found")
}

fn docker_stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_string()
}

async fn docker_inspect_container_async(
    backend: &DockerBackend,
    id: &str,
) -> Result<Option<DockerContainerInspect>> {
    let mut command = backend.command();
    let output = command
        .args(["container", "inspect", id])
        .output_async()
        .await
        .context("running docker container inspect")?;
    if !output.status.success() {
        if docker_not_found(&output) {
            return Ok(None);
        }
        let stderr = docker_stderr(&output);
        return Err(anyhow::anyhow!("docker container inspect failed: {stderr}"));
    }

    let mut containers: Vec<DockerContainerInspect> =
        serde_json::from_slice(&output.stdout).context("parsing docker container inspect")?;
    if containers.is_empty() {
        return Err(anyhow::anyhow!(
            "docker container inspect succeeded without returning a container"
        ));
    }
    Ok(Some(containers.remove(0)))
}

fn docker_exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

async fn docker_delete(backend: &DockerBackend, id: &str) -> Result<()> {
    let mut command = backend.command();
    let output = command
        .args(["rm", "-f", "-v", id])
        .output_async()
        .await
        .context("running docker rm")?;
    if output.status.success() || docker_not_found(&output) {
        return Ok(());
    }
    let stderr = docker_stderr(&output);
    Err(anyhow::anyhow!("docker rm failed: {stderr}"))
}

async fn docker_status(backend: &DockerBackend, id: &str) -> Result<PodStatus> {
    let Some(container) = docker_inspect_container_async(backend, id).await? else {
        return Ok(PodStatus::Gone);
    };
    let state = container
        .state
        .context("docker container inspect response missing State")?;
    let running = state.running.unwrap_or(false);
    if running {
        Ok(PodStatus::Running)
    } else {
        Ok(PodStatus::Stopped)
    }
}

async fn docker_exec(backend: &DockerBackend, id: &str, req: ExecRequest) -> Result<ExecOutput> {
    let mut command = backend.tokio_command();
    command.arg("exec");
    if req.stdin.is_some() {
        command.arg("-i");
    }
    if let Some(workdir) = req.workdir.as_ref() {
        command.args(["--workdir", workdir]);
    }
    for (key, value) in &req.env {
        command.arg("--env");
        command.arg(format!("{key}={value}"));
    }
    command.arg(id);
    command.args(&req.cmd);
    if req.stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());

    let mut child = command.spawn().context("spawning docker exec")?;
    let mut group = ProcessGroup::new(&child);
    if let Some(data) = req.stdin {
        let mut stdin = child.stdin.take().context("docker exec stdin missing")?;
        stdin
            .write_all(&data)
            .await
            .context("writing docker exec stdin")?;
        stdin
            .shutdown()
            .await
            .context("closing docker exec stdin")?;
    }

    let output = child
        .wait_with_output()
        .await
        .context("waiting for docker exec")?;
    group.completed(output.status);
    Ok(ExecOutput {
        stdout: output.stdout,
        stderr: output.stderr,
        exit_code: docker_exit_code(output.status),
    })
}

async fn k8s_exec(backend: &K8sBackend, id: &str, req: ExecRequest) -> Result<ExecOutput> {
    use k8s_openapi::api::core::v1::Pod;
    use kube::api::{Api, AttachParams};
    use tokio::io::AsyncReadExt;

    if req.workdir.is_some() {
        // kube-rs exec has no workdir parameter.  Callers that need it
        // today wrap the command in `sh -c "cd ... && ..."`; spell that
        // out rather than silently ignoring the field.
        anyhow::bail!(
            "executor::exec workdir is not supported on kubernetes, \
             wrap the command in `sh -c 'cd ... && ...'` instead"
        );
    }
    if !req.env.is_empty() {
        anyhow::bail!(
            "executor::exec env is not supported on kubernetes, \
             use `env VAR=val ... cmd` or the pod's baked env instead"
        );
    }

    let pods: Api<Pod> =
        Api::namespaced(backend.client.client().clone(), backend.client.namespace());

    let mut attached = pods
        .exec(
            id,
            req.cmd,
            &AttachParams::default()
                .stdout(true)
                .stderr(true)
                .stdin(req.stdin.is_some()),
        )
        .await
        .context("exec in pod")?;

    if let Some(data) = req.stdin {
        use tokio::io::AsyncWriteExt;
        if let Some(mut w) = attached.stdin() {
            w.write_all(&data).await.context("writing exec stdin")?;
            w.shutdown().await.context("closing exec stdin")?;
        }
    }

    let mut stdout_buf = Vec::new();
    if let Some(mut stdout) = attached.stdout() {
        stdout.read_to_end(&mut stdout_buf).await?;
    }
    let mut stderr_buf = Vec::new();
    if let Some(mut stderr) = attached.stderr() {
        stderr.read_to_end(&mut stderr_buf).await?;
    }

    let status = attached
        .take_status()
        .unwrap()
        .await
        .context("waiting for exec status")?;

    let exit_code = parse_k8s_exit_code(&status)?;
    Ok(ExecOutput {
        stdout: stdout_buf,
        stderr: stderr_buf,
        exit_code,
    })
}

async fn docker_exec_streaming(
    backend: &DockerBackend,
    id: &str,
    cmd: Vec<String>,
) -> Result<ExecStreams> {
    let mut command = backend.tokio_command();
    command.arg("exec");
    command.arg("-i");
    command.arg(id);
    command.args(cmd);
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);

    let mut child = command.spawn().context("spawning streaming docker exec")?;
    let group = ProcessGroup::new(&child);
    let stdin = child.stdin.take().context("taking docker exec stdin")?;
    let stdout = child.stdout.take().context("taking docker exec stdout")?;
    let stderr = child.stderr.take().context("taking docker exec stderr")?;

    Ok(ExecStreams {
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        stderr: Box::new(stderr),
        keepalive: Box::new((group, child)),
    })
}

async fn k8s_exec_streaming(
    backend: &K8sBackend,
    id: &str,
    cmd: Vec<String>,
) -> Result<ExecStreams> {
    use k8s_openapi::api::core::v1::Pod;
    use kube::api::{Api, AttachParams};

    let pods: Api<Pod> =
        Api::namespaced(backend.client.client().clone(), backend.client.namespace());

    let mut attached = pods
        .exec(
            id,
            cmd,
            &AttachParams::default()
                .stdin(true)
                .stdout(true)
                .stderr(true),
        )
        .await
        .context("exec in pod")?;

    let stdin = attached.stdin().context("taking exec stdin")?;
    let stdout = attached.stdout().context("taking exec stdout")?;
    let stderr = attached.stderr().context("taking exec stderr")?;

    Ok(ExecStreams {
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        stderr: Box::new(stderr),
        keepalive: Box::new(attached),
    })
}

async fn docker_launch(backend: &DockerBackend, id: &PodId, spec: PodSpec) -> Result<String> {
    docker_launch_with_manifest(backend, id, spec, None).await
}

#[derive(Debug, thiserror::Error)]
#[error("pod name is already in use")]
pub(crate) struct NameConflict;

async fn docker_launch_with_manifest(
    backend: &DockerBackend,
    id: &PodId,
    spec: PodSpec,
    manifest: Option<&crate::pod_metadata::Manifest>,
) -> Result<String> {
    let PodSpec {
        image,
        hostname,
        cmd,
        env,
        mounts,
        labels,
        annotations: _,
        privileged,
        cap_add,
        seccomp_unconfined,
        apparmor_unconfined,
        resources: _,
        runtime,
        dns,
        docker_only,
        k8s_only: _,
    } = spec;

    let mut security_opt = docker_only.security_opt.clone();
    if seccomp_unconfined {
        security_opt.push("seccomp=unconfined".into());
    }
    if apparmor_unconfined {
        security_opt.push("apparmor=unconfined".into());
    }

    let mut command = backend.command();
    command.arg("create");
    command.args(["--name", id.as_str()]);
    command.args(["--hostname", hostname.as_str()]);
    if let Some(network) = docker_only.network.as_deref() {
        command.args(["--network", network]);
    } else if backend.engine == ContainerEngine::Docker {
        command.args(["--network", "bridge"]);
    }
    for dns_server in dns {
        command.args(["--dns", &dns_server]);
    }
    if let Some(runtime) = runtime {
        match backend.engine {
            ContainerEngine::Docker => {
                command.args(["--runtime", &runtime]);
            }
            ContainerEngine::Podman => {
                // `podman create` has no --runtime flag; spec producers
                // must null the runtime (with a warning) for Podman.
                panic!("podman pod spec should not carry a runtime")
            }
            ContainerEngine::Auto => {
                panic!("container engine auto remained after resolve")
            }
        }
    }
    if privileged {
        command.arg("--privileged");
    }
    if docker_only.init {
        command.arg("--init");
    }
    for cap in cap_add {
        command.arg("--cap-add");
        command.arg(cap);
    }
    for security_opt in security_opt {
        command.arg("--security-opt");
        command.arg(security_opt);
    }
    for device in docker_only.devices {
        command.arg("--device");
        command.arg(device);
    }
    for (container_port, host_port) in docker_only.port_bindings {
        command.arg("--publish");
        command.arg(format!("127.0.0.1:{host_port}:{container_port}/tcp"));
    }
    for mount in mounts {
        command.arg("--mount");
        command.arg(docker_mount_arg(mount));
    }
    for (key, value) in labels {
        command.arg("--label");
        command.arg(format!("{key}={value}"));
    }
    for (key, value) in env {
        command.arg("--env");
        command.arg(format!("{key}={value}"));
    }
    command.arg(image);
    if let Some(cmd) = cmd {
        command.args(cmd);
    }

    let output = command.output_async().await.context("creating container")?;
    if !output.status.success() {
        let error = docker_stderr(&output);
        if error.contains("is already in use") || error.contains("is already used by") {
            return Err(NameConflict.into());
        }
        return Err(anyhow::anyhow!("creating container: {error}"));
    }
    let container_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if let Some(manifest) = manifest {
        docker_write_manifest(backend, &container_id, manifest).await?;
    }
    docker_start(backend, &container_id)
        .await
        .context("starting container")?;
    Ok(container_id)
}

async fn docker_write_manifest(
    backend: &DockerBackend,
    container_id: &str,
    manifest: &crate::pod_metadata::Manifest,
) -> Result<()> {
    let bytes = serde_json::to_vec(manifest)?;
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    archive.append_data(&mut header, "manifest.json", bytes.as_slice())?;
    let bytes = archive.into_inner()?;
    let mut command = backend.tokio_command();
    command.args(["cp", "-", &format!("{container_id}:/opt/rumpelpod/")]);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("installing pod metadata")?;
    let mut stdin = child.stdin.take().context("opening metadata input")?;
    stdin.write_all(&bytes).await?;
    drop(stdin);
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "installing pod metadata: {}",
            docker_stderr(&output)
        ));
    }
    Ok(())
}

fn docker_mount_arg(mount: super::Mount) -> String {
    let typ = match mount.mount_type {
        MountType::Bind => "bind",
        MountType::Volume => "volume",
        MountType::Tmpfs => "tmpfs",
    };

    let mut parts = vec![format!("type={typ}")];
    if let Some(source) = mount.source {
        parts.push(format!("source={source}"));
    }
    parts.push(format!("target={}", mount.target));
    if mount.read_only {
        parts.push("readonly".to_string());
    }
    parts.join(",")
}

async fn k8s_launch(backend: &K8sBackend, id: &PodId, spec: PodSpec) -> Result<()> {
    use crate::k8s::{K8sPodOptions, K8sResourceRequests, K8sVolumeMount};

    let PodSpec {
        image,
        hostname,
        cmd,
        env,
        mounts,
        labels,
        annotations,
        privileged,
        cap_add,
        seccomp_unconfined,
        apparmor_unconfined,
        resources,
        runtime,
        dns,
        docker_only: _,
        k8s_only,
    } = spec;

    let volumes: Vec<K8sVolumeMount> = mounts
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let medium = match m.mount_type {
                MountType::Tmpfs => Some("Memory".to_string()),
                // K8s emptyDir volumes don't honor bind sources.  The
                // existing launch_pod_k8s path only passes tmpfs-style
                // mounts, so Bind/Volume here degrade to disk-backed
                // emptyDir.  Docker-style bind mounts have no k8s
                // analogue without hostPath, which the cluster admin
                // has to allow.
                MountType::Bind | MountType::Volume => None,
            };
            K8sVolumeMount {
                name: format!("vol-{i}"),
                mount_path: m.target.clone(),
                read_only: m.read_only,
                medium,
            }
        })
        .collect();

    let options = K8sPodOptions {
        volumes,
        privileged,
        cap_add,
        seccomp_unconfined,
        apparmor_unconfined,
        hostname: Some(hostname.as_str().to_string()),
        cmd,
        resource_requests: resources.map(|r| K8sResourceRequests {
            cpu: r.cpu,
            memory: r.memory,
        }),
        node_selector: k8s_only.node_selector,
        tolerations: k8s_only.tolerations,
        // K8s semantics: `None` means the cluster default (runc).
        // Callers pass `None` rather than `Some("runc")`; normalize
        // anyway for defense-in-depth.
        runtime_class_name: runtime.filter(|r| r != "runc"),
        dns_nameservers: dns,
    };

    backend
        .client
        .create_pod_async(id.as_str(), &image, labels, annotations, &env, &options)
        .await?;

    backend.client.wait_running_async(id.as_str()).await?;
    Ok(())
}

async fn docker_exec_detached(backend: &DockerBackend, id: &str, req: ExecRequest) -> Result<()> {
    if req.stdin.is_some() {
        return Err(anyhow::anyhow!(
            "executor::exec_detached does not support stdin on docker"
        ));
    }

    let mut command = backend.command();
    command.args(["exec", "-d"]);
    if let Some(workdir) = req.workdir.as_ref() {
        command.args(["--workdir", workdir]);
    }
    for (key, value) in &req.env {
        command.arg("--env");
        command.arg(format!("{key}={value}"));
    }
    command.arg(id);
    command.args(req.cmd);
    command
        .success_async()
        .await
        .context("starting detached docker exec")?;
    Ok(())
}

async fn k8s_exec_detached(backend: &K8sBackend, id: &str, req: ExecRequest) -> Result<()> {
    // kube-rs exec has no detach flag.  Approximate it by wrapping
    // the command under `sh -c '<cmd> </dev/null >/tmp/exec.log 2>&1 &'`,
    // which returns as soon as sh backgrounds the child.  Output is
    // lost.  Callers that need it should arrange their own logging
    // inside the backgrounded command.
    if req.workdir.is_some() || !req.env.is_empty() || req.stdin.is_some() {
        anyhow::bail!(
            "executor::exec_detached does not support workdir, env, or stdin on kubernetes, \
             inline them into the command itself"
        );
    }
    let escaped: Vec<String> = req
        .cmd
        .iter()
        .map(|a| crate::devcontainer::shell_escape(a))
        .collect();
    let joined = escaped.join(" ");
    let wrapped = format!("{joined} </dev/null >/tmp/rumpel-detached.log 2>&1 &");
    let req = ExecRequest {
        cmd: vec!["sh".into(), "-c".into(), wrapped],
        workdir: None,
        env: Vec::new(),
        stdin: None,
    };
    let out = (k8s_exec(backend, id, req)).await?;
    if out.exit_code != 0 {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow::anyhow!(
            "detached exec wrapper exited with {}: {stderr}",
            out.exit_code,
        ));
    }
    Ok(())
}

async fn docker_stop(backend: &DockerBackend, id: &str) -> Result<()> {
    let mut command = backend.command();
    let output = command
        .args(["stop", "--time", "0", id])
        .output_async()
        .await
        .context("running docker stop")?;
    if output.status.success() || docker_not_found(&output) {
        return Ok(());
    }
    let stderr = docker_stderr(&output);
    Err(anyhow::anyhow!("docker stop failed: {stderr}"))
}

async fn docker_start(backend: &DockerBackend, id: &str) -> Result<()> {
    let mut command = backend.command();
    command
        .args(["start", id])
        .success_async()
        .await
        .context("starting container")?;
    Ok(())
}

fn docker_exec_interactive(
    backend: &DockerBackend,
    id: &str,
    cmd: &[String],
    opts: ExecInteractiveOptions,
) -> Result<std::process::ExitStatus> {
    // `docker exec` treats `--` as a literal argument, so the command
    // follows the container id directly, unlike kubectl.
    let mut c = backend.command();
    c.arg("exec");
    if opts.user_root {
        c.args(["--user", "root"]);
    }
    c.arg("-i");
    if opts.tty {
        c.arg("-t");
    }
    c.arg(id);
    c.args(cmd);
    c.status().context("spawning docker exec")
}

fn k8s_exec_interactive(
    backend: &K8sBackend,
    id: &str,
    cmd: &[String],
    opts: ExecInteractiveOptions,
) -> Result<std::process::ExitStatus> {
    // user_root is ignored: kubectl exec has no --user override, so
    // the session always enters as the image USER.
    let _ = opts.user_root;

    let mut c = Command::new("kubectl");
    c.args(["--context", backend.client.context()]);
    c.args(["--namespace", backend.client.namespace()]);
    c.arg("exec");
    if opts.tty {
        c.arg("-it");
    } else {
        c.arg("-i");
    }
    c.arg(id);
    c.arg("--");
    c.args(cmd);
    c.status().context("spawning kubectl exec")
}

async fn docker_image_present(backend: &DockerBackend, image: &str) -> Result<bool> {
    let mut command = backend.command();
    let output = command
        .args(["image", "inspect", image])
        .output_async()
        .await
        .context("running docker image inspect")?;
    if output.status.success() {
        Ok(true)
    } else if docker_not_found(&output) {
        Ok(false)
    } else {
        let stderr = docker_stderr(&output);
        Err(anyhow::anyhow!("docker image inspect failed: {stderr}"))
    }
}

async fn docker_list_by_repo(
    backend: &DockerBackend,
    filter: &str,
) -> Result<HashMap<String, PodBackendInfo>> {
    #[derive(Deserialize)]
    struct Row {
        id: String,
        name: String,
        state: String,
        creation: String,
    }

    let name = LABEL_DOCKER_POD_NAME;
    let creation = super::LABEL_CREATION;
    let fields = format!(
        r#"{{"id":{{{{json .ID}}}},"name":{{{{json (.Label "{name}")}}}},"state":{{{{json .State}}}},"creation":{{{{json (.Label "{creation}")}}}}}}"#
    );
    // Full IDs let imports address the listed instance even if the name is reused.
    let stdout = backend
        .command()
        .args([
            "container",
            "ls",
            "--all",
            "--no-trunc",
            "--filter",
            filter,
            "--format",
            &fields,
        ])
        .success_async()
        .await
        .context("listing Docker containers")?;
    let mut out = HashMap::new();
    for line in std::str::from_utf8(&stdout)?.lines() {
        let row: Row = serde_json::from_str(line).context("parsing Docker container list")?;
        if row.name.is_empty() {
            continue;
        }
        let status = match row.state.as_str() {
            "running" | "paused" | "restarting" => PodStatus::Running,
            "created" | "exited" | "removing" | "dead" => PodStatus::Stopped,
            state => return Err(anyhow::anyhow!("unknown Docker container state {state:?}")),
        };
        if out
            .insert(
                row.name.clone(),
                PodBackendInfo {
                    status,
                    container_id: row.id,
                    creation: row.creation,
                },
            )
            .is_some()
        {
            return Err(anyhow::anyhow!(
                "multiple containers for pod '{}'",
                row.name
            ));
        }
    }
    Ok(out)
}

async fn podman_list_by_repo(
    backend: &DockerBackend,
    filter: &str,
) -> Result<HashMap<String, PodBackendInfo>> {
    let mut list = backend.command();
    let stdout = list
        .args(["container", "ls", "--all", "--quiet", "--filter"])
        .arg(filter)
        .success_async()
        .await
        .context("listing containers")?;

    let ids: Vec<String> = String::from_utf8_lossy(&stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut inspect = backend.command();
    let stdout = inspect
        .args(["container", "inspect"])
        .args(&ids)
        .success_async()
        .await
        .context("inspecting listed containers")?;
    let containers: Vec<DockerContainerInspect> =
        serde_json::from_slice(&stdout).context("parsing docker container inspect")?;

    let mut out = HashMap::new();
    for container in containers {
        let labels = container
            .config
            .and_then(|config| config.labels)
            .unwrap_or_default();
        let pod_name = match labels.get(LABEL_DOCKER_POD_NAME) {
            Some(n) => n.clone(),
            None => continue,
        };
        let state = container
            .state
            .context("docker container inspect response missing State")?;
        let status = if state.running.unwrap_or(false) {
            PodStatus::Running
        } else {
            PodStatus::Stopped
        };
        let container_id = container
            .id
            .context("docker container inspect response missing Id")?;
        out.insert(
            pod_name,
            PodBackendInfo {
                status,
                container_id,
                creation: labels
                    .get(super::LABEL_CREATION)
                    .cloned()
                    .unwrap_or_default(),
            },
        );
    }
    Ok(out)
}

async fn k8s_list_by_repo(
    backend: &K8sBackend,
    repo_path: &Path,
) -> Result<HashMap<String, PodBackendInfo>> {
    let hash = crate::k8s::repo_path_hash(repo_path);
    let selector = format!("{LABEL_K8S_REPO_HASH}={hash}");
    let pods: Api<Pod> =
        Api::namespaced(backend.client.client().clone(), backend.client.namespace());
    let list = pods
        .list(&ListParams::default().labels(&selector))
        .await
        .context("listing k8s pods by repo-hash label")?;
    let mut out = HashMap::new();
    for pod in list.items {
        let labels = pod.metadata.labels.unwrap_or_default();
        let pod_name = match labels.get(LABEL_K8S_POD_NAME) {
            Some(n) => n.clone(),
            None => continue,
        };
        let phase = pod
            .status
            .as_ref()
            .and_then(|s| s.phase.as_deref())
            .unwrap_or("Unknown");
        let status = match phase {
            "Running" => PodStatus::Running,
            "Pending" => PodStatus::Stopped,
            "Failed" | "Succeeded" => PodStatus::Gone,
            _ => PodStatus::Disconnected,
        };
        let container_id = pod.metadata.name.unwrap_or_default();
        out.insert(
            pod_name,
            PodBackendInfo {
                status,
                container_id,
                creation: String::new(),
            },
        );
    }
    Ok(out)
}

/// Map the kubelet's exec status object to an exit code.
///
/// The kubelet uses `reason` to signal success/failure: null or
/// "Completed"/"ExitCode" means exit 0; "NonZeroExitCode" carries
/// the actual code inside `details.causes[].message` keyed by
/// `reason: "ExitCode"`.  Anything else (e.g. a transport error) is
/// reported as a fatal error rather than a synthetic exit code.
fn parse_k8s_exit_code(
    status: &k8s_openapi::apimachinery::pkg::apis::meta::v1::Status,
) -> Result<i32> {
    match status.reason.as_deref() {
        None | Some("") | Some("Completed") | Some("ExitCode") => Ok(0),
        Some("NonZeroExitCode") => {
            let empty = Vec::new();
            let causes = status
                .details
                .as_ref()
                .and_then(|d| d.causes.as_ref())
                .unwrap_or(&empty);
            let code = causes
                .iter()
                .find(|c| c.reason.as_deref() == Some("ExitCode"))
                .and_then(|c| c.message.as_deref())
                .and_then(|m| m.parse::<i32>().ok())
                .unwrap_or(1);
            Ok(code)
        }
        Some(other) => {
            let msg = status.message.as_deref().unwrap_or("");
            Err(anyhow::anyhow!("k8s exec failed ({other}): {msg}"))
        }
    }
}
