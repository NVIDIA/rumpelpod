# Pods across client checkouts

Make the Docker host authoritative for pod identity and creation
metadata, and keep each client daemon's database as a cache plus local connection
state. Discover unknown pods on explicit inventory sync or after a creation
name conflict. Commands using an already connected pod keep their existing path
without another remote request.

Two checkouts named `widget` on the same Docker engine share the same pod
namespace, even when their parent directories, machines, or Git remotes differ.
They can both attach to the same running workspace and agent sessions. Connecting
does not clone over that workspace, rebuild its image, or rerun creation hooks.

## Repository identity

Add `repoName` to `.rumpelpod.json`:

```json
{
  "repoName": "widget",
  "host": "ssh://build-machine"
}
```

When absent, use the basename of the repository root returned by the existing
Git root discovery. Thus `/home/alice/widget` and `/work/bob/widget` match;
`widget-other` can join them by setting `repoName` to `widget`. Git worktrees
with different directory names need the same explicit override.

Keep this setting in `.rumpelpod.json`: repository discovery must work before
loading or resolving a devcontainer, including when that file is missing or
broken in the attaching checkout. Do not use the devcontainer's display name,
image name, branch, remote URL, or creation configuration as identity.

Compare names exactly and case-sensitively. Reject empty names, non-UTF-8
basenames, path separators, control characters, and leading/trailing whitespace;
require an explicit valid override when the default is invalid. Sanitization is
only for the readable portion of Docker resource names. Include a hash of the
full, length-delimited `(repoName, podName)` pair in those names, and check the
full labels on lookup so truncation or a hash collision cannot adopt another pod.

The shared key is `(Docker engine, repoName, podName)`. The engine supplies the
namespace; its SSH address is not embedded in the resource name. Different SSH
aliases reaching the same engine therefore discover the same pod. Different
Docker sockets, rootless stores, and Docker versus Podman are different stores.
Two unrelated repos named `widget` intentionally collide unless one overrides
`repoName`; a remote-URL heuristic must not silently change that rule.

Pod names are shared within that namespace, not owned by the client that chose
them. If A creates `fix-login`, B's normal request for `fix-login` connects to
that pod. B must choose another name for a separate workspace. An explicit
create-only operation fails if the name is already taken, and simultaneous
creators rely on Docker name uniqueness rather than creating client-specific
duplicates. Never automatically append a client hostname to a pod name.

Different Docker engines can each contain `widget/fix-login`; local lookups
must include the selected engine and must not pick whichever record appears
first. The existing local `refs/rumpelpod/<branch>@<pod>` namespace cannot hold
both instances safely. Guard ownership of that ref namespace in the actual
Git ref store, including shared worktrees. Reject a registration from any
different logical scope that would claim it, whether the engine or `repoName`
differs. Recreating the same logical pod transfers ownership to the new instance
and fences the previous instance's route tokens. Until scope-qualified pod refs
are designed, use a distinct pod name or independent clone for conflicting
scopes. Sharing several clients of the same logical pod does not have this
ambiguity.

Changing `repoName` changes which namespace that checkout selects; it does not
rename pods. Check the repository namespace locally before using a cached
connection. Existing bindings retain their host when configuration defaults
change; an explicit host override must match the binding on warm commands too.
Keep host transport reuse keyed by the existing host connection key; no remote
host-identity check is added to a warm command. Host alias deduplication within
one daemon is optional and must not be necessary for correctness.

## Discovery and the connection path

Keep ordinary commands on local state and their existing connection paths.
Do not insert inventory refresh or name-existence checks before enter, Claude,
Codex, or successful creation. Use a shared import path for explicit sync and
creation-conflict recovery, with separate policies for connecting to existing
pods, starting them, and authorizing creation.

| Situation | Action |
| --- | --- |
| Matching prepared connection is alive | Return it from local state. No discovery, inspect, metadata read, or new health request. |
| Local record exists, connection is cold | Reuse the normal reconnect inspection to validate the instance and load missing metadata. |
| Pod is unknown locally, creation is authorized | Attempt creation without a preflight existence lookup. Docker's unique name detects a conflict. |
| Pod is unknown locally, creation is not authorized | Report that it is not known locally; offer explicit sync or the existing creation confirmation flow. Do not assert remote absence. |
| Creation reports a name conflict | Inspect that name, validate its identity, and import existing pod metadata before returning an error that directs the user to retry. |
| `rumpel list` | Return cached inventory and status; do not initiate remote discovery. |
| `rumpel list --sync` | Connect to the selected engine if needed, refresh its repo inventory, and retain existing Git-ref synchronization for connected pods. |
| Background UI polling or completion | Use cached inventory. An explicit sync requests discovery. |
| Existing connection fails | Invalidate that route and reconcile the instance on the recovery path. Do not replay an execution that might already have run. |

Use the existing `--sync` flag; do not add a separate `--refresh`. Add `--host`
to list with the same target syntax and precedence as other commands. With no
override, resolve the host from `.rumpelpod.json` or the normal localhost default.
`--host` selects a target; `--sync` requests connection and refresh:

```sh
rumpel list
rumpel list --sync
rumpel list --host ssh://build-machine --sync
```

Explicit sync must work with an empty local database and an entirely disconnected
host. Establish the selected host connection rather than enumerating only hosts
found in local pod records or skipping SSH hosts without an existing connection.
Query only the selected engine and repository namespace, not arbitrary hosts.
Without `--sync`, `--host` filters the cached view and must not establish a
connection. Show when no pods are known locally and point to `--sync`; an empty
cache does not mean no pods exist remotely.

The current cached list implementation can query a backend to warm container
IDs after daemon startup. Move that work out of ordinary list into connection
recovery or explicit sync, so cached listing is predictable. Explicit sync uses
a label-filtered container list and, where needed, a batched inspect. It includes
stopped pods and can leave detailed creation metadata lazy until attachment.
Do not start pods, agents, or per-pod tunnels just to discover inventory.

Save imported inventory before the existing Git-ref sync step. Preserve that
step's behavior of requesting pushes only from eligible already-connected pods;
do not attach every discovered pod or enroll it in automatic commit sync.
Report inventory errors and per-pod Git sync errors distinctly. A Git push error
must not roll back a successful inventory import. Every explicit sync refreshes
the inventory, even if the host was previously warmed. A failed backend query
leaves cached records stale rather than deleting them. Neither stale cache nor
a previous not-found result can suppress an explicit sync or conflict import.

For example, A creates `fix-login` while B is unaware. B can run `list --sync`
and then enter it normally. Alternatively, B authorizes creation of `fix-login`;
Docker rejects the duplicate name, B imports the existing pod, and that command
fails with an actionable message. B's next enter or Claude command follows the
known-pod reconnect path using the stored metadata. Only that conflict path pays
for discovery; successful creation does not add a preflight roundtrip.

This deliberately accepts wasted image preparation or host initialization before
a conflict is reported. Do not add a preliminary reservation container for plain
Docker pods solely to avoid that work. A client whose current devcontainer is
invalid may fail before reaching Docker creation; explicit `list --sync` is how
it discovers an existing pod without loading its local creation configuration.
If the conflicting pod is still initializing or lacks a valid manifest, report
that condition and offer sync/retry; do not mark it ready or run its setup again.

Restructure `confirm_pod_creation`, which currently performs a synchronous list
before launch. Use the local scoped record instead and word confirmation as
creation of a pod not known locally. Keep existing creation authorization, but
remove the unconditional backend list even when `--create` is passed. A known
pod uses its stored settings before reading the checkout's devcontainer. A
reconnect or import error must not silently fall through to creating a duplicate.
Only a recognized name conflict enters conflict recovery; unrelated failures
remain errors. Validate labels before importing, and never modify an unrelated
container that happens to occupy the deterministic name.

Extend existing prepared-connection requests with the locally resolved scope;
do not insert a separate daemon RPC ahead of a prepared hit. The performance
contract is zero additional network exchanges for an already connected pod and
no existence preflight for a new creation. Adding fields to existing requests or
event greetings is allowed. There is no background polling requirement: pods
created elsewhere appear after explicit sync or conflict recovery, while cached
views can remain stale. Automatic inventory updates can be considered separately
without adding work to foreground command paths.

## Metadata that travels with the pod

Use small Docker labels as an index:

- `dev.rumpelpod.schema`: metadata schema version.
- `dev.rumpelpod.repo_name`: full logical repository name.
- `dev.rumpelpod.name`: full logical pod name.
- `dev.rumpelpod.creation`: identity derived from the fresh pod token.

Store the pod-specific snapshot outside the checkout at
`/opt/rumpelpod/manifest.json`, after image creation. Reject user runArgs that
replace reserved labels. Large config blobs and tokens do not belong in labels.

| State | Contents and authority |
| --- | --- |
| Immutable creation manifest | Schema, names, instance ID, creation time, creator version, source checkout path for diagnostics, and image reference. |
| Configuration snapshot | Raw devcontainer JSON/JSONC; resolved launch configuration, user and workspace path, mounts, captured local environment substitutions, ports, and lifecycle commands. |
| Compose snapshot | Rendered Compose model, generated override, project and service names, and resources belonging to this instance. |
| Private bootstrap state | Pod API bearer token and required secret launch values, separate from ordinary inspect output. |
| Mutable pod state | Initialization status, lifecycle completion, agent configuration initialization, primary Git client, and client registrations. |
| Local client state | Checkout bindings, connection endpoints, transport handles, forwarded local ports, SSH sockets, local agent proxies, and inventory freshness. |

Raw configuration alone is insufficient: `${localWorkspaceFolder}`, local
environment interpolation, default image selection, and relative paths may
resolve differently on B. Persist the resolved settings consumed by runtime
code. Preserve original text for inspection; reconnect must not reinterpret
that text against B's path or environment. Values resolved only at first setup
(for example user environment probing) go into persisted runtime state.

Configuration can contain secrets. Protect the snapshot and token using the
existing container-user/root access model, keep sensitive values out of logs
and default metadata output, and never copy the entire invoking environment.
Clients with Docker execution access are already within the pod's trust
boundary. The namespace is a discovery convention, not an authorization policy.

Write the manifest and bootstrap state before initial setup, using temporary
files and atomic rename. A single-container launch becomes create, install
state, then start/setup; mark setup complete durably before announcing readiness.
Persist the setup outcome as well, so every attaching client sees a failure
instead of the first event subscriber consuming it for everyone else.
Read state through the Docker archive/copy mechanism when importing, so stopped
pods can be discovered without starting them. Running pods can return the same
descriptor in their existing setup/event greeting. Validate the manifest's
instance and names against labels before accepting it.

The pod owns the API token; a second client reads and caches it rather than
generating a replacement. Every creation/recreation gets a new instance ID and
token. Forks preserve the source configuration snapshot but receive new identity,
tokens, lifecycle state, and client registrations.

Reconnect, server restart, and agent launch consume stored runtime settings.
Neither A editing its devcontainer nor B having another devcontainer changes an
existing pod. In particular, replace both the non-Compose reconnect path that
reloads the host config and pod startup's workspace-based configuration loading.
Recreate deliberately loads the invoking checkout's current configuration;
fork defaults to the source snapshot. Historical inputs describe creation,
but do not guarantee that deleted bind sources or build contexts can be rebuilt.

Expose a read-only `rumpel inspect <pod>` view with creation provenance and raw
versus resolved configuration, with an explicit option for sensitive values.

## Local storage and shared state

Keep the normal `(repo_path, name)` database record as a cached instance and
local checkout binding. Each record stores its engine, repository namespace,
manifest, immutable container ID, and checkout-specific Git route token.
Checkouts using the same daemon reuse host transports while retaining separate
pod connections, Git routes, and ports. Checkout identity and its monotonic
connection generation live in the checkout's private Git directory, so moving
a checkout or rebuilding its daemon database preserves that identity.

Local lifecycle locks serialize operations within a checkout binding. Concurrent
lifecycle operations from different bindings may fail, as with separate daemons.
Persist the actual Docker container ID, and target that immutable ID after
resolution. Verify instance labels when recovering a stale record; never stop
or delete a replacement container through an old name-based handle. Events
invalidate only the connection generation they belong to.

The local database must not decide whether shared setup has run. In particular,
`claude_config_copied` cannot remain authoritative per client: B's empty database
must not cause it to overwrite A's credentials or conversation state. Serialize
initialize-if-absent for agent files inside the pod, persist completion there,
and return it in the existing greeting. Reuse existing agent processes and
sessions; local Claude/Codex frontends and proxies remain client-owned. Updating
shared credentials is an explicit action, not a side effect of attaching.

## Git and SSH with several clients

Each checkout has a persistent ID in its private Git directory and a separate
reverse tunnel. Hostnames do not identify clients or name Git refs. There is
no `clientName` setting. The pod API token identifies the shared pod while
checkout credentials identify a specific Git route.

The creator initially owns the Git source. Inside the pod, `host` fetches that
checkout's branches and `rumpelpod` fetches its view of other pods. The default
SSH agent also comes from that checkout. Secondary clients can use the pod and
receive its branches without exposing their own branches. An unavailable owner
causes a source fetch to fail. There is no fallback to another checkout.

`rumpel connect POD --take-over-git` explicitly selects the invoking checkout
as the new source. Ordinary registration, reconnect, delivery, and merge do not
transfer ownership. The former owner stays a delivery recipient. Ownership is
stored in the pod's Git configuration and overrides the creator recorded in the
creation manifest.

Takeover fetches a fresh snapshot and prepares every repository configuration
before publishing the new source. A config lock conflict leaves the old source
intact. Errors during publication restore the previous configs and aliases.
Rollback errors are reported explicitly.
The snapshot has a unique internal namespace under `refs/rumpelpod-source/`.
The `host` URL, fetch refspec, owner ID, and snapshot ID are published together
using Git's configuration lock. Conventional `refs/remotes/host/*` aliases
refer to the selected snapshot. The alias list is persisted so branch deletion
and file to directory transitions can be reconciled. Branches containing `@`
retain their ordinary names.

Each source selection uses a new snapshot ID, even when returning to the same
checkout. An older fetch finishes in its original snapshot. Its hook checks the
current selection before refreshing aliases, so it cannot overwrite the new
owner's view. Host upstreams continue to mean the current owner through fork
and restart. There are no named client source remotes.

Client registration and takeover are serialized in the pod. Route generations
reject stale reconnects. The default SSH route follows the same source change.
Git operations retain the route they started with or fail if that route is
lost. Takeover does not redirect an operation already in progress.

Every registered checkout has a private delivery remote. Its credentials allow
receive-pack and LFS upload, but not upload-pack, LFS download, or SSH agent
access. Receive-pack hides checkout heads and advertises the pod ref namespace.
The host hook permits changes only to that pod's refs. Source credentials are
provided on creation or explicit takeover and are not installed for secondary
checkouts. This separates automatic delivery from source access.

Automatic delivery reconciles the complete pod branch set on commit, attachment,
and reconnect, including deletions. Repositories and recipients sync independently.
Each delivery captures immutable branch tips before preparing LFS objects, and
pushes that same snapshot. A lock for each pod repository and destination Git store orders commit
delivery with reconnect catch-up. Linked worktrees share this lock when their
destination refs share a common Git directory. Independent clones stay parallel. Each recipient has its own tracking refs
and LFS evidence. Acknowledgement from one checkout says nothing about another.
Failures identify the destination and leave commits usable. Reconnection retries
missed work. Local branches and working files in recipients remain untouched.
Commands such as merge request synchronization to their invoking checkout when
they need it. There is no separate fetch command to maintain secondary clients.
A submodule missing from a checkout at registration has a disabled delivery route. After
initializing it, reconnect to register its actual destination store. Host access
hooks are installed in initialized submodule stores as well as the root store.

A local Git ref ownership record binds a pod name to an engine, repository
namespace, and immutable instance. The Git HTTP backend holds the corresponding
lock through receive-pack and its hooks. Deletion and replacement acquire that
same lock, so a request admitted for an old instance cannot update a replacement's
refs. The lock lives in the backend process, so a disconnected HTTP consumer
does not release it before the Git operation finishes.

## Creation races and lifecycle operations

Docker's unique deterministic container name arbitrates single-container
creation. Attempt create without a discovery preflight and let a name conflict
trigger targeted import. After successful import, the loser reports that another
client created the pod and the next command can attach. It must not delete or
reinitialize the winner. Failed cleanup uses only resource
IDs belonging to the loser's own instance. No distributed lock service or
cross-client build coordination is needed.

A container whose manifest is absent or whose setup is incomplete is visible
as initializing/broken, not absent. Another client may wait on the existing
setup stream or return a clear error; it must not run creation hooks itself.
Recovery of abandoned initialization can be explicit rather than automatic.

Compose needs a reservation before any services are created because a project
name alone does not make two concurrent `compose up` operations exclusive.
Use a small stopped anchor container with the deterministic pod name, labels,
and metadata. Its successful creation reserves the name; services carry its
instance label. List/import resolves the anchor to the agent service and
validates that service's instance. Keep the anchor until all service cleanup
has succeeded. Copy the manifest to the agent before setup and mark the anchor
complete after successful setup; stopped imports can read the anchor. Compose
reconnect and stop/delete use the stored model, not B's files. The anchor is a
Compose resource, not a new host-wide service.

Derive the Compose project name and all rumpelpod-owned service, network, and
volume names from the instance ID. Only the anchor has the deterministic logical
name. A stale `compose down` must therefore address only the old instance, even
if a replacement appeared after label validation. Reject fixed `container_name`
or owned-resource names that defeat this isolation; explicitly external
resources remain user-managed and must not be deleted by pod cleanup. Target
the anchor itself by its captured immutable Docker ID.

Stop/delete/recreate affect all attached clients. Normal stream closure
invalidates their prepared connections; reconnect inspects the remote instance.
A stale client can fail during concurrent lifecycle changes. Preserve data by
failing on instance mismatches and conflicting operations rather than trying
to merge lifecycle actions. Do not add a warm-path inspection to prevent this
exceptional race. Deleting shared resources cannot clean refs in an offline
checkout immediately; reconcile those local caches when it next refreshes.

The first implementation targets Docker engines, local and SSH. Keep repository
identity and descriptors backend-independent, but explicitly reject discovery
of unsupported backend/schema combinations rather than claiming Kubernetes or
Podman support before their reservation and metadata paths are verified. No
legacy path-based pod adoption or database migration is required for this change.

## Implementation and validation

Implement in this order, with integration tests at each step:

1. Add repository scope and immutable instance descriptors in `config.rs`,
   `executor/mod.rs`, `executor/engine.rs`, `daemon/protocol.rs`, and `daemon/db.rs`.
   Store creation metadata and consume it consistently even for one client.
2. Separate pod API credentials from checkout Git credentials; make reverse
   tunnels and Git/SSH routing support multiple registered clients. Move agent
   initialization authority into the pod and decouple connection readiness from
   the primary client's availability.
3. Add explicit inventory sync and creation-conflict import, and remove the
   synchronous list from creation confirmation. Preserve `prepared_connection`,
   `exec_connection`, and existing agent fast paths. Add list host selection and
   ensure explicit sync connects even without any local pod records.
4. Cover stop, delete, fork, recreate, and Compose reservations, and expose
   inspection and Git source takeover. Update user documentation to explain
   namespace collisions and Git routing.

The main integration fixture uses two separate checkouts named alike, two homes
and databases, and one Docker host. Also test two checkout bindings served by
the same daemon, since that exposes token-routing and connection ownership bugs.

Required cases include:

- After explicit list sync or creation-conflict import, B connects, enters,
  runs Claude/Codex, copies files, and receives pod commits without A's database,
  with A still attached and with A offline.
- Same basename matches across paths; an override joins differently named
  directories; different names and different engines stay separate. Long names
  that share a sanitized prefix do not collide. Cover host overrides on warm
  commands and multiple SSH aliases without requiring alias deduplication.
- B has missing, invalid, or changed devcontainer configuration and different
  environment values. Running, stopped, and restarted pods retain creation-time
  user, workspace, mounts, lifecycle configuration, and agent state.
- Plain list and cached UI reads never contact Docker, including after daemon
  restart. Explicit `list --sync` discovers new pods with an empty database and
  disconnected host, honors `--host`, and refreshes a previously warmed host.
  Failed discovery never creates, deletes, or forgets a pod; failed Git sync
  preserves imported inventory. Listing does not enroll pods in commit sync.
- Unknown-pod creation makes no existence lookup. A recognized name conflict
  imports the existing pod and returns an error; the next command reconnects
  without another creation attempt. Invalid local creation config can be
  bypassed by explicit inventory sync. Unrelated creation errors do not import
  or modify arbitrary containers. Creation confirmation no longer lists pods.
- A and B attach simultaneously, keep distinct tunnels, and synchronize refs to
  the intended checkout. Primary loss and explicit transfer have the specified
  Git/SSH behavior. Reconnecting an old session cannot unregister its replacement.
- Duplicate hostnames and hostname changes do not affect identity. Secondary
  credentials cannot fetch heads or download LFS objects. `git fetch host main`
  keeps selecting the creator until explicit takeover. Takeover removes stale
  host aliases, including branch to directory transitions. Old fetch completion
  cannot overwrite the current aliases. An old owner reconnect cannot reclaim
  ownership. Test delivery, deletion catch-up, LFS, submodules, and worktrees.
- Two creators collide safely; incomplete metadata is never adopted as ready;
  a stale delete cannot remove a newly recreated instance. Exercise both plain
  containers and Compose anchors, including failed cleanup.
- Instrument executor/transport calls after readiness: repeated enter, exec,
  cp, Claude, and Codex prepared paths issue no discovery/inspect/metadata/probe
  calls beyond their current work. Count creation calls too, to prove that
  successful creation adds no existence preflight. Test RPC/exchange counts,
  not just timings.

Run tests through `cargo pipeline`: the prescribed smoke filters first, then
feature filters, then the full pipeline for binary changes. Repeat new
integration cases with `--retries 0` and report counts and durations.
