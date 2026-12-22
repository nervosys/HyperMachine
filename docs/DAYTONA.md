# Daytona's API

IronHypervisor serves Daytona's API, both the 0.x protocol and the 2.x
protocol. The official `daytona` SDKs drive IronHypervisor sandboxes without
changes. Point them at the control plane, with an IronHypervisor API key:

```sh
# 0.x SDK (daytona < 1)
export DAYTONA_API_URL=https://CONTROL-PLANE/api
export DAYTONA_API_KEY=<an IronHypervisor API key with the sandboxes scope>
# 2.x SDK
export DAYTONA_V2_API_URL=https://CONTROL-PLANE/api/v2
```

```python
from daytona import Daytona, CreateSandboxFromSnapshotParams

daytona = Daytona()
sandbox = daytona.create(CreateSandboxFromSnapshotParams(snapshot="base"))
print(sandbox.process.exec("uname -a").result)
sandbox.delete()
```

A single node serves the same API at `http://NODE:3980/api` and
`/api/v2`, for a node used alone. There the key is ignored (the SDK insists
on one), and the node's cluster token is the only gate (see
[Who can use it](#who-can-use-it)).

The translation from Daytona to IronHypervisor is in
`crates/ih2-cluster/src/daytona.rs`. The control plane's routes are in
`crates/ih2-cluster/src/control/daytona_api.rs`, and the node's in
`crates/ih2-sandboxd/src/daytona.rs`. The mapping is ported from
[open-daytona](https://github.com/andylizf/open-daytona) (Apache-2.0; see
`THIRD_PARTY_NOTICES.md`). "Daytona" is a trademark of its owner, and
IronHypervisor is not affiliated with it.

## What maps to what

| Daytona | IronHypervisor |
|---|---|
| a snapshot (0.x), or an image that names a template (2.x) | that template |
| a registry image | a template `daytona-<hash>` (the team's own), built once on the nodes with `--guest-kit` |
| a Dockerfile that is only `FROM ref` | the image `ref` (or the template `ref`) |
| a Dockerfile of one or more stages (with optional local `COPY`/`ADD` contexts) | a template `daytona-<hash>` built once from its steps and stages (`FROM ... AS`, `COPY --from`), read as `ih build` reads them (`crates/ih2-dockerfile`); cache identity includes resolved bases, steps and context digests |
| a 0.x build context (`GET /api/object-storage/push-access`, S3 `PUT`, `buildInfo.contextHashes`) | team-scoped tar/tar.gz upload (SHA-256 verified, 64 MiB archive / 256 MiB unpacked / 100k entries, 1 h expiry) |
| a 2.x build context (`POST /api/v2/contexts`, `PUT /api/v2/contexts/{id}`, `context_upload_id`) | team-scoped tar/tar.gz upload bound to the caller's team and referenced from `POST /api/v2/images` |
| a 2.x image (`POST /images`) | its Dockerfile and optional context references, kept per team until a create uses it |
| stop / start | pause / resume (memory and disk kept) |
| `autoStopInterval`, `idle_expiry_seconds` | the idle timeout (a pause, not an end) |
| `network_policy.block_all` | `allow_internet_access: false` |
| labels | the sandbox's metadata |
| `process.exec` | one shell script through the guest agent |
| a session | a series of scripts that keep their shell state in the guest |

A sandbox lives for at most 24 hours, which is IronHypervisor's maximum.
Daytona has no lifetime limit.

## Using the 0.x Python SDK

Creating a sandbox without specifying an image or snapshot selects `base`.
List templates with `GET /api/snapshots` or fetch one by name with
`GET /api/snapshots/{id}`. The sandbox list returns a cursor page for SDK
versions from 0.180.0 onward. Older clients can request a page with
`limit` and pass the returned `nextCursor` as `cursor` on the next call.

Updating labels via `PUT /api/sandbox/{id}/{action}` (`action = labels`)
replaces the entire label set. Send `{"labels": {}}` to clear it. Keys
beginning with `daytona.` are reserved.
The volume API can create, list, look up and delete the same Linux volumes
that E2B uses. Attaching them at sandbox creation is still unsupported.

The toolbox can search filenames, find and replace text, move files and
change permissions. Code execution uses the guest's runtimes. Python needs
`python3`, JavaScript needs `node`, and TypeScript uses `npx ts-node`.

Git operations run inside the guest. Clone, pull and push pass a supplied
username and password to Git through an askpass helper. Guest processes
with sufficient privileges can read the credentials. Use a short-lived
token scoped to one repository and keep credentials out of untrusted guests.

### Python contexts and symbols

`sandbox.code_interpreter.run_code` uses a shared Python process by
default. Use `create_context` to start a separate namespace, pass it as
`context=` on each call, and use `delete_context` when finished. Each
worker runs in the guest and needs Python 3, Unix sockets and fork.
Calls to one context run sequentially. Output and exceptions arrive
after execution. A timeout can terminate the worker and lose its state.
The process backend discards running processes on pause.

For Python projects, the language service handles start, stop, document
open and close, and document and workspace symbol searches. It tokenizes
the current files in the guest to find class and function declarations,
even in partially written files. It does not provide completions or
type analysis.

### Interactive terminals

The 0.x PTY routes start an interactive shell with the guest agent.
The SDK can list, resize, disconnect, reconnect and terminate sessions.
Disconnecting keeps the shell alive. A connection carries UTF-8 input
and receives terminal output with stderr merged into stdout. The agent
buffers a limited amount of output between reads. Use a single reader
per terminal. Session IDs are local to the node and sandbox. With
`lazyStart`, the first connection starts the shell.

## Sessions

Each command in a session is its own shell. The shell saves its state to
`/tmp/.ih-daytona/sessions/<name>/` when the command exits, and the next
command restores it before running. The state is its exported variables
and its working directory, plus its functions under bash. Because the state
lives in the guest, a session survives a pause, a resume on another node,
and a restart of the node daemon.

A session is not one long-lived process. A background job one command
leaves running does not belong to the next command, and a program in the
guest can read or change the saved state. Commands use bash where the guest
has it, otherwise `sh`.

## What the node keeps

The node keeps these in memory: what each command printed, how it ended,
the list of sessions, and the 2.x images. The newest 20,000 command records
are kept across all sandboxes. They are dropped when the sandbox ends or
the daemon restarts. A command's output arrives whole, once the command
ends. It is not streamed while the command runs:

- the 0.x log WebSocket sends one stdout frame and one stderr frame, then
  closes;
- the 2.x `follow` event stream sends `log`, `state` and `eof` together.

### Declarative builds, build contexts and multi-stage Dockerfiles

Both 0.x (`buildInfo.dockerfileContent` + optional `buildInfo.contextHashes`)
and 2.x (`POST /api/v2/images` with optional `context_upload_id` or `context_upload_ids`)
support single-stage and multi-stage Dockerfiles (`FROM ... AS`,
`COPY --from=<stage>`, `FROM <stage>`, and local `COPY`/`ADD`) on standalone
nodes and through the control plane.

- **Build contexts:** 0.x clients request temporary credentials from
  `GET /api/object-storage/push-access`, upload a tar/tar.gz archive to the
  returned S3 endpoint (`PUT /api/object-storage/s3/{bucket}/{*key}` with
  key `{org}/{hash}/context.tar`), and pass `contextHashes` in `buildInfo`.
  2.x clients create a context with `POST /api/v2/contexts` (direct
  tar/tar.gz upload or pending upload URL followed by
  `PUT /api/v2/contexts/{id}`), inspect/delete via `/api/v2/contexts/{id}`,
  and attach `context_upload_id` to `POST /api/v2/images`.
- **Validation and limits:** Uploads are strictly team-scoped and checked
  before unpacking: at most 64 MiB compressed, 256 MiB unpacked, 100,000
  entries, 512 MiB total store capacity, and 1-hour expiry with automatic
  sweep. Escaping paths (`..`), escaping symlinks, hardlinks and special
  devices are rejected (`400`), digest mismatches are rejected (`422`), and
  another team's context ID returns `404`.
- **Multi-stage execution and cache identity:** Unreachable stages are
  pruned, intermediate stages execute sequentially in disposable sandboxes,
  `COPY --from` extracts files from the referenced stage, and temporary
  stage templates are deleted after completion or failure. Cache keys hash
  the team scope, context content digests, stage bases and steps, so
  changing a local file invalidates the cached template even when the
  Dockerfile text is unchanged.
- **0.x build logs and build-only egress:** On a standalone node when the
  request sends `X-Daytona-SDK-Version`, creating a sandbox from `buildInfo`
  returns immediately in `pending_build` state (moving to
  `building_snapshot` while building asynchronously), streams real step
  output over `GET /api/sandbox/{id}/{action}` (`action = build-logs`),
  cleans up partial builds on cancellation or failure, and publishes the
  finished filesystem atomically. Setting `IH2_PROCESS_BUILD_EGRESS` grants
  build-only egress to an explicit allowlist of package hosts (such as
  PyPI or Debian mirrors, blocking host interface and private addresses)
  without enabling internet access for ordinary runtime sandboxes.

## Not supported

These are refused with a clear status:

- Volumes, GPUs, ports and secrets on create: 400.
- `stdin: "open"`, and process kinds other than `exec` and `session`: 501.
- Any route not listed in the ontology: 501, naming the route.

The lifecycle setters (`autostop`, `autoarchive`, `autodelete`,
`autopause`, `ttl`, `PATCH lifecycle-policy`) are accepted and do nothing.
open-daytona treats them the same way. Set the idle timeout at create, and
end a sandbox by deleting it.

## Who can use it

**Through the control plane** every request needs an API key:

- The key goes in `x-api-key`, or in `Authorization: Bearer`, which is how
  the SDKs send it. A signed-in member's session bearer works too.
- The key needs the `sandboxes` scope for sandbox and toolbox routes,
  `templates` for `/api/object-storage/*`, `/api/v2/contexts*`, and
  `/api/v2/images*`, and `volumes` for `/api/volumes*`.
- Registering a 2.x image, or a create that has to build its image, also
  needs the `templates` scope. Without it the create answers 403 before
  anything is built.
- A caller sees only its team's sandboxes. For a key with a principal and
  no team, that means only its own. Another team's sandbox reads as 404 on
  every route.

Sandboxes are placed as an E2B create is: on the least loaded node that
has the template. Toolbox calls are relayed to the sandbox's node. The 0.x
log WebSocket is answered by the control plane, which asks the node every
500 ms until the command ends. A 2.x image is remembered only by the
control plane that registered it.

**On a node used alone**, the main API (`/api/sandbox...`,
`/api/v2/sandboxes...`, `/api/v2/images...`) lists, stops and deletes every
sandbox on the node, whoever created it. Its only gate is the node's
cluster token, and a node started without one answers anyone who can reach
its port. It refuses any request the control plane makes on behalf of a
team (403). The node's toolboxes serve a team's request only for that
team's sandboxes; another team's sandbox reads as 404.

To keep a node safe:

- Start it with `--cluster-token` (or mTLS).
- Keep its port private.
- Give tenants the control plane.

Both points are guardrails in the agent ontology
(`daytona-node-main-api-is-every-tenants`, `daytona-records-and-lifecycle`).

## Verifying it

### Official Python SDK on Linux

The upstream `daytonaio/daytona` `v0.190.0` Python SDK E2E suite (commit
`01c502bb1f1ff8f2885d0cd490e043736083dca8`, `daytona==0.190.0`,
`pytest==9.2.0`) passed **96 of 96** synchronous checks (`test_e2e.py`,
SHA-256 `80183571a9d3e865da9f72fe7507bad3db73ad8ea03dbbb96b743342e5db9fb2`,
`conftest.py` SHA-256
`988d87e58e84419467a804ff9d1d5da39506c7fcdada80b5dfe15dc7721a30ce`) and
**10 of 10** asynchronous checks (`test_async_e2e.py`, SHA-256
`cf1892b1f91f4cb61d3807d69b8e956ce915ce1ebe6849fa4772dba3f2d3828f`), with
0 failures and 0 skips on a rootless process node with a 1 GiB disk cap.
Ordinary runtime guests have no external network, so the Git configuration
redirects the upstream Hello-World URL to a read-only mirror; declarative
image builds use build-only allowlisted HTTPS egress
(`IH2_PROCESS_BUILD_EGRESS`) for package installation while streaming real
step logs over `GET /api/sandbox/{id}/{action}` (`action = build-logs`).
The SDK and test files run unchanged. Pass
`IH2_DAYTONA_TEST_FILE=test_async_e2e.py` to run the asynchronous suite
with the same script. This covers a single rootless process node.

The process build regression uses static BusyBox and the normal Daytona
create route. It checks reuse, file deletion, environment defaults and
the node's CPU budget. [Process build test](../tools/check-daytona-process-build.sh)

Build contexts, multi-stage Dockerfiles, cache invalidation, negative path /
digest / cross-team checks, and two-team control-plane interpreter and PTY
WebSockets (reconnect, timeout, cross-team denial, process-pause behavior
and delete cleanup) are verified end-to-end by
[Context and multi-stage check](../tools/check-daytona-contexts-and-multistage.sh).

Use a non-root account with user namespaces, `newuidmap`/`newgidmap`
(`uidmap` package) with `/etc/subuid` and `/etc/subgid` ranges (needed so
`apt-get` inside declarative image builds can drop to `_apt`), ports 3980
and 3981 free, and Git, curl, Python and the `python` command available
under `/usr`.
Activate a virtual environment and point `TESTS` at the upstream Python
SDK test directory containing `test_e2e.py` and `conftest.py`.

```sh
python -m pip install daytona==0.190.0 pytest pytest-asyncio pytest-timeout
cargo build -p ih2-sandboxd -p ih2-guest-agent --bin ih2-sandboxd --bin ih2-guest-agentd
git clone --mirror https://github.com/octocat/Hello-World.git target/hello.git
bash tools/check-daytona-sdk-process.sh target/debug "$TESTS" target/hello.git
```

The script returns pytest's exit status, including failures for unsupported
routes. It removes its temporary node and guest files on exit.

### Raw HTTP on KVM

Two checks run on KVM and make the SDK's calls over raw HTTP, so neither
needs an SDK installed.

`tools/check-daytona-api-kvm.py` drives one node through both protocols:

- create, list, get and delete;
- exec, with both streams, cwd and env;
- sessions, including across a stop and start;
- background commands, with logs over the WebSocket and over server-sent
  events;
- every file route;
- the team gate;
- both error envelopes.

`tools/check-daytona-cluster-kvm.py` runs Redis, a node and the control
plane, with two team keys, and checks:

- placement;
- the relayed toolbox, including a 3 MiB upload and the WebSocket;
- stop and start, through the control plane;
- 2.x processes and server-sent-event logs;
- that one team sees and reaches none of another's sandboxes;
- the `templates` gate on builds;
- the store's clean-up on delete.

```sh
python3 tools/check-daytona-api-kvm.py --daemon target/release/ih2-sandboxd \
  --kernel bzImage --initrd initrd.cpio.gz --output /tmp/daytona-check
python3 tools/check-daytona-cluster-kvm.py --daemon target/release/ih2-sandboxd \
  --control target/release/ih2-control-plane --kernel bzImage \
  --initrd initrd.cpio.gz --output /tmp/daytona-cluster-check
```
