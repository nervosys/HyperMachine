# Daytona's API

HyperMachine serves Daytona's API, both the 0.x protocol and the 2.x
protocol. The official `daytona` SDKs drive HyperMachine sandboxes without
changes. Point them at the control plane, with a HyperMachine API key:

```sh
# 0.x SDK (daytona < 1)
export DAYTONA_API_URL=https://CONTROL-PLANE/api
export DAYTONA_API_KEY=<a HyperMachine API key with the sandboxes scope>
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

The translation from Daytona to HyperMachine is in
`crates/hv2-cluster/src/daytona.rs`. The control plane's routes are in
`crates/hv2-cluster/src/control/daytona_api.rs`, and the node's in
`crates/hv2-sandboxd/src/daytona.rs`. The mapping is ported from
[open-daytona](https://github.com/andylizf/open-daytona) (Apache-2.0; see
`THIRD_PARTY_NOTICES.md`). "Daytona" is a trademark of its owner, and
HyperMachine is not affiliated with it.

## What maps to what

| Daytona | HyperMachine |
|---|---|
| a snapshot (0.x), or an image that names a template (2.x) | that template |
| a registry image | a template `daytona-<hash>` (the team's own), built once on the nodes with `--guest-kit` |
| a Dockerfile that is only `FROM ref` | the image `ref` (or the template `ref`) |
| a Dockerfile of more than `FROM` | a template `daytona-<hash>` built once from its steps, read as `hm build` reads them (`crates/hv2-dockerfile`) |
| a 2.x image (`POST /images`) | its Dockerfile, kept until a create uses it |
| stop / start | pause / resume (memory and disk kept) |
| `autoStopInterval`, `idle_expiry_seconds` | the idle timeout (a pause, not an end) |
| `network_policy.block_all` | `allow_internet_access: false` |
| labels | the sandbox's metadata |
| `process.exec` | one shell script through the guest agent |
| a session | a series of scripts that keep their shell state in the guest |

A sandbox lives for at most 24 hours, which is HyperMachine's maximum.
Daytona has no lifetime limit.

## Sessions

Each command in a session is its own shell. The shell saves its state to
`/tmp/.hm-daytona/sessions/<name>/` when the command exits, and the next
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

## Not supported

These are refused with a clear status:

- Volumes, GPUs, ports and secrets on create: 400.
- Build contexts (`contextHashes`, `context_upload_id`,
  `/object-storage/push-access`): 501.
- A Dockerfile of several stages, or with a `COPY` or `ADD` of local files
  (they need a build context): 501. Build those with `hm build` and name the
  template as the snapshot.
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
- The key needs the `sandboxes` scope.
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
python3 tools/check-daytona-api-kvm.py --daemon target/release/hv2-sandboxd \
  --kernel bzImage --initrd initrd.cpio.gz --output /tmp/daytona-check
python3 tools/check-daytona-cluster-kvm.py --daemon target/release/hv2-sandboxd \
  --control target/release/hv2-control-plane --kernel bzImage \
  --initrd initrd.cpio.gz --output /tmp/daytona-cluster-check
```
