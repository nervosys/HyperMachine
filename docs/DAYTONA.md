# Daytona's API

A HyperMachine node serves Daytona's API, both the 0.x protocol and the 2.x
protocol. The official `daytona` SDKs drive HyperMachine sandboxes without
changes; you only point them at a node:

```sh
# 0.x SDK (daytona < 1)
export DAYTONA_API_URL=http://NODE:3980/api
export DAYTONA_API_KEY=unused          # the SDK insists on one; the node ignores it
# 2.x SDK
export DAYTONA_V2_API_URL=http://NODE:3980/api/v2
```

```python
from daytona import Daytona, CreateSandboxFromSnapshotParams

daytona = Daytona()
sandbox = daytona.create(CreateSandboxFromSnapshotParams(snapshot="base"))
print(sandbox.process.exec("uname -a").result)
sandbox.delete()
```

The translation from Daytona to HyperMachine is in
`crates/hv2-cluster/src/daytona.rs`. The node's routes are in
`crates/hv2-sandboxd/src/daytona.rs`. The mapping is ported from
[open-daytona](https://github.com/andylizf/open-daytona) (Apache-2.0; see
`THIRD_PARTY_NOTICES.md`). "Daytona" is a trademark of its owner, and
HyperMachine is not affiliated with it.

## What maps to what

| Daytona | HyperMachine |
|---|---|
| a snapshot (0.x), or an image that names a template (2.x) | that template |
| a registry image | a template `daytona-<hash>`, built once with `--guest-kit` |
| a Dockerfile that is only `FROM ref` | the image `ref` |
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
- A Dockerfile with more than `FROM`, on a node alone: 501.
- `stdin: "open"`, and process kinds other than `exec` and `session`: 501.
- Any route not listed in the ontology: 501, naming the route.

The lifecycle setters (`autostop`, `autoarchive`, `autodelete`,
`autopause`, `ttl`, `PATCH lifecycle-policy`) are accepted and do nothing.
open-daytona treats them the same way. Set the idle timeout at create, and
end a sandbox by deleting it.

## Who can use it

The node's main API (`/api/sandbox...`, `/api/v2/sandboxes...`,
`/api/v2/images...`) lists, stops and deletes every sandbox on the node,
whoever created it. Its only gate is the node's cluster token, and a node
started without one answers anyone who can reach its port. So the main API
is meant for a node used alone. It refuses any request the control plane
makes on behalf of a team (403).

The toolboxes (`/api/toolbox/<id>/...`, `/api/v2/toolbox/<id>/...`) serve a
team's request only for that team's sandboxes. Another team's sandbox reads
as 404.

To keep a node safe:

- Start it with `--cluster-token` (or mTLS).
- Keep its port private.
- Give tenants the control plane.

Both points are guardrails in the agent ontology
(`daytona-node-main-api-is-every-tenants`, `daytona-records-and-lifecycle`).

## Verifying it

`tools/check-daytona-api-kvm.py` runs a node on KVM and makes the SDK's
calls over raw HTTP, so it needs no SDK installed. It covers both
protocols:

- create, list, get and delete;
- exec, with both streams, cwd and env;
- sessions, including across a stop and start;
- background commands, with logs over the WebSocket and over server-sent
  events;
- every file route;
- the team gate;
- both error envelopes.

```sh
python3 tools/check-daytona-api-kvm.py --daemon target/release/hv2-sandboxd \
  --kernel bzImage --initrd initrd.cpio.gz --output /tmp/daytona-check
```
