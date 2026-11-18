# Pod compatibility and upgrades

Status: proposed design. No runtime behavior is changed by this document.

Use bounded protocol compatibility for ordinary connections, explicit updates
for shared pod state, and recreation for changes to the container environment.
A client connecting to a pod must not implicitly upgrade it, reinterpret its
creation configuration, or replace another client's credentials.

The initial implementation should establish these contracts and make failures
actionable. Safe recreation comes next. Updating the runtime inside an existing
container is an optional later optimization, not a prerequisite for version
compatibility. Downtime is acceptable; losing work or allowing two versions to
mutate shared state concurrently is not.

## Existing behavior and adjacent work

At `dbeba493`, [pod/types.rs](rumpelpod/src/pod/types.rs) explicitly assumes the
host and container run the same binary. The pod HTTP routes are unversioned,
and readiness comes from `/events`, without application protocol negotiation.
[prepared_image.rs](rumpelpod/src/prepared_image.rs) includes the rumpel build
identity and provisioning schema in its cache key. That invalidates prepared
images for future containers; it does not update running pods.

[daemon.rs](rumpelpod/src/daemon.rs) reconnects Compose pods using saved
configuration but can read current configuration for other existing pods.
Meanwhile, the server resolves its environment from baked configuration.
Recreation snapshots selected state, deletes the old container, then creates
and restores the replacement. Some paths skip snapshotting when the old server
cannot be reached. This cannot be the recovery guarantee for upgrades.

The adjacent `rumpelpod/multi-client` branch at `87464fa6` already introduces
pod manifests, discovery labels, checkout identities, client registration
generations, and a specific adapter for 0.16 pods. Its
`MULTI_CLIENT_DESIGN.md` explicitly calls recreation best-effort. Build on its
identity and manifest model, and replace open-ended legacy handling with the
bounded policy below. These branch references describe inspected snapshots,
not features assumed to be merged here.

## Separate the contracts

One release number cannot describe all the relevant compatibility boundaries.
Keep the following internal versions separate, but expose one connection
decision and one update plan to users.

| Contract | Rule |
| --- | --- |
| Local CLI and daemon | Require the same build identity, including development builds. A tiny handshake precedes normal RPC decoding. Mismatch gives a hard error naming both builds and the daemon restart action. |
| Daemon and pod API | Negotiate an explicit protocol epoch and required capabilities. Release numbers are diagnostic only. |
| Pod calling host services | Negotiate callback capabilities per registered client, including Git delivery extensions and SSH relay. A working forward API does not prove reverse compatibility. |
| Pod metadata and managed runtime layout | Explicit schema/layout versions with declared readers and migration paths. Only the owning pod management code writes them. |
| Configuration | A versioned, resolved specification and monotonically increasing revision. Different contents are drift, not necessarily a protocol mismatch. |
| Agent installations | Record and probe the actual executable and required behavior independently of rumpel's version. |
| Local SQLite database | Keep local transactional migrations. An unsupported newer schema must fail before writes. Local migration does not authorize changes to a pod. |

Prepared-image cache versions remain an implementation detail. Changing a cache
key must not become a reason to reject an otherwise compatible pod.

## A month of overlap after supersession

Define an epoch as a wire and behavior contract, not a release. Many rumpel
releases should share an epoch. Keep supporting an API epoch for one month
following the first release of its successor. Measure from when it became
superseded, not when it was introduced or last used. For example, if epoch 4
first ships on November 18, retain epoch 3 until December 18. An epoch that
has not been superseded does not expire.

This is a coding and review rule, not an enforced deadline. Record the
supersession date and successor release alongside the protocol documentation;
maintainers consult that record when changing adapters. After a month has
passed, remove the superseded adapter and its compatibility fixtures in a
normal code change. Later patch releases of the old epoch do not restart the
month. There is no CI age gate, runtime clock check, or automatic shutdown:
an installed binary continues to advertise and serve the APIs it implements.
Negotiation still enforces the actual supported API sets.

There is no fixed cap of two epochs. If several API changes ship within one
month, retain all epochs still inside their overlap periods. Both clients and
servers follow this rule, including rumpel's callback APIs. Keep breaking
changes infrequent so this overlap usually stays small. Illustrative supported
sets, depending on release and retirement dates:

| Client support | Server support | Outcome |
| --- | --- | --- |
| 4, 3, 2 | 2, 1 | Use 2; several recent changes can require more than two epochs. |
| 4, 3 | 3, 2 | Use 3; a new client can use an older pod. |
| 3, 2 | 4, 3 | Use 3; an older client can use a newer pod. |
| 4, 3 | 2, 1 | Stop before normal RPCs; update or recover/recreate the pod. |
| 2, 1 | 4, 3 | Stop before normal RPCs; update the client. Never downgrade the pod automatically. |

Introduce a small authenticated `/compat` handshake with a stable envelope.
It reports the pod instance identity, server build, supported epochs,
capabilities, runtime generation, configuration revision, and readiness or
maintenance status. This must work before normal setup is ready. It must not
install agents, register clients, run lifecycle scripts, or otherwise mutate
the workspace. Unknown envelope versions produce a readable incompatibility
error. A missing endpoint is a legacy candidate, not permission to try current
mutating endpoints.

Choose the highest common epoch, then use `/api/vN/...` consistently for HTTP,
SSE and WebSocket contracts. Every request identifies the pod instance and
negotiated session/generation so a cached route cannot address a replacement.
New connections negotiate again after restart. Existing streams retain their
contract until they close; switching an epoch midstream is forbidden.

Within an epoch, optional fields may be added only when omission has a defined
meaning that preserves existing behavior. Use capabilities for optional
operations, such as a particular agent transport, rather than checking release
numbers. An old client must not erase fields it does not know: expose scoped
operations, not a writable copy of the entire manifest. Changes to existing
semantics, required fields, or closed enum variants require a new epoch or an
explicitly negotiated extension. Unknown required values fail; do not silently
choose a default. Event encoding must also respect the negotiated epoch.

Keep protocol adapters at the boundary, converting to one current internal
model. Do not maintain separate business logic for each version. If a newer
pod feature cannot be represented under the old contract, reject the affected
operation with `unsupported_capability`; do not pretend the feature is absent
or misrepresent state. Supporting an epoch does not grant every client every
new operation.

Client registration records callback support as well as identity and route
generation. Pod-to-host requests use that client's negotiated callback
contract, even while another client uses a newer one. If required primary Git
source access is incompatible, report that dependency explicitly. Optional
delivery to another client can fail independently without undoing a pod
commit. Do not invent versioning for standard Git or SSH messages; version
rumpel's registration, authentication, routing and extension contracts.

## Pod state has a shared owner

The pod's durable manifest is authoritative for its applied configuration and
runtime. Host databases cache bindings and keep genuinely local state; one
machine's database is not the authority for a pod used by several machines.
Labels locate and identify the container. They are not a mutable replacement
for the manifest and must not contain credentials.

Selection records have a narrower role: the backend maintenance record selects
the current container instance, and that instance's activation record selects
its runtime/state generation. The selected manifest describes that generation's
contents. A cached or inactive manifest cannot override either selection.

Extend the multi-client manifest model to record:

- Logical pod identity, immutable container instance identity, and creator.
- Manifest schema, runtime layout, active runtime generation and build digest.
- Original configuration sources and the resolved applied specification,
  including image digests, relevant build inputs, Compose services, mounts,
  users, captured substitutions and provisioning choices.
- Configuration revision and field provenance: container, pod, client or
  session scope. Retain the resolver/schema version so a new default does not
  silently reinterpret an old specification.
- Managed component inventory, agent ownership, completed lifecycle steps,
  and any pending maintenance operation and recovery checkpoint.

Store secrets separately with appropriate access permissions. Public status,
labels and diffs contain names or redacted changes, not captured secret values
or publicly comparable hashes of low-entropy secrets. Preserve secret material
needed for recovery in protected storage; a redacted manifest is not itself a
complete backup.

Schema support is independent of API support. Old clients consume a view from
the running server; they do not need to understand its current disk layout.
The immutable discovery envelope must remain readable across the supported
window. An older tool that cannot parse a newer manifest can identify the
instance and report incompatibility, but must not rewrite it or start its own
older server on that state.

An absent field is not evidence that setup never happened. Distinguish known
legacy, incomplete creation, damaged metadata, unsupported future schema and
an unmanaged container. For a known legacy format, an explicit importer can
verify the instance against its original record and construct only facts it
can establish. Unknown provenance stays unknown. Missing or corrupt metadata
does not authorize adopting current defaults, rerunning setup, or deleting the
container. Offer backend inspection/export and explicit recovery instead.

## Configuration changes are explicit

Connecting uses the applied pod specification. A local checkout can propose a
new desired specification, but merely reading its `devcontainer.json` or
`.rumpelpod.json` does not apply it to the shared pod. In particular, client B
must not overwrite values captured when client A created it.

Compare normalized, resolved specifications, not only file timestamps or raw
JSON hashes. Include referenced Dockerfiles, Compose configuration, env files,
build context inputs and resolved substitutions where they affect behavior.
Formatting-only edits are not drift. Record resolved image digests; checking
whether a mutable image tag has moved is an explicit refresh operation, not a
network check on every attach. An unavailable original input means the plan
is incomplete, not that the input is empty.

A proposed `rumpel reconcile POD --plan` reports the source checkout, current
revision, changed fields, affected clients/sessions, and required action.
Applying the plan checks that its inputs and the pod revision still match.
Conflicts require a new plan. Do not merge two clients' desired configurations
automatically. Unknown settings that could affect rumpel behavior fail planning;
unrelated extension metadata can remain opaque and preserved.

For changes confined to managed configuration, stage an immutable resolved
revision and its managed files, then atomically publish the active revision
under the server's update/launch guard. Each process launch captures one whole
revision; a crash cannot combine the new environment with old managed hooks.
Existing sessions keep their captured revision. Stage failures leave the old
revision active. Persist publication before admitting launches with the new
revision. Client-local effects such as binding ports reconcile independently
and report their own applied status; a committed pod revision does not imply
every disconnected client's listeners have changed. Changes that cannot fit
this publication model need a journaled maintenance operation or recreation.
Managed hooks invoked later by a session must also resolve to its pinned
revision, which remains retained while in use. An integration with a globally
shared hook/configuration path instead requires stopping affected sessions
before publication; changing a file behind them is not a session-safe update.

Full build-input resolution belongs to explicit planning. Ordinary attachment
can use cached fingerprints and report detected source drift or an unchecked
state; it must not rebuild or hash an entire workspace on every connection.
Requiring the current configuration explicitly opts into full validation.

| Change | Proposed behavior |
| --- | --- |
| Image, Dockerfile, Features, build arguments, container environment, engine run options, mounts, container user/UID, workspace layout, Compose services | Recreate. This includes adding, changing and removing `containerEnv` variables and env-file entries. |
| `remoteEnv`, shell probing, managed prompt or hook configuration | Explicit pod configuration revision; affects newly launched managed processes. Existing shells and agents retain their original process environment. Restart affected sessions explicitly when required. |
| `remoteUser` | Initially recreate, because permissions and runtime ownership need coordinated handling even though the Dev Container property itself is narrower. |
| Local port bindings and display behavior | Reconcile each client's own listeners against the applied forwarding intent. Removal closes the owned listener; unrelated/manual forwards retain their separate ownership. Container-published ports require recreation. |
| SSH keys, local agent socket and connection routes | Refresh that client's forwarding registration. Do not replace a global agent or another client's credentials. Shared forwarding policy changes require an explicit pod revision. |
| Host selection, repository namespace or primary Git source | An explicit move/rebind operation, initially unsupported where preservation cannot be guaranteed. A changed local setting does not retarget an existing pod. |
| Host-only preferences, such as local merge behavior | Use that client's current settings. Any resulting pod-owned hook or metadata change still requires the shared-state rules. |
| Lifecycle command definitions | Creation commands require recreation to take effect. Updated start/attach commands apply to their next explicit lifecycle event after reconciliation. No script runs merely because a diff was detected. |

The environment distinction follows the [Dev Container specification](https://raw.githubusercontent.com/devcontainers/spec/main/docs/specs/devcontainerjson-reference.md):
`containerEnv` belongs to the container and requires rebuilding to change;
`remoteEnv` affects the supporting tool and its subprocesses. Rumpel's proposed
policy treats its shared managed sessions as using the applied pod environment.
Per-command overrides remain session-scoped and never replace that shared
environment.

Recompute a new process environment from its base layers, rather than patching
the previous merged map. Removing a `remoteEnv` key removes that override; a
value inherited from the image or shell can then become visible. An explicit
unset, if supported, must have a separate meaning. Removing a `containerEnv`
override likewise exposes any image default in the recreated container.
Do not claim that removing an override guarantees absence of the variable.

Captured `${localEnv:...}` values change only when an explicit plan adopts new
values from its identified source. Session environment, credentials and agent
installation selection must not depend on which machine attached most recently.

Lifecycle scripts are arbitrary programs, so they cannot generally be made
transactional or exactly-once across crashes. Journal pending/running/succeeded/
failed states tied to the container instance, event and command digest. An
interrupted script has an unknown outcome and requires explicit recovery;
never rerun it as an incidental migration. Restarting rumpel's server alone
is not a new container start and must not replay creation or start scripts.

## Agent and SSH installations

Inventory each agent as managed by rumpel, supplied by the image, or supplied
by the user. Record its resolved executable, observed version, and the launch
or transport capabilities the integration actually requires. Validate under
the intended user and environment. Presence on `PATH` or a matching version
string alone is insufficient.

Use an explicit configured path first, then a recorded managed installation,
then an inspected image/user installation. Conflicting or unusable candidates
produce an actionable error. Rumpel may replace only artifacts it owns; user
and image installations require an explicit choice to use another managed
installation or rebuild. Keep agent credentials and conversation state separate
from executable installation. Agent upgrades can themselves change state
formats, so a rumpel runtime rollback does not imply an agent downgrade is safe.

The client's locally installed Codex/Claude can seed a creation plan, but a
later attachment must not synchronize its version into the pod. In particular,
the Codex frontend/app-server protocol is a separate compatibility boundary:
check or pin the supported frontend/server pair. Rumpel API negotiation does
not make an opaque proxied third-party protocol compatible. Disable only the
affected agent operation when possible; ordinary shell/file access can remain
available.

Use a stable pod-local SSH relay with explicit client routes. Preserve the
multi-client branch's documented shared-pod selection policy unless explicitly
changed: prefer the primary client's eligible agent, then another eligible
registered client. Scope client-specific sessions to their selected route when
requested. Never replay a signing request against another agent. Each route
has a generation and liveness/expiry rule; forwarding removal revokes that
route and closes its active relay streams, so a stale registration cannot keep
using it. Key additions/removals are reflected by the selected host agent.
They require no container migration. Disabling forwarding cannot revoke access
already granted to a remote service through an established SSH session.

If an old container lacks the relay or necessary permissions, plan a supported
managed runtime update or recreation. Do not report forwarding as enabled
because configuration alone says it should exist.

## Serialize shared changes across clients

All maintenance operations carry an operation ID, expected instance, expected
runtime/configuration generation and immutable plan digest. Repeating the same
operation ID with the same plan returns its durable status; reusing it with
different inputs fails. Connection loss is not evidence that an operation
failed. A caller first queries its status instead of blindly repeating it.

Normal pod-owned updates are serialized by the server. Upgrade, recreate,
delete and recovery additionally require a guard that survives server restart
and container replacement. A host daemon mutex or a lock inside a container
that will be deleted is insufficient.

Keep a small maintenance record on the execution backend, keyed by logical
pod identity. It identifies the current instance, operation owner and monotonic
generation. The backend adapter must provide exclusive ownership and durable
publication. A backend-local locked record is suitable where available;
Kubernetes can use a durable API object with conditional resource-version
updates. If an engine-only backend needs a uniquely named reservation object,
retain it independently of either workload container. Do not delete and
recreate the guard during cutover.

Initially use conservative recovery: retain an interrupted operation and do
not steal it just because a timeout elapsed. Recovery must establish that the
previous executor cannot continue, stop/fence its managed processes, and then
advance the generation. Reject backend implementations that cannot enforce
this. A future renewable lease requires enforcement of its generation at every
mutation boundary; a timestamp by itself is not mutual exclusion. Direct
engine actions target immutable instance IDs, and a detached maintenance
worker must retain the guard until those actions finish.

Admission to managed sessions and mutations closes during maintenance. Already
admitted operations must finish or be explicitly stopped before state is copied.
Clients receive a maintenance error/event, not a retry loop that starts another
server. Registered clients are notified when an upgrade removes their supported
epoch. Reject such an upgrade by default if a known registration would be
excluded; an explicit plan can accept that consequence. Offline and unknown
old clients cannot be guaranteed compatibility indefinitely.

This coordination protects cooperating rumpel clients. Someone with independent
container-engine access can bypass it. Arbitrary user processes are also not
silenced by an HTTP maintenance flag; recreation must stop or otherwise quiesce
the actual writers before taking its checkpoint.

## Runtime replacement with a recoverable commit point

Do not overwrite the executing binary or update several managed files in place.
For pods created with a supported runtime layout, a later in-place updater can
install immutable bundles containing rumpel and its matching helpers/hooks.
Agent executables are independently managed. A small launcher owns activation;
it lives outside the replaceable server and does not rerun lifecycle setup.
Changing this launcher's own unsupported layout requires recreation.

An update is permitted only along a declared migration edge whose source layout
is understood. Initially support the current and immediately previous layout;
otherwise recover/recreate or use an explicit intermediate release. Keep at most
the active bundle and one rollback bundle after completed-operation cleanup.
Do not infer migrations by comparing semantic version numbers.

1. Acquire maintenance ownership and persist the plan. Stage the verified
   target bundle for the pod's architecture and check required privileges,
   writable storage, disk space, configuration and agent dependencies.
2. Close admission, drain work and stop affected sessions. The current server
   owns PTYs and agent-related state in memory, so uninterrupted live-session
   upgrade is not promised. Busy pods fail unless session termination is part
   of the explicit plan. Stop the old server and confirm it is gone.
3. Copy the rumpel-owned mutable state to a new generation. Migrate only that
   copy. For SQLite, use a consistent backup with writers stopped, including
   WAL considerations; copying only a live database file is not sufficient.
   Do not migrate the workspace, agent home or external databases in this step.
4. Start the candidate privately against the new state with user operations,
   callbacks and lifecycle scripts disabled. Check its handshake and state
   readers. Failure leaves the old bundle/state intact and restarts it.
5. Atomically publish a single active-generation record naming both the bundle
   and its state directory. Stage on the same filesystem, sync the completed
   data, replace the record atomically and sync its parent directory. The
   launcher and server consult this record before admitting public work.
6. Persist that the committed generation may have accepted work before opening
   its admission gate, then publish its endpoint and release maintenance.
   Local databases refresh afterward; they are not part of a distributed
   transaction with the pod.

Crash recovery reads the journal and active record. Before publication it
resumes or abandons the candidate and uses the old generation. After publication
it starts the committed generation, including when endpoint publication or the
client response was lost. Keep endpoint information tagged with generation;
a stale port file must never be sufficient to admit a client.

The atomic guarantee covers selection of a consistent runtime/state pair, not
continuous service or arbitrary filesystem effects. Before new user work is
admitted, rollback can select the untouched old generation. After new writes,
automatic rollback is forbidden: restoring old metadata could discard accepted
changes. Recovery then uses the committed generation or an explicit export and
restore. After a crash, the durable admission marker conservatively forbids
automatic rollback even if no write is known to have happened. Retaining an
old binary alone does not make rollback safe.

## Recreation preserves a recovery path

Use recreation for container-level changes, unmanaged legacy layouts and runtime
migrations outside the support window. It needs its own durable workflow before
being recommended as the normal upgrade path.

Build and validate the replacement image before interrupting the old pod.
Then acquire the shared maintenance guard, close admission, quiesce writers and
take a durable checkpoint outside the container being replaced. Verify that it
can be read before proceeding. Failure to contact the old pod must abort state
preservation, not silently continue with an empty snapshot. When the API is
incompatible, use an explicitly supported backend export path or report that
manual recovery is required.

The checkpoint includes Git refs and objects, index and working tree including
untracked/ignored files, submodule state, agent configuration/session files,
pod manifest and protected credentials, and all declared writable data volumes.
Preserve permissions and relevant filesystem metadata. Inventory data in the
container writable layer and classify it as preserved or explicitly excluded;
do not treat a Git patch as a complete backup. Bind mounts and externally
shared volumes require their own preservation/quiescence policy. A plan must
identify what cannot be recovered and refuse a preservation promise it cannot
meet. Stopping only the agent container is insufficient for a sidecar database.

Create a candidate under a distinct physical identity where the backend permits,
restore into private writable storage, run the planned setup, and verify it
before publishing it as the logical pod's current instance. Keep the old
container stopped and retained until explicit cleanup. If resource conflicts
prevent retaining it, require a verified independent checkpoint before removal
and keep the operation recoverable from that checkpoint.

Restoration imports user data into the target's newly constructed state; it
must not install the old manifest over the candidate's manifest. The candidate
gets a new instance identity, target runtime/layout and resolved configuration.
Its configuration revision advances the logical pod's revision. Preserve agent
credentials as user state, but issue new instance-bound API credentials and
require clients to register again. Do not restore old endpoints, registration
generations or lifecycle completion flags as current. New creation scripts
follow the new instance's lifecycle and are listed in the plan. Import any
needed old managed metadata only through a declared, bounded format adapter;
otherwise require explicit export/manual recovery. Retain the original manifest
and secrets in the protected checkpoint for recovery of the old instance.

Discovery follows the maintenance record's current-instance selection; both
containers existing must not create two writable owners. Update that selection
under the guard, then reconnect clients with the new instance identity. Old
bindings cannot mutate the replacement. No requirement exists to atomically
rename an entire Compose project or update every client's SQLite database.
This extends the adjacent branch's name-based discovery with an authoritative
selection during replacement.

Two generations must never concurrently write the same volume. Candidate setup
must use copied/snapshotted storage, or proceed with a stated recovery limit for
shared external resources. Arbitrary lifecycle scripts can affect external
services and cannot be rolled back by retaining a container. Once the candidate
accepts new work, restoring the old pod is a data recovery operation, not a
transparent undo. Interrupted recreation remains visible as maintenance with
a resume/abort/recover action and retained artifacts; cleanup is a separate
idempotent step.

## User experience and failure classes

Proposed command names below describe intent, not an implemented CLI:

| Operation | Behavior |
| --- | --- |
| `enter` / ordinary agent command | Negotiate, check the requested capability, and use the applied configuration. Report drift without changing shared state. A local `--require-current-config` policy can fail instead. |
| `inspect` / `doctor` | Show client/server builds, chosen epoch, instance, schema/layout, agent inventory, configuration drift and any interrupted maintenance. Redact secrets. |
| `reconcile --plan` / `reconcile --apply PLAN` | Classify configuration differences and apply only the reviewed revision and inputs. Escalate container-level changes to recreation. |
| `upgrade --plan` / `upgrade --apply PLAN` | Choose a runtime target and supported migration path; list affected sessions and excluded clients. Never run on attach. Initially may offer recreation only. |
| `recreate` | Execute the checkpointed replacement workflow with a specific configuration and runtime target. |
| `recover` / `export` | Resume a recorded operation or preserve state without requiring the current normal pod API. Supported formats/backends are explicit. |

Separate `protocol_incompatible`, `unsupported_layout`, `metadata_missing`,
`metadata_invalid`, `config_drift`, `unsupported_capability`, `revision_conflict`,
`maintenance_busy`, `recovery_required`, authentication errors and transient
transport failures. Only appropriate transport errors get reconnect retries.
Never interpret a decode failure or version mismatch as a dead server that
should be restarted with whatever executable the client happens to have.

Diagnostics name both supported protocol sets, the affected pod, and a concrete
remedy. An old client facing a newer pod is told to upgrade locally. A newer
client facing an ancient pod is offered a known recovery/recreation path, not
an implicit downgrade or an unbounded chain of automatic migrations.

## Delivery sequence and maintenance budget

1. Add the local exact-build handshake, pod compatibility envelope, structured
   errors and API epoch 1. Make reconnect use the applied configuration. Keep
   the adjacent branch's known 0.16 adapter only as an explicitly named
   transitional exception; do not label every missing handshake as 0.16.
2. Establish the authoritative manifest, component inventory and revision-based
   reconciliation plans. Negotiate callbacks and define multi-client ownership
   before allowing cross-machine configuration writes.
3. Implement backend maintenance guards and checkpointed recreation. Fail closed
   on backends without these guarantees. This is the first general upgrade
   mechanism; no hot-upgrade supervisor is needed yet.
4. Add immutable runtime bundles and activation only if avoiding recreation
   justifies the extra machinery. Limit in-place updates to rumpel-owned state.
5. Introduce epoch 2 only for an actual breaking contract change, with epoch 1
   adapters and tests. Record when epoch 1 is superseded and retain its support
   for one month. Apply the same rule to the transitional 0.16 path, recording
   the release that superseded it. Retired normal APIs need not survive merely
   to provide export; retain a small documented recovery format where feasible.

Retain API epochs according to the one-month supersession rule, with no fixed
count limit. Separately, keep one previous runtime layout migration and one
rollback bundle. Versioned wire types live in isolated modules; maintainers
remove their adapters and fixtures together after the overlap period.
Compatibility tests use the oldest supported and newest binaries for each
retained epoch, in both directions, rather than every historical release pair.
These tests check behavior, not calendar deadlines. A new optional operation
gets capability tests, not a new permanent release-specific branch.

The runtime layout declares a supported tuple of manifest and resolved-config
formats. Its migration budget includes those formats; separate schema numbers
do not authorize an arbitrary combination or an independent unbounded migration
history. A stored applied specification stays in its recorded semantics until
an explicit reconciliation adopts a newly resolved specification.

Integration coverage should include concurrent clients, stale revisions,
upgrade versus delete, lost responses, restart at every maintenance transition,
unknown/missing metadata, incompatible callbacks, changed agent installations,
and both added and removed environment variables. Verify that old clients
cannot erase newer settings and that attach has no shared provisioning effects.
Fault tests must establish that exactly one generation can admit mutations and
that accepted work is never discarded by automatic rollback. Recreate tests
must include dirty, untracked, ignored and submodule files, credentials, volumes
and unavailable snapshot sources across supported backends. Run implementation
tests through `cargo pipeline` and exercise new integration cases repeatedly
with retries disabled, as required by this repository.
