# Rumpelpod Guide

Rumpelpod runs LLM agents in isolated devcontainers.
Each pod is a container with its own checkout of the repository, synchronized back to your local machine via git.
Pods can run on the local Docker or Podman engine, on a remote Docker machine over SSH, or as Kubernetes pods.

## Table of contents

- [Quick start](#quick-start)
- [Container configuration](#container-configuration)
- [Remote hosts and security](#remote-hosts-and-security)
- [Advanced usage](#advanced-usage)
- [Installation](#installation)
- [.rumpelpod.json reference](#rumpelpodjson-reference)

## Quick start

Yolo install (see [Installation](#installation) for details):

```sh
curl -fsSL https://raw.githubusercontent.com/nvidia/rumpelpod/main/install.sh | sh
```

From inside one of your repositories, run:

```sh
rumpel claude my-pod
```

This launches a persistent Claude Code session in auto-accept mode inside an isolated container called a pod.
The pod gets its own checkout of the repository and a copy of your Claude credentials from your local machine.
Its container image is based on existing [devcontainer configuration](#container-configuration) or a default image.
The first invocation builds the image, which can take a while; subsequent pods reuse it and start much faster.
`rumpel codex` does the same for OpenAI Codex, and `rumpel pi` for the [pi](https://pi.dev) coding agent.

Have the agent make a change and commit it.
Once the commit lands, rumpelpod automatically pushes it to your local repository, where it appears as `rumpelpod/my-pod`.
Detach from the session with `Ctrl-a d` and inspect the changes locally:

```sh
git diff ...rumpelpod/my-pod
```

The three-dot form compares the pod branch against the point where it diverged from your working branch.
To open each changed file in your configured `git difftool` instead:

```sh
git difftool ...rumpelpod/my-pod
```

When you are satisfied, merge the pod branch into your current branch:

```sh
rumpel merge my-pod
```

If the pod maintained a `DESCRIPTION` file (which rumpelpod's injected system prompt asks the agent to do), its contents become the merge commit message and the file is removed from the tree.

For cases where you need a shell inside the container, use `rumpel enter`:

```sh
rumpel enter my-pod
```

To run a program in an already connected pod:

```sh
rumpel exec my-pod -- cargo test
printf 'hello\n' | rumpel exec my-pod -- cat
rumpel exec my-pod -- sh -c 'echo hello && pwd'
```

`exec` uses the pod user and its resolved environment, including `remoteEnv`
and the shell environment probe. It maps your current directory relative to
the local repository into the pod's repository. It runs the executable
directly; request a shell explicitly when you need shell syntax.

Input and output stream without a terminal, stdout and stderr stay separate,
and the command's exit status becomes `rumpel`'s exit status. Connected execs
share the daemon's existing pod connection, without a readiness probe or
another remote handshake. Commands are never retried: if the connection
fails before the exit status arrives, the outcome is unknown. Disconnection
triggers best-effort termination on the pod, but cannot undo side effects.
Use `enter` to create, start, or reconnect a pod before using `exec`.

Other useful commands: `rumpel list` shows locally known pods for the current repository, `rumpel delete` removes a pod and its container, and `rumpel prune` deletes all stopped pods for the current repository.
Use `rumpel list --sync` to connect to the configured host, discover pods, and synchronize refs from already connected pods.
`rumpel list --host ssh://dev-box --sync` selects another host explicitly.
Without `--sync`, listing uses local state and does not connect to the host.

The unmerged-work warning is a best-effort check of the cached primary branch.
Deletion does not synchronize branches or start a stopped pod for verification;
commits that have not reached the cache may be missed by this warning.

A failed deletion remains listed as `deleting` until cleanup succeeds. Run
`rumpel delete --wait NAME` again to retry and see any error directly. Backend
removal is idempotent, so retrying also works after the container is already gone.
Discovery preserves that pending deletion's original identity. Internal ref
cleanup does not run user Git hooks, and submodule-discovery errors retain the
record so cleanup can be retried after repairing the checkout. Backend removal
attempts time out rather than retaining the lifecycle lease indefinitely.

To abandon cleanup, use `rumpel delete --forget NAME [NAME ...]`. It does not
contact the host. It removes local tracking and attempts Git ref cleanup, but
prints warnings if refs or ownership records could not be cleaned. Remote
resources are not removed by `--forget`, and the CLI reports that explicitly.
Pending creation cleanup must be cancelled before tracking can be forgotten.

`--force` permits discarding unmerged commits; it does not implicitly forget a
failed deletion. Unmerged commits still require confirmation or `--force` with
`--forget`. `--forget` cannot be combined with `--wait`.

## Container configuration

Rumpelpod consumes `devcontainer.json` following the [Dev Container spec][spec].
Several of the fields the spec defines overlap with features already available in a Dockerfile, in which case the Dockerfile is usually the more natural place to set them.
The sections below cover the fields that remain useful regardless, followed by rumpelpod's deviations from the spec.

[spec]: https://containers.dev/implementors/json_reference/

The first decision is which container image to use.
Either set `image` to a published image, or set `build.dockerfile` to build one from a Dockerfile in the repository.
When you use `build`, keep both `devcontainer.json` and the Dockerfile inside `.devcontainer/` rather than at the repo root, so that the build context stays confined to that directory.
With them at the root, every edit anywhere in the repo would invalidate the image cache and force a rebuild.

```jsonc
// .devcontainer/devcontainer.json
{
  "build": { "dockerfile": "Dockerfile" }
}
```

```dockerfile
# .devcontainer/Dockerfile
FROM debian:testing

RUN apt-get update && apt-get install --yes git npm
```

### Per-developer customization

If the container image should be customizable by each developer, `${localEnv:VAR}` substitutions can be used.
The syntax works in any string field of `devcontainer.json` and substitutes a value from the local environment, with an optional default after a second colon.
For example, to let each developer use a personal base image with their own devtools pre-installed:

```jsonc
// .devcontainer/devcontainer.json
{
  "build": {
    "dockerfile": "Dockerfile",
    "args": {
      "BASE_IMAGE": "${localEnv:BASE_IMAGE:debian}"
    }
  }
}
```

```dockerfile
# .devcontainer/Dockerfile
ARG BASE_IMAGE=debian
FROM $BASE_IMAGE
```

### Secrets and credentials

Secret tokens should not be baked into the container image, since the image may be pushed to a registry.
There are several ways to inject secrets at runtime instead.

For environment variables such as API keys, use `containerEnv` with `localEnv` substitutions.
Developers set the variable in the shell where they invoke `rumpel`:

```jsonc
// .devcontainer/devcontainer.json
{ "containerEnv": { "API_TOKEN": "${localEnv:API_TOKEN}" } }
```

Alternatively, store secrets in a gitignored `.env` file and reference it through `runArgs`:

```jsonc
// .devcontainer/devcontainer.json
{ "runArgs": ["--env-file", ".env"] }
```

For secret files such as certificates, use a bind mount pointing at a gitignored directory:

```jsonc
// .devcontainer/devcontainer.json
{
  "mounts": [{
    "type": "bind",
    "source": "${localWorkspaceFolder}/secrets",
    "target": "${containerWorkspaceFolder}/secrets"
  }]
}
```

For SSH keys, use agent forwarding rather than copying key files into the pod.
See [SSH key forwarding](#ssh-key-forwarding).

### Warm build caches

Rumpelpod derives a per-repo image on top of the configured base image, with a checkout of the repository baked in.
On container start, only commits that did not exist when the image was built need to be pulled.
However, the first build inside a fresh pod still runs from zero because there are no build caches.

The clone and the build can instead be performed inside the Dockerfile itself, as a later layer.
The resulting image ships with populated build caches, so new pods start warm.
Because image layers are shared, multiple pods on the same machine reuse one read-only copy of the cache rather than each carrying its own.

For a Cargo project, the Dockerfile might end with a clone and a test build so that compiled artifacts land in the image's `target/` directory:

```dockerfile
# .devcontainer/Dockerfile
RUN git clone https://github.com/your-org/your-project /workspaces/your-project
WORKDIR /workspaces/your-project
RUN cargo test --no-run
```

Set `workspaceFolder` in `devcontainer.json` to ensure rumpelpod uses the same path as the baked checkout:

```jsonc
// .devcontainer/devcontainer.json
{ "workspaceFolder": "/workspaces/your-project" }
```

### Devcontainer deviations

A handful of fields are either architecturally incompatible with rumpelpod or deliberately left out.
Unless noted below, rumpelpod ignores them with a warning when they appear.

- `features` and `overrideFeatureInstallOrder`: use a Dockerfile to install the equivalent packages.
- `dockerComposeFile`, `service`, `runServices`: rumpelpod operates on single containers.
- `workspaceMount` is ignored without a warning: rumpelpod syncs the workspace via git into `workspaceFolder` rather than bind-mounting it.
- `appPort`: use `forwardPorts` instead, so that rumpelpod's port tracking can remap across pods.
- `shutdownAction`: containers stay running between sessions and are only removed explicitly with `rumpel delete`.
- `postAttachCommand` is ignored.
- `userEnvProbe` is supported but behaves differently: the probe runs once when the pod is first created and the result is cached for the container's lifetime.
  Changes to shell init files do not take effect until the pod is recreated.
- Bind mounts work fully only when containers run locally.
  On remote machines and Kubernetes, the source is copied into private container storage once at creation and never synchronized back.
  Recreating the pod uploads a fresh copy; save edits outside the workspace with `rumpel cp` first.
  Use `rumpel cp` to move files across the boundary manually.

One further consequence of the git-based workspace is that untracked and gitignored files from the local checkout are not present in the container.
Use bind mounts or environment variables to inject them (see [Secrets and credentials](#secrets-and-credentials)).

## Remote hosts and security

Pods run on the local container engine by default, but the recommended setup is a remote machine.
Running pods remotely provides physical separation between the development machine and the agent's environment.
Agents continue running when you disconnect, so long-running tasks do not depend on a local session staying open.
A remote machine can also be sized for the workload, which matters when multiple agents compile and run tests concurrently.

There are two ways to run pods remotely: on a machine you can SSH into that has Docker installed, or on a Kubernetes cluster.

### SSH with Docker

The remote machine needs Docker installed, and the user you connect as must have permission to talk to the Docker daemon (typically by being in the `docker` group).
Rumpelpod never prompts for a password, so passwordless authentication must already be in place, via an SSH agent or a key configured in `~/.ssh/config`.

Set up the remote machine as a normal OpenSSH target first.
Put host-specific details such as usernames, non-default ports, keepalives, identities, and connection sharing in `~/.ssh/config`:

```sshconfig
Host dev-box
    HostName dev-box.example.com
    User user
    Port 2222

    # Reuse SSH connections to avoid slow reconnects.
    ControlMaster auto
    ControlPath ~/.ssh/sockets/%r@%h-%p
    ControlPersist 10m

    # Fail fast when the remote host or network is no longer reachable.
    ServerAliveInterval 5
    ServerAliveCountMax 2
    TCPKeepAlive yes
    ConnectTimeout 10
```

Create the control socket directory before using that `ControlPath`:

```sh
mkdir -p ~/.ssh/sockets
chmod 700 ~/.ssh/sockets
```

Use the configured host name in `.rumpelpod.json`:

```jsonc
// .rumpelpod.json
{ "host": "ssh://dev-box" }
```

The same host can be selected per invocation:

```sh
rumpel claude my-pod --host ssh://dev-box
```

### Kubernetes

Pods can also run as Kubernetes pods if you have access to a cluster and can create pods.
In addition, a container registry is needed that your local image builder can push to and the cluster can pull from.

Configure the [`kubernetes`](#kubernetes-1) field:

```jsonc
// .rumpelpod.json
{
  "kubernetes": {
    "context": "my-cluster",
    "registry": "ghcr.io/me/rumpelpod"
  }
}
```

Images are built locally with Docker or Podman (or on a Docker `buildx` builder if configured) and pushed to the registry.
The local image builder must be authenticated to push to the registry and to read image metadata from it, because rumpelpod queries the registry to decide whether an existing image can be reused or a rebuild is needed.
The cluster must be able to pull from the same registry.

### Container security

Standard Docker containers share the host kernel and are not a strong isolation boundary.
Assume that a process inside the container can escape to the underlying machine.
This is especially relevant when running on localhost, where an escape gives access to your development machine directly.
On a remote machine it still matters if the machine holds sensitive data or runs pods from multiple users.

Rumpelpod supports alternative container runtimes through the devcontainer `runArgs` field:

```jsonc
// .devcontainer/devcontainer.json
{ "runArgs": ["--runtime=runsc"] }
```

[gVisor](https://gvisor.dev/) (`runsc`) intercepts system calls with an application kernel, limiting the kernel's attack surface.
[Kata Containers](https://katacontainers.io/) runs each container inside a lightweight VM.
[Sysbox](https://github.com/nestybox/sysbox) (`sysbox-runc`) is another option, particularly useful when Docker in Docker is needed inside the pod.
On Kubernetes, rumpelpod maps the `--runtime` flag to the pod's `runtimeClassName`.

## Advanced usage

### Git synchronization

Each pod has its own branch, named after the pod and checked out in the container.
`rumpel merge` operates on that branch, and every commit inside the pod is automatically pushed to the local repository, where it appears as `rumpelpod/<pod>`.
Review it with `git diff ...rumpelpod/<pod>` or `git difftool ...rumpelpod/<pod>`.
Secondary branches (any branch whose name differs from the pod name) are available as `rumpelpod/<branch>@<pod>`.

Inside a pod, the local repository's branches are visible as the `host` remote, and other pods' branches are visible as the `rumpelpod` remote under the same naming scheme as on the local machine.
A pod can fetch another pod's work with `git fetch rumpelpod`.

Synchronization goes through connected client checkouts. Rumpel automatically
restores their connections when connectivity returns.

### Using a pod from several checkouts

Every pod belongs to a repository namespace on its container engine. The
namespace defaults to the checkout directory name, so two checkouts named
`widget` on the same Docker host see the same pods. Set `repoName` to join
differently named checkouts or distinguish unrelated repos with the same name.

On a new client, run `rumpel list --sync`, then use `enter`, `claude`, or `codex`
normally. Entering an already connected pod adds no discovery request. Creation
also skips an existence preflight: if Docker reports that the name is taken,
rumpel imports the existing pod and asks you to retry the command.

Every attached checkout automatically receives pod branches under the existing
`rumpelpod/<branch>@<pod>` names. Attachment and reconnection catch up missed
commits and branch deletions. Local branches and working files are untouched.
Checkout identities are stored locally, so duplicate hostnames and hostname
changes need no configuration.

The creating checkout is the pod's primary Git host for its lifetime. `host`
fetches its branches, and `rumpelpod` fetches its view of other pods. Secondary
checkouts receive pod commits without exposing their branches. If the primary
is offline, fetching from `host` fails. Connecting another checkout never changes
that source. A fork uses its creating checkout as its own primary host. Upstream
branch names are preserved even if the new primary does not have those branches.

SSH forwarding is independent of Git ownership. The pod's agent socket prefers
the primary's forwarded agent when it responds and has keys. Otherwise it tries
other connected checkouts using their `sshAgent` settings. Each agent connection
stays with the chosen agent until it closes. New connections prefer the primary
again when it returns. An available key is not necessarily accepted by a given
SSH server, and failed authentication does not switch agents mid-connection.

Secondary clients can start a stopped pod and use `enter`, `exec`, `cp`, Claude,
Codex, and `fork` while the primary is offline. Files, saved agent credentials,
and creation-time environment values remain in the pod. Startup commands that
need an unavailable external service can still fail.

Delivery failures, including concurrent delivery to the same Git store, are
reported per checkout. Reconnect or run `rumpel list --sync` to retry. A
successful commit does not mean every checkout received it. If a submodule was
not initialized when a checkout connected, initialize it and run
`rumpel list --sync` to enable its branch delivery.

The pod keeps its creation-time devcontainer configuration. Changes in either
checkout do not change its workspace path, user, or lifecycle configuration.
Use `rumpel recreate` to apply current configuration. `rumpel inspect my-pod`
shows creation metadata, and `rumpel inspect my-pod --config` includes the
original and resolved configuration plus captured environment values. Clients
share the pod's workspace and agent state, so use distinct pods for independent
editing.

### Existing pods and recreation

The daemon migrates 0.16 databases automatically, preserving pod records and
forwarded ports. Existing pods keep their installed runtime and remain bound to
their original checkout. Running pods are not restarted by the upgrade.
Recreation switches a pod to the current runtime and enables shared clients.
Forking an old runtime requires recreating that source pod first. Unknown
database schemas are rejected without altering their contents.

Deleting a 0.16 Compose pod removes resources with its creation label. Named
volumes lack that identity: if any remain, deletion stays retryable and reports
their names. Inspect and remove only intended leftovers before retrying, or
use `delete --forget` to retain them and forget the pod. Recreation of such
pods is rejected before deleting their containers.

Recreation remains best-effort. There is no durable recovery checkpoint, and
failure after deletion or edits concurrent with recreation can lose work.
Save important work before recreating a pod. Durable recovery needs a separate
redesign.

### Forking pods

`rumpel fork` creates a new pod from the current state of an existing pod:

```sh
rumpel fork prototype auth-chunk
rumpel fork prototype api-chunk
```

The new pods inherit the source pod's working tree and agent state.
They do not inherit gitignored files, or files added outside the checkout after pod creation, such as manually installed system packages.

Forking is useful when one pod reaches a point where the remaining work should split into separate changes.
For example, start with one agent to investigate a feature or rough out a broad change, then fork that pod into two or more pods and ask each agent to own one chunk.
Each fork starts from the same context and continues independently.

### Port forwarding

```jsonc
// .devcontainer/devcontainer.json
{ "forwardPorts": [3000, 8080] }
```

`forwardPorts` in `devcontainer.json` exposes container ports to the local machine.
Prefer it over `appPort` or raw `runArgs: ["-p", ...]` entries, because rumpelpod tracks forwarded ports and remaps them when several pods request the same port.
The remapped ports are shown by `rumpel ports`.

### Copying files

`rumpel cp` transfers files between the local machine and a pod:

```sh
rumpel cp my-pod:/path/in/pod ./local/path
```

Exactly one side of the copy must use `POD:PATH` syntax.
Relative paths on the pod side are resolved relative to the repository root inside the container.

### The DESCRIPTION file

By default, rumpelpod instructs the agent to commit a `DESCRIPTION` file at the repo root that describes the pod branch.
When `rumpel merge` folds the branch back, the contents of that file become the merge commit message and the file is removed from the tree.

The behavior is controlled by the `merge` section of `.rumpelpod.json`.
It can be made strict (fail the merge when the file is missing) or disabled entirely.
The file path is also configurable.

### SSH key forwarding

Rumpelpod runs a per-pod SSH agent on the local machine and relays connections into the container.
Keys can be added explicitly:

```sh
rumpel ssh-add my-pod ~/.ssh/id_ed25519
rumpel ssh-add my-pod -l
```

Arguments after the pod name are forwarded verbatim to `ssh-add`.

Inside the container, `SSH_AUTH_SOCK` points to the relay socket.
The private key material never enters the container.

Keys can instead be loaded automatically:

```json
{ "sshAgent": { "keys": ["~/.ssh/id_ed25519"] } }
```

Set `sshAgent.ambient` to `true` instead to forward the invoking shell's agent. Manage that agent with `ssh-add` directly.

### Rebuilding the image

Rumpelpod detects some changes that require an image rebuild, such as modified environment variables or files in the build context.
This detection is not perfect.
To force a rebuild, run:

```sh
rumpel image build
```

Add `--pull` to fetch a fresh base image, or `--no-cache` to discard Docker's layer cache entirely.
The latter is useful when [baked build caches](#warm-build-caches) have gone stale.

## Installation

```sh
curl -fsSL https://raw.githubusercontent.com/nvidia/rumpelpod/master/install.sh | sh
```

The install script fetches the latest release tarball from [GitHub Releases](https://github.com/nvidia/rumpelpod/releases) and extracts it into `~/.local/bin/`, symlinking `rumpel` to the binary for your local machine's platform.
The tarball ships binaries for all supported architectures; they all must live in the same directory, because rumpelpod copies a matching Linux binary into every pod container regardless of your local machine's platform.

`rumpel system-install` installs a user-level background daemon that handles pod lifecycle, git synchronization, and related plumbing.
It runs as a systemd user service on Linux and a launchd user agent on macOS.
The `rumpel` CLI talks to it over a local socket.
Local state is tracked in a SQLite database under `~/.local/state/rumpelpod/` (or `$XDG_STATE_HOME`).

## `.rumpelpod.json` reference

`.rumpelpod.json` lives at the repository root.
It is optional and holds pod-specific settings that have no devcontainer equivalent.
Like `devcontainer.json`, the file is parsed as [JSON5](https://json5.org/), so comments and trailing commas are allowed.

### `build.workspaceClone`

```json
{ "build": { "workspaceClone": { "mode": "skip" } } }
```

`"local"` (default) clones from the host during image preparation unless the base image already contains a checkout.
`"skip"` omits the host Git directory from the prepared build context and skips cloning.
Both modes initialize the repository if needed and fetch from the host at startup.

### `devcontainer`

```json
{ "devcontainer": "containers/rust" }
```

Selects a `.json` file or directory containing `devcontainer.json`.
Relative paths start at the repository root; `--devcontainer` overrides this value.
Paths inside the selected configuration remain relative to its directory.

### `host`

```json
{ "host": "ssh://dev-box" }
```

Where to create the container.
Accepts `"localhost"` (the default) or `"ssh://[user@]host"`.
The SSH target is passed to OpenSSH. Configure ports and other SSH-specific settings in `~/.ssh/config`.
Mutually exclusive with `kubernetes`.

### `repoName`

```json
{ "repoName": "widget" }
```

`repoName` selects the pod namespace on the configured engine and defaults to
the checkout directory name. Names compare exactly, including case. Unrelated
repos with the same name share this namespace. Use distinct names when those
repos should have separate pods.

### `containerEngine`

```json
{ "containerEngine": "podman" }
```

Selects the local container engine and local image builder.
Allowed values are `"auto"` (default), `"docker"`, and `"podman"`.
`"auto"` tries Docker first for existing behavior, then falls back to Podman when Docker is not installed.

For Kubernetes, this controls the local build-and-push path when `kubernetes.builder` is not set.
If `kubernetes.builder` is set, Docker buildx is required.

### `sshAgent`

```json
{ "sshAgent": { "keys": ["~/.ssh/id_ed25519"] } }
```

Controls the SSH agent relayed into the pod and image builds.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `keys` | array of paths | `[]` | loads key files into the isolated per-pod agent through local `ssh-add`, with relative paths starting at the repository root and `~/` expanding to the user's home directory |
| `ambient` | bool | `false` | forwards the invoking shell's agent |

`keys` and `ambient` are mutually exclusive. Ambient mode remembers the newest
live agent supplied by commands from this checkout. Other checkouts served by
the same daemon keep their own ambient agent candidates.
With neither field configured, keys can still be managed with `rumpel ssh-add`. The command rejects ambient pods.

### `kubernetes`

```json
{
  "kubernetes": {
    "context": "my-cluster",
    "namespace": "rumpelpods",
    "registry": "ghcr.io/me/rumpelpod",
    "nodeSelector": { "pool": "dev" },
    "tolerations": [
      { "key": "pool", "value": "dev", "effect": "NoSchedule" }
    ],
    "builder": "buildkitd"
  }
}
```

Runs pods as Kubernetes pods instead of Docker containers.
Mutually exclusive with `host`.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `context` | string | required | kubeconfig context name |
| `registry` | string | required | container registry used for pod images |
| `namespace` | string | `"default"` | |
| `nodeSelector` | map<string,string> | none | labels that pods must match to be scheduled |
| `tolerations` | array of toleration | none | see below |
| `builder` | string | none | name of a pre-existing `docker buildx` builder; without it, images build locally with `containerEngine` and are then pushed |

Each toleration is a [Kubernetes toleration][kubernetes-toleration] with the same field names.
`key` and `effect` are required; `value` and `operator` are optional.

[kubernetes-toleration]: https://kubernetes.io/docs/concepts/scheduling-eviction/taint-and-toleration/

### `claude`

```json
{ "claude": { "dangerouslySkipPermissions": false } }
```

The `claude` object configures the `rumpel claude` command.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `dangerouslySkipPermissions` | bool | `true` | passes `--dangerously-skip-permissions` to the claude CLI. The pod already provides an isolated environment, so Claude does not need its own tool-call approval flow on top. |

### `codex`

```json
{ "codex": { "dangerouslyBypassApprovalsAndSandbox": false } }
```

The `codex` object configures the `rumpel codex` command.

Pods receive the complete Codex release package matching the version of the
local CLI, including its manifest and bundled tools. The first `rumpel codex`
invocation starts Codex's native daemon. Rumpelpod bridges the local TUI to its
Unix socket; Codex owns its managed package, updates, and process lifecycle.
Image preparation installs procps if the image's ps lacks the native daemon's
required options (using apt or apk). Other images need procps preinstalled.
Installing Codex or using another agent does not activate the daemon.
Existing pods keep their installed Rumpelpod binary and previous app-server
lifecycle. Both implementations expose the same interface to the host daemon.

After activation, the daemon survives TUI disconnects. Rumpelpod starts it again
when a frontend needs it or when Rumpelpod starts the existing pod. This uses the
existing container server setup, without changing the container's entrypoint.
A new or forked pod needs its own `rumpel codex` invocation to activate
this startup behavior.

Use native Codex commands inside the pod to manage the same daemon, for example:

```sh
rumpel enter dev -- /opt/rumpelpod/bin/codex app-server daemon version
rumpel enter dev -- /opt/rumpelpod/bin/codex app-server daemon restart
rumpel enter dev -- /opt/rumpelpod/bin/codex remote-control start
rumpel enter dev -- /opt/rumpelpod/bin/codex remote-control pair
```

Remote control requires Codex's ChatGPT login and the corresponding experimental
mobile access. Pairing and remote-control settings belong to Codex; Rumpelpod
adds no separate pairing command or remote-control flag. Forks keep conversations
and login credentials but get a new installation identity with remote control
disabled; pair the fork separately.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `dangerouslyBypassApprovalsAndSandbox` | bool | `true` | initializes the pod's Codex config to bypass approvals and sandboxing. The pod already provides an isolated environment, so Codex does not need its own sandbox on top. |

On first use, Rumpelpod copies local Codex credentials and config into the pod.
`--no-dangerously-bypass-approvals-and-sandbox` preserves the configured permission
defaults during that initialization. Later connections preserve the pod's
credentials and config, including native login refreshes and edits. A pod with
its own login can reconnect even after credentials are removed from the host.
Change `~/.codex/config.toml` inside the pod to change its persistent defaults.

With bypass enabled, new threads inherit the daemon's defaults until you choose
permissions in Codex. That choice also applies to subsequent `/new` commands;
resumed threads keep their saved permissions. Use the opt-out flag when forwarding
your own permission flags to the TUI.

### `pi`

```json
{ "pi": { "trustWorkspace": false } }
```

The `pi` object configures the `rumpel pi` command.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `trustWorkspace` | bool | `true` | pre-trusts the workspace (`defaultProjectTrust: "always"`) so pi's TUI does not block on the project-trust prompt. The pod already provides an isolated environment. |

### `injectSystemPrompt`

```json
{ "injectSystemPrompt": false }
```

Whether to write a rumpelpod-aware system prompt into each installed agent's prompt location (`/etc/claude-code/CLAUDE.md` for Claude, `~/.codex/AGENTS.md` for codex, `~/.pi/agent/SYSTEM.md` for pi, `~/.grok/rules/rumpelpod.md` for grok) so the agent knows about the devcontainer layout, git remotes, and the push-on-commit flow.
The description is identical for every agent, so this is a single pod-level switch rather than a per-agent one.
Defaults to `true`.

### `merge`

```json
{
  "merge": {
    "description": "required",
    "descriptionFile": "MERGE_MSG"
  }
}
```

The `merge` object controls rumpelpod's `DESCRIPTION` file convention.
By default, rumpelpod instructs the agent to keep a `DESCRIPTION` file at the repo root that describes the pod branch.
When `rumpel merge` folds the branch back into the working branch on your local machine, the contents of that file are used as the merge commit message and the file itself is removed from the tree.
The convention can be made strict so a missing file fails the merge, or disabled entirely.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `description` | `"auto"` \| `"required"` \| `"off"` | `"auto"` | `"auto"` uses the file when it exists and skips the feature silently when it does not; `"required"` fails the merge when the file is missing; `"off"` disables the feature entirely |
| `descriptionFile` | string | `"DESCRIPTION"` | path of the file within the pod branch, relative to the repo root. Ignored when `description` is `"off"`. |
