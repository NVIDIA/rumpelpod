# Rumpelpod

Manage multiple independent workspaces of a repository in Docker or Podman containers, or Kubernetes pods, on local or remote hosts.
Designed for running LLM coding agents.

**Full documentation in the [user guide](GUIDE.md).**

```bash
curl -fsSL https://raw.githubusercontent.com/nvidia/rumpelpod/main/install.sh | sh
```

Requirements: git, Docker or Podman, optionally ssh and kubectl.

## What Is This?

Rumpelpod manages named, independent workspaces ("pods") of a repository inside containers.
Each pod has its own full clone of the repository, synced via git, so multiple agents can work concurrently without interfering with each other or your local machine.

Containers can run on the local Docker or Podman engine, on a remote Docker host via SSH, or on Kubernetes.
Rumpelpod handles git synchronization, port forwarding, and container lifecycle in all cases.

The main use case is running LLM coding agents.
Typical workflow:

1. Launch Claude Code in a pod with `rumpel claude my-task`, typically several in parallel on different tasks.
2. Each agent works autonomously inside its own container.
3. Review changes with `git diff ...rumpelpod/my-task` or `git difftool ...rumpelpod/my-task`.
4. Merge results back with `rumpel merge my-task`.

Both Claude Code and OpenAI Codex are supported as first-class agents via `rumpel claude` and `rumpel codex`.
Rumpelpod is designed around iterating on multiple changes in parallel, reviewing each agent's work and asking for revisions until the change looks good.

Rumpelpod aims for minimal setup and compatibility with existing standards where configuration is necessary: project-tailored container images are defined using [devcontainer.json](https://containers.dev/), and compatibility with battle-tested secure runtimes such as gVisor and Kata Containers enables strong container isolation.

## Name

<a href="https://commons.wikimedia.org/wiki/File:The_Blue_Fairy_Book,_p._99.jpg">
  <img src=".github/rumpelstiltskin.jpg"
       align="left" width="30%" hspace="20" vspace="5"
       alt="Rumpelstiltskin illustration by H. J. Ford, from Andrew Lang's Blue Fairy Book (1889)">
</a>

Rumpelstiltskin (*rumpeln*: to rumble) is a productive but unruly Goblin from a Brothers Grimm fairy tale.

`rumpel codex <pod>` preserves the pod's native Codex login, including token
refreshes and logout, as well as its configuration and conversations. A new
frontend checks the app-server bootstrap protocol before opening the TUI. Codex
account authentication failures report the affected pod and retain the original
error details; an unrelated service's HTTP 401 is not classified as a Codex login
failure. If authentication prevents recovery after a frontend exhausts its
reconnect budget, rumpel terminates that frontend and reports the error to
attached clients. Detached failed frontends are also removed so the next
attachment checks authentication again. `codex login status` is not a check
for revoked credentials.

To explicitly replace a pod's login with the current host's `~/.codex/auth.json`,
run `rumpel codex <pod> reauth`. Missing, malformed, or unsupported host credentials
are rejected before changing the pod or its frontend; run `codex login` first.
Reauth checks the credential file's shape, not its online validity. It stops the
native Codex daemon, atomically replaces only credentials with mode 0600, starts
Codex again, and opens a fresh frontend with `resume --last`. Configuration and
conversations stay in place. The cached frontend and proxy are discarded; other
services and the pod server keep running. Other clients attached to this pod's
Codex daemon will lose their connections during the restart.

If the copied host login is also revoked or expired, run `codex login` on the
host and retry `rumpel codex <pod> reauth`. Authentication failures return an
error instead of retrying indefinitely. API keys are checked for presence;
`account/read` does not establish whether an API key can complete inference.
The protocol is documented in the [official Codex app-server documentation](https://learn.chatgpt.com/docs/app-server).
