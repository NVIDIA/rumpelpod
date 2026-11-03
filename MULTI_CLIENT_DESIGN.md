# Pods across client checkouts

A pod belongs to a repository namespace on a container engine. Clients keep
local bindings and connections to that pod. The container holds the creation
settings and agent state needed to use it from another checkout.

## Identity and local bindings

The repository namespace is `repoName` from `.rumpelpod.json`, or the checkout
directory name when it is unset. Names compare exactly, including case. Git
remote URLs and absolute checkout paths do not identify the repository.

Two checkouts named `widget` on the same engine therefore share pod names.
Unrelated repositories with that name need different `repoName` values. All
clients attached to a pod use the same working tree and agent sessions.

A local binding records the checkout path, pod name, engine, namespace, and
immutable container instance. Changing a checkout's default engine does not
move an existing binding. An explicit host selection must match that binding.
Changing `repoName` does not rename existing pods.

The local Git ref store cannot represent two different instances under the
same `refs/rumpelpod/<branch>@<pod>` names. Ownership records in the common Git
directory reject conflicting engine or namespace bindings. Linked worktrees
share those records. Independent clones have separate ref stores.

Independent superprojects must also have separate submodule ref stores. Normal
submodule clones satisfy this, including clones that share only object storage.
Manually linking submodules from independent superprojects into the same ref
store is unsupported. Root ownership records cannot detect those collisions.

Each checkout has a persistent client ID, secret, and monotonic generation clock
in its private Git directory. A common Git store also has a persistent ID.
This distinguishes delivery recipients that share refs from independent
clones. Hostnames are not Git identities. Moving a checkout or rebuilding
its daemon database retains its identity while its Git directory remains.
Explicit sync relocates the existing bindings after a move. Replacing the Git
directory invalidates their credentials. Explicit sync can then attach that new
checkout as a secondary, preserving the previous binding metadata in the database.

## Discovery

| Operation | Behavior |
| --- | --- |
| `rumpel list` | Show locally known bindings and cached status. |
| `rumpel list --host HOST` | Filter the cached view without connecting. |
| `rumpel list --sync` | Connect to the selected engine, discover this repository's pods, import their metadata, and sync eligible connected pods. |
| Known, connected pod | Use the existing connection without discovery or a new health check. |
| Authorized creation of an unknown pod | Attempt creation without an existence query. |
| Creation name conflict | Inspect and import the existing pod, then report that the command can be retried. |

Explicit discovery does not start containers, agents, or pod tunnels. It can
work with an empty local database. A failed inventory query leaves cached
records intact. A later Git delivery failure does not undo a successful import.

Pods created by another client appear after `list --sync` or creation-conflict
import. There is no background inventory polling. Completion and internal
selection use local state.

A new creation can do image preparation before discovering a name conflict.
Only the engine's specific name-conflict error triggers import. Other failures
remain errors, and a conflicting unrelated container is never adopted.

## Creation metadata and lifecycle

Small engine labels identify the schema, repository namespace, pod name, and
creation instance. `/opt/rumpelpod/manifest.json` holds the larger snapshot:

- Raw devcontainer text and resolved launch configuration.
- Workspace, user, captured local substitutions, and image provenance.
- Creator checkout identity and pod API credentials.
- Compose model, project, service, and generated override where applicable.
- Git initialization and setup-completion checkpoints.

The manifest is installed before setup. Imports validate its identity against
the engine labels and read it through the archive API, including for stopped
containers. Unsupported or missing metadata does not become a ready binding.

Reconnect uses the stored settings rather than the attaching checkout's
current devcontainer. Recreate uses the invoking checkout's current settings.
Fork uses the source pod's saved configuration, working tree, and agent state,
with a new instance and a new creating checkout.

`rumpel inspect POD` shows cached creation metadata. `--config` includes the
raw and resolved configuration and captured environment values. Configuration
can contain secrets. The pod token is excluded from both views.

Agent configuration completion is recorded inside the pod and protected by
pod-local locks. A new client's empty database does not authorize replacement
of existing credentials or sessions. The running pod server retains its setup
result for attaching clients. A failed initial Git setup is not silently
repeated over an existing workspace.

Lifecycle operations target immutable container IDs. Stop, delete, and recreate
affect all clients attached to that instance. Separate clients can race, but
an old binding must not stop or delete a replacement through a reused name.

For Compose, the workspace container uses the same naming rule as other pods
and holds the discovery labels and manifest. Docker rejects another workspace
with that name. Each creation has its own Compose project, so cleanup can target
the failed attempt without touching the existing pod. Discovery reads completion
from the workspace itself and can repair an unfinished local database record.
Named volumes, local bind mounts, and explicitly external resources retain
their configured sharing behavior. Remote bind mounts uploaded by the client
use anonymous container volumes, so unrelated namespaces and replacement
instances cannot overwrite one another's copies. Recovery cleanup targets the
failed creation identity even when another client has reused its pod name.

Recreation captures a private recovery checkpoint on disk before deletion. Git
history, HEAD, dirty files, cached LFS contents, and agent archives remain
recoverable if the replacement fails. An unresolved checkpoint blocks another
recreation. Recovery is explicit rather than replayed over potentially newer
work. Submodule repositories and custom LFS storage currently cause refusal
before deletion because those stores are not included in that checkpoint.

Both fork and recreation restore inherited state inside the creation completion
phase. The manifest remains uninitialized until restoration succeeds, so another
checkout cannot attach to a partially restored pod.

## Git source and branch delivery

The creating checkout is the primary Git host for the pod's lifetime. `host`
fetches that checkout's branches. `rumpelpod` fetches its view of other pods.
Secondary checkouts receive pod branches without exporting their own branches.
There is no command or protocol endpoint to change the primary.

The creator recorded in the manifest remains authoritative across reconnect,
container restart, and local database reconstruction. Kubernetes uses its
original bootstrap registration. Host tracking refs use the ordinary
`refs/remotes/host/*` namespace.

Every attached checkout receives the complete pod-owned branch set, including
branch deletions. Delivery runs after commits and during attachment and
recovery. Explicit sync and fork request delivery to the invoking checkout.
Local branches and working files in recipients remain untouched.

Each delivery captures immutable branch tips before preparing LFS objects and
pushes that same snapshot. A lock covers the pod repository and destination
Git store through both the namespaced refs and the primary shortcut. This
orders deliveries through linked worktrees that share refs. Independent
stores and repositories sync independently.

Acknowledgment refs and LFS evidence belong to each recipient. Fetched host
branches are evidence only for the creator's route. LFS uploads become visible
atomically in the destination's common Git object store.

Delivery credentials allow receive-pack, LFS upload, and the checkout's
configured SSH agent. They do not allow upload-pack or LFS download. The host
access hook allows updates only in the requesting pod's ref namespace. The
Git backend retains the instance-ownership lock until its operation finishes,
so a push admitted for an old instance cannot update a replacement's refs.

Delivery failures identify the recipient and do not prevent commits or other
recipients from progressing. A successful commit does not prove every checkout
received it.

### Capability refresh

A registration includes destination store IDs for the root repository and
initialized submodules. A missing submodule gets an unavailable delivery route
rather than an assumed store identity.

After initializing a submodule, `rumpel list --sync` captures fresh destination
capabilities and includes them in its existing Git synchronization request.
Fork uses the same request. The pod updates that registration under its client
lock before delivery, preserving the registered URL, credentials, and primary
identity. Transport and capability generations are tracked independently using
that clock. An older capability refresh is rejected, while a transport setup
that finishes later retains capabilities already published by explicit sync.

Delivery URLs include the destination Git store identity. A replaced submodule
store rejects the old route until explicit sync refreshes it. Refresh discards
acknowledgments from the previous store and runs exclusively with delivery, so
a replacement cannot inherit evidence that it already has missing LFS objects.

This refresh is separate from creating a tunnel. A healthy connection does
not need to be replaced, and ordinary `enter` and `exec` do not gain requests.

## SSH forwarding

SSH agent selection is independent of the Git source. Every checkout offers
its configured or ambient agent through its existing tunnel. Ambient sockets
are remembered per checkout, including when one daemon serves several checkouts.

On a new connection to the pod's agent socket, the pod tries the primary first,
then other clients in a stable order. An agent that responds with keys is
preferred to an empty agent. If all responsive agents are empty, an empty one
remains usable for `ssh-add`. Each probe has a deadline. Ordinary pod commands
do not probe agents unless they use the agent socket.

An agent connection stays on its selected route until it closes. A disconnect
ends that connection. A new connection evaluates availability again and prefers
the primary when it has returned. Signing requests are not replayed against
another agent. Advertised keys are not a guarantee of authentication to a
particular SSH server.

## Verification and compatibility

The integration tests exercise discovery, creation conflicts, captured settings,
secondary restarts and file commands, delivery restrictions, LFS, submodules,
shared worktrees, source recovery, SSH selection, signing, and connection pinning.
Claude and Codex coverage checks startup and credential preservation during a
secondary restart. Conversation continuity needs separate assertions.

The compatibility target is version 0.16.0 from `host/main`, commit
`e38ce3c9a1bdfffb91c92f49f6d023741d8afce7`. Tests build that exact executable,
create Docker and Compose pods with it, then upgrade only the host executable.
They verify database migration, running and stopped pods, credentials, Git
transfers, forks, and explicit recreation.

The database records the runtime protocol separately from pod state. Existing
pods retain their executable, old tunnel greeting, and Git sync requests. Their
old path-based container identities stay bound to the original checkout. Before
control operations use a legacy container name, the host verifies its saved
creation identity and records the immutable container ID. Discovery does not
adopt these pods into another checkout. Legacy forks inherit the source runtime.
Recreation creates a pod with the current protocol.

Legacy Git clients receive a virtual `refs/rumpelpod/host-head` advertisement
that points to their creating checkout's HEAD. The host does not write a
synthetic ref into the checkout, where it could collide with a pod of that name.
Current clients fetch native HEAD. Both protocols use the same mandatory receive
guard before invoking the user's configured Git hooks.

Intermediate runtimes from development of this feature are not a compatibility
target. An unsupported tunnel protocol fails with an error rather than being
treated as a current registration.
