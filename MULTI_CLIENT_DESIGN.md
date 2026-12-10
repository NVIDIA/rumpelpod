# Pods across client checkouts

A pod is identified by `repoName` from `.rumpelpod.json` (or the checkout
basename), its pod name, and its selected container engine. Names compare
exactly. Independent checkouts with that namespace address the same workspace
and agent sessions. Use separate namespaces for unrelated repositories.

## Creation and discovery

`list` waits for inventory when it opens a Docker or Podman host connection.
Connecting or reconnecting enumerates all managed containers on that host.
The daemon shares this inventory across checkouts, including an empty result.
On an established connection, `list` serves cached bindings and requests a
background refresh with a per-host cooldown. Each checkout only validates and
imports candidates in its repository namespace. A checkout first using a warm
host can immediately see matching containers as `discovered` while their
bindings are validated. Named operations use validated bindings. Explicit `list --sync`
waits for fresh inventory, revalidates bindings, and refreshes connected Git
delivery routes. Offline lookups use local bindings.

Creation uses the engine's name constraint. A name collision imports the
existing pod and reports an error asking the user to retry the connection.
It does not authorize deleting the existing pod. Other creation errors remain
errors; missing or invalid metadata is never adopted as a ready workspace.

For Compose, the workspace container itself has the ordinary pod name and holds
the discovery labels and manifest. Each attempt has a distinct project and
creation identity. Cleanup targets that attempt's resources, including any
sidecars created before a collision. There is no reservation container.

The manifest records creation configuration, workspace/user, captured local
values, creator identity, credentials, and setup completion. Fork restoration
finishes before the new workspace is published as ready. Another client's
settings do not replace the saved settings or agent credentials.

Stop and delete target the saved container identity. Recovery after setup
failure uses the creation identity, never a reused pod name. A failed creation
can be deleted and retried without changing a different established instance.
Deletion keeps its original binding in `deleting` until backend removal, ref
cleanup, and database removal succeed. Each request makes one bounded backend
attempt; failures leave a retryable record, even after the backend is gone.
Discovery cannot adopt a replacement into that record. Internal ref cleanup
bypasses Git hooks and propagates submodule-discovery errors. The deletion
warning uses cached primary-branch state as a best-effort check; deletion does
not refresh branches. Explicit `--forget` cancels pending creation cleanup and
drops local tracking, reporting any ref cleanup failures and warning that it
did not remove remote resources. Automatic discovery skips the forgotten
instance. Explicit sync can import it again.

Named volumes and local bind mounts retain their explicitly configured sharing.
Uploaded remote bind copies use private container volumes; recreation uploads
a fresh copy of the local source.

## Checkout and ref ownership

Each checkout has a persistent identity and generation clock in its private Git
directory. Each common Git store has a persistent identity. Linked worktrees
therefore have distinct clients but share one destination ref store.

Bindings do not move automatically. Moving a checkout or replacing its Git
directory rejects its old credentials. Restore the original checkout/path, or
explicitly forget its local bindings before attaching an independent client.
The 0.16 database upgrades transactionally, retaining pod IDs, tokens, flags,
ports, and timestamps. An explicit protocol marker keeps existing pods on their
original runtime and path-based identity. Host adapters verify creation labels,
pin backend identity, and initialize only absent ref ownership. Legacy Git
fetches receive a virtual host-head alias without modifying repository refs.
New pods use the current protocol; unknown schemas fail without mutation.
Legacy fork is rejected because its source image contains the old runtime.

The common Git store records the instance owning each pod's ref namespace.
Discovery and creation capture that record before contacting the engine and
compare it when claiming ownership. A stale snapshot fails rather than taking
refs back from a replacement. A backend retains a shared ownership guard through
Git and its hooks; ownership changes and cleanup use a nonblocking exclusive
guard. Contention reports an error instead of waiting for an admitted backend.

Independent superprojects must not manually share submodule ref stores. Normal
submodule clones, including clones sharing only object storage, are supported.

## Git source and delivery

The creating checkout remains the primary Git source for the pod's lifetime.
`host` exposes that checkout's branches; `rumpelpod` exposes its view of pod
branches. Secondary checkouts receive pod branches without exporting their own
branches. Forks use their creating checkout as their own primary.

Registration publishes one complete client record under a short nonblocking
local guard. That guard covers no subprocess or network operation. Concurrent
publication can fail and be retried. Convenience Git remotes are updated locally;
automatic delivery does not use their mutable configuration.

Delivery reads a complete registration snapshot and supplies its URL,
credentials, and store identity through command-scoped Git configuration. Git
and LFS use that same captured route. A store-specific acknowledgment namespace
prevents a replaced submodule from inheriting evidence that it has old payloads.
The host checks the destination identity before accepting delivery.

A nonblocking destination guard orders delivery snapshots through linked
worktrees sharing refs. Overlapping deliveries to that store report busy; a
subsequent explicit sync or reconnect republishes current tips. Different stores
receive independently. Snapshot refs keep branch tips fixed through LFS and Git
transfer. Local branches and working files in recipients are never replaced.

Delivery credentials permit only receive-pack, LFS uploads, and the client's
SSH agent. Mandatory receive checks run before user hooks and restrict writes
to the requesting pod's ref namespace. LFS uploads become visible atomically.

Failed delivery reports an error but does not undo the pod commit. A successful
commit does not prove every checkout received it. Reconnect or `list --sync`
repairs missing deliveries. Initialize a missing local submodule, then sync to
publish its destination identity. Ordinary commands do not refresh capabilities.

## SSH and lifecycle limits

SSH forwarding is independent of Git ownership. New connections prefer the
primary's agent when it has keys, then try other connected clients. Each
connection stays on its selected route until it closes; signing requests are
not replayed against a different agent.

Secondary clients can use existing workspaces and saved agent state while the
primary is offline. Git operations that need the primary's branches still need
that source. Explicit stop, delete, and recreate affect everyone using the pod.

Recreation remains best-effort and does not provide a durable recovery
checkpoint. Concurrent edits and failures after deletion can lose work. Its
recovery semantics require a separate redesign; this patch does not claim to
solve them.
