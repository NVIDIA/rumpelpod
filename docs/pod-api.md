# Pod API compatibility

The local CLI sends its build ID in the `X-Rumpel-Build` header on each daemon request.
The daemon checks the header before dispatch and requires its own build ID.
Daemons released before this check ignore the header.
The pod server can run a different release.
When the daemon opens a pod connection, it selects the highest API both sides support
for that pod's creation protocol.

## Negotiation

The daemon sends `GET /compat` with the pod bearer token.
Discovery is available before workspace setup completes.
The response contains `build` for diagnostics and `apis`, an explicit list of supported integers.
If there is no common API, the error shows the pod's full `rumpel --version` string so the user can match it on the host.
If the response omits `build`, the error suggests v0.16.0.
If discovery returns HTTP 404, the daemon uses the unversioned routes.
The supported unversioned contract is v0.16.0.
Earlier releases use those routes on a best-effort basis. The pre-discovery
multiclient preview also served its routes there. Its saved creation protocol
identifies the multiclient contract.
The pod proxy stores the selected base URL for exec, file transfers, event streams, and WebSockets.

API 2 adds checkout registration (`POST /api/v2/clients`) and creation completion
(`POST /api/v2/creation/complete`). Its `POST /api/v2/git/push` accepts the requesting
checkout's capabilities so a sync delivers to the intended Git store. APIs 0 and 1
retain the single-client gateway refresh and bodyless Git push used by earlier hosts.
A current server running in a single-client pod advertises `[1, 0]`. A current
server in a multiclient pod advertises `[2]` so an older host cannot accidentally
apply single-client operations to a shared checkout.

The tunnel starts before the pod HTTP server. A 0.16 host invokes `tunnel-server`
without a client argument. A multiclient host supplies the checkout identity and route
with `--client`. The saved pod binding determines how to start that tunnel. The daemon
negotiates HTTP routes once it can reach the pod server.

## Release policy

Keep supporting each released API for one month after its successor first ships.
Record the successor release and its date below.
Once the month has passed, maintainers can remove the old adapter and its fixtures.
Installed binaries use their compiled list throughout their lifetime.

API numbers can have gaps.
For example, if one release ships API 3 and the next ships API 5, that next release supports 5 and 3 during the overlap.
API 4 can be skipped if it existed only on main.
When reviewing a change to a released contract, check its streaming requests, WebSockets, and any callbacks as well as its request and response bodies.

| API | Routes | First released successor and date |
| --- | --- | --- |
| 0 | Unversioned routes as shipped in v0.16.0 | API 1 in v0.17.0 on 2026-12-10 |
| 1 | `/api/v1` (single-client) | API 2 in v0.17.0 on 2026-12-10 |
| 2 | `/api/v2` (multiclient) | None |

## Integration tests

The [release fixture list](../tests/fixtures/compatibility/releases) pins each archive by tag and SHA-256.
Run `cargo test --no-run` to compile the tests and fetch missing fixtures into `target/compatibility/releases/<tag>/<sha256>/`.
The devcontainer image runs this command for its `RUMPELPOD_REF` checkout.
Subsequent test builds reuse the verified binaries, including across build profiles.
Missing pinned archives fail preparation.
Tag-specific downloads remain available when GitHub's Latest selection changes.

Numeric entries exercise both directions, pairing the current host with the released pod server and the released host with the current pod server.
Each host uses a matching CLI and daemon.
Run these tests with `cargo pipeline --retries 0 compatibility::`.
Named legacy fixtures cover the following operations from a current host.

| Release | Operation | Pipeline filter |
| --- | --- | --- |
| v0.13.0 | Legacy exec fallback | `exec_supports_pod_created_before_host_upgrade` |
| v0.12.0 | Manual Codex app-server | `codex_host_supports_previous_pod_daemon` |

## Upgrading rumpel

After installing a new rumpel build, run `rumpel system-install` to restart the installed daemon with the same build as the CLI.
A running pod keeps the executable and agents from its prepared image.
The daemon selects a common pod API when it opens the connection.
If the versions have no API in common, use a compatible host release to access the workspace and save its work.

Reconnecting uses the pod's saved devcontainer configuration and the host environment substitutions captured at creation.
To adopt changed container environment variables, mounts, or images, use `rumpel recreate POD`.
SSH forwarding uses the host's configured agent and keys.
Recreation transfers the worktree patch and supported agent state.
Back up other container-local data before recreating a pod.

Recreation currently needs a compatible source pod to read the worktree and agent state.
Consider recommending `rumpel recreate POD` for older pods once it can recover that state across an API mismatch and preserve it if replacement fails.
