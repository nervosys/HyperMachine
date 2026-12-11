# The wasm backend: sandboxes with no VM, no KVM, no root and no namespaces

`hv2-sandboxd --backend wasm` serves the same E2B and Daytona APIs as the
default microVM backend. Each sandbox is a wasm machine: a Linux kernel
compiled to WebAssembly (unkernel's `unkernel.wasm`, run unmodified) in a host
process, IronUnkernel's `iu`, with `hv2-guest-agentd` inside it. It is for
hosts that give a user neither `/dev/kvm` nor root nor unprivileged user
namespaces. It is a weaker boundary than a microVM; see
[The boundary](#the-boundary).

```text
hv2-sandboxd --backend wasm \
    --wasm-iu /path/to/iu \                       # or HV2_IU
    --wasm-kernel /path/to/unkernel.wasm \        # or HV2_WASM_KERNEL; --template NAME=FILE too
    --guest-agent /path/to/hv2-guest-agentd \     # or HV2_WASM_AGENTD; built for aarch64
    [--process-dir DIR]                           # sockets, compiled kernels
```

Linux only for now (`iu` runs on x86-64 Linux and macOS: Wasmtime's stack
switching). The agent must be built for the guest, which runs aarch64 Linux
programs whatever the host is; the node refuses to start with any other ELF:

```text
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=yes" \
cargo build --release --target aarch64-unknown-linux-musl -p hv2-guest-agent
```

## What a sandbox is

- **The machine.** `iu run KERNEL --vsock SOCKET --initrd-append agent.cpio
  --cmdline "console=hvc0 rdinit=/hv2/init"`. The archive holds the agent and
  a short init that starts it once the guest's own `/init` has mounted
  `/proc`, then runs that `/init`; none of the guest's files are replaced.
- **The agent.** It listens on vsock port 1024, as in a microVM. The daemon
  reaches it through `iu`'s Unix socket by Firecracker's convention (write
  `CONNECT 1024`, read `OK <port>`), in an owner-only run directory.
- **Templates.** A template is a kernel `.wasm`, which bundles its initrd.
  Compiled kernels are cached under `--process-dir`, and by default (unless
  `--no-template` is set) the node boots each template once at startup (with
  a temporary deny-all gateway on `--network` nodes so `eth0` gets its DHCP
  lease) and saves it to an owner-only `template.iusnap` under
  `--process-dir/templates/`. Plain sandboxes then restore from that image
  copy-on-write in tens of milliseconds instead of cold-booting, with clock
  and RNG reset per sandbox (`--require-template` refuses startup if building
  the template image fails). Custom `memoryMB` requests cold-boot on the first
  create while building a sized template in the background (or pre-warmed at
  startup with `--template-size 1xMB`, bounded by `--sized-templates` and
  `--sized-template-disk-gb`) so subsequent creates at that size restore too.
  Sandboxes with a `diskMount` fall back to cold boot.
- **Sizes.** One vCPU. Memory as requested.
- **Lifecycle.** Its root is in its memory. Deleting a sandbox, or its
  timeout without autoPause, ends the machine and keeps nothing.

## Pausing

Every machine runs with `iu --control`, a Unix socket in its run directory.
Pausing a sandbox (by request, by autoPause at its timeout, or by idleTimeout
and `--idle-pause-after`) asks `iu` to save: the guest parks its tasks, drops
its page cache, and `iu` writes its memory to `memory.iusnap` in the
sandbox's directory under `--process-dir`, then ends. Free and zero pages are
holes: in our test a 1024 MiB machine with a few programs running took about
30 MiB on disk, and a pause and a resume each took 60 to 200 ms. If the guest
does not park in 30 s the pause fails and the sandbox runs on.

Resuming starts `iu --restore memory.iusnap`: the image is mapped
copy-on-write, not read, so the machine answers in a fraction of a second
with its files and processes as they were. Then, as for a restored VM, the
agent sets the guest's clock to the host's and reseeds its random number
generator with entropy from the host. unkernel's Linux already reads the
host's real time and mixes in the host's randomness (WASI `random_get`), so
in our tests a restored machine had the right time and its own randomness
even without that; the reset is for a kernel that caches either. On a
`--network` node the machine gets a new gateway with the same policy. Open
connections end at a pause, in the guest and through the gateway; programs
listening on ports keep listening.

The image is the sandbox's whole memory: whatever its programs held,
environment variables, tokens and keys included, sits unencrypted in an
owner-only directory until the sandbox is resumed or deleted. Without
`--snapshot-store`, a paused wasm sandbox resumes only on the node that paused
it; with `--snapshot-store`, diskless paused wasm sandboxes are portable across
`--backend wasm` nodes sharing the store (see [Snapshots and shared snapshot
store](#snapshots-and-shared-snapshot-store)). Resuming at the saved size
restores its memory copy-on-write; resuming with a different `memoryMB` (for a
template-backed sandbox, keeping `cpuCount: 1`) boots fresh (or restores a
sized template) at the new size while carrying its `diskMount`, `volumeMounts`,
`network`, and `envVars` — the same semantics as `--backend vm`. Sandboxes
started from a memory-only named wasm snapshot can only resume at their saved
`memoryMB`.

## Forking

A fork saves the running source to an image in its directory (the source
runs on), starts every fork from that one image, and then removes the name:
each fork maps the image copy-on-write, so N forks share the pages none of
them has written. Each is a sandbox of its own: a new ID and token, its own
gateway with the source's policy, and its RNG reseeded as above.

[`tools/check-wasm-fork-density.py`](../tools/check-wasm-fork-density.py)
measures what that costs. It gives a source sandbox a 16 MiB file and a
running program, forks it, checks that every fork has the file (by its hash)
and the program, and reads each machine's proportional set size (Pss: its own
pages plus its share of the pages it shares). In WSL, with 256 MiB machines
and IronUnkernel 5625a40:

| | |
| --- | --- |
| 100 forks, one request | made in 2.1 s, 21 ms each |
| a fork's Pss | 28.1 MiB (27.0 to 29.3) |
| 100 forks together | 2.8 GiB |
| a sandbox that booted, with the same file | 59.8 MiB |
| the source | 150 to 172 MiB |

A fork costs about half of a booted sandbox, and the file it was given is
not copied: its pages are the image's, shared by every fork until one writes
them. The source is the node's first machine, which compiled the kernel; a
compiler's leftover heap is the rest of its size.

Everything in the source's memory is in every fork: files, processes,
environment, and any keys or tokens a program held. Forking with a different
`memoryMB` (keeping `cpuCount: 1`, for template-backed sandboxes) boots each
fork at the requested size (restoring a sized template when cached) with its
own copy of any `diskMount`, plus the source's `volumeMounts`, `network`, and
`envVars`.

## Lifecycle, proxy, telemetry, and reboot

- **Sandbox proxy & auto-resume.** The sandbox proxy (`--proxy-port`) forwards
  `{port}-{sandboxID}.{domain}` directly into the wasm guest over vsock. With
  `autoPause: true` and `autoResume: { enabled: true }`, a wasm sandbox pauses
  to `.iusnap` at timeout (or on capacity eviction under `--evict-idle-after`)
  and wakes transparently on incoming proxy traffic with its live listeners and
  memory intact.
- **Port tunnels, inspection, and Daytona API.** Forward TCP/UDP tunnels
  (`/sandboxes/{id}/ports/{port}/tcp`, `/udp`), reverse TCP tunnels
  (`/sandboxes/{id}/ports/{port}/reverse`), live process listing
  (`GET /sandboxes/{id}/processes`), command history (`/commands`), and
  Daytona v0/v2 sandbox + toolbox endpoints (`/api/sandbox`, `/api/toolbox/...`)
  work identically to `--backend vm`.
- **Telemetry & logs.** Periodic guest sampling (`GET /sandboxes/{id}/metrics`,
  `GET /sandboxes/metrics`), lifecycle logs (`GET /sandboxes/{id}/logs`), and
  Prometheus node counters (`GET /metrics`) work identically to `--backend vm`.
- **Reboot & self-recovery.** `POST /sandboxes/{id}/reboot` (and automatic
  recovery when a guest exits unexpectedly, up to the reboot-loop cap) syncs
  any attached `/dev/wda` disk and boots a fresh wasm guest carrying its
  `diskMount`, `volumeMounts`, `network`, and `envVars`.

## Checkpoints

A running wasm sandbox can be checkpointed by name (`POST /sandboxes/{id}/checkpoints`), listed (`GET`), deleted (`DELETE`), and rolled back in place (`POST /sandboxes/{id}/checkpoints/{name}/restore`) — keeping its sandbox ID, access token, URL, and network policy — as well as automatically on an interval (`autoCheckpoint` or `--auto-checkpoint-every`, stored under `auto`).

Each checkpoint writes the machine's memory to an owner-only `.iusnap` image under `--process-dir/checkpoints/<sandboxID>/` while the sandbox runs on. On restore, the daemon starts the replacement machine from that image in a fresh socket directory before stopping the old one, so a failed restore leaves the sandbox untouched; clock and RNG are reset and, on a `--network` node, a fresh gateway is attached with the same policy. Open connections end at the checkpoint; listening sockets survive.

A checkpoint's files can also be inspected from outside without touching the sandbox (`GET /sandboxes/{id}/checkpoints/{name}/files`, `/file`, and `/archive`): the daemon restores the checkpoint into a temporary wasm machine with its own socket directory, a blackhole network socket (zero egress) on `--network` nodes, and a scratch copy of any checkpointed disk so the stored checkpoint disk is never modified, freezes guest processes, reads via the guest agent, and tears the reader down.

Checkpoints live on the node that took them and hold the machine's full unencrypted memory until deleted or the sandbox ends.

## Snapshots and shared snapshot store

`POST /sandboxes/{id}/snapshots` saves a running wasm sandbox (without an attached disk) as a named template that new sandboxes can start from via `POST /sandboxes` (`"templateID": "<name>"`) or Daytona (`"snapshot": "<name>"`). `GET /snapshots`, `DELETE /templates/{id}`, and team sharing (`PUT`/`DELETE /templates/{id}/shares/{team}`) work as on `--backend vm`.

Each new sandbox maps the snapshot's `.iusnap` copy-on-write, gets a fresh ID, token, clock, and RNG seed, and runs independently; deleting the snapshot removes its `.iusnap` file while sandboxes already started from it keep running. Starting from a snapshot with a different `memoryMB` or with a `diskMount` is refused (400).

Because `iu`'s `.iusnap` images are self-contained (not layered over a host CPU/KVM delta), `--snapshot-store DIR` makes both paused sandboxes and named snapshots portable across `--backend wasm` nodes sharing the store:

- **Cross-node pause, proxy auto-resume, and `SIGTERM` drain.** Pausing a diskless wasm sandbox (explicitly, via `autoPause` / eviction, or during a graceful `SIGTERM` drain) writes `<store>/paused/<id>.iusnap` and `<store>/paused/<id>.json` (`"wasm": true`, carrying command history and network spec). Any other `--backend wasm` node sharing `--snapshot-store` can atomically claim and resume it via `POST /sandboxes/{id}/resume`, `POST /sandboxes/{id}/connect`, or transparent proxy `autoResume` (using the store's shared `egress-ca/ca.pem` MITM CA). In mixed VM/wasm clusters, `hv2-cluster` tracks `wasm: true` on `NodeInfo` and `SandboxRecord` so portable paused failover, cluster proxy `autoResume`, and multi-vCPU (`cpuCount > 1`) creates stay on matching-backend nodes, while direct cross-backend resumes return `409 Conflict` and release the claim intact.
- **Cross-node named snapshots and step builds.** With `--snapshot-store`, named wasm snapshots and step-built templates are written owner-only under `<store>/wasm-snapshots/` (separate from VM `<store>/snapshots/`) and synchronized across wasm nodes by `follow_store`, and step-build `COPY` uploads live under `<store>/uploads/`. Without `--snapshot-store`, snapshots and uploads remain node-local under `--process-dir/snapshots/` and `--process-dir/uploads/`.
- **Offline backup and relocation (`tools/backup-snapshot-store.py`).** Wasm snapshot stores participate in the `.backup.lock` protocol (`offline_lock` refuses backup while any node is live). `backup-snapshot-store.py` validates and relocates both VM (`built/*.json`, `*.snap`) and wasm (`wasm-built/*.json` → `wasm-images/*.cpio`, `wasm-snapshots/`, `paused/*.iusnap`) artifacts when restoring a store to a new directory path.

## OCI templates and step builds

- **OCI image templates (`POST /templates`, `fromImage`, Daytona `FROM <image>`).**
  The node pulls `linux/arm64` OCI images directly from the registry (no Docker
  daemon and no `--guest-kit` required), packs the OCI filesystem with the
  aarch64 `hv2-guest-agentd` and `/etc/hv2/defaults.json` (`ENV`, `WORKDIR`,
  `USER`) into an owner-only `.cpio` under `--process-dir/images/` (or under
  `<store>/wasm-images/` with `<store>/wasm-built/<name>.json` when
  `--snapshot-store` is configured, so sibling `--backend wasm` nodes adopt
  shared OCI templates automatically and on demand for creates and cross-node
  resumes), boots it inside `unkernel.wasm` with `rdinit=/hv2/oci-init`
  (bringing up loopback and `eth0` DHCP via unkernel's busybox before
  `pivot_root`ing cleanly into the OCI root and execing `/hv2/agentd` as PID 1),
  and pre-warms `template.iusnap` for fast copy-on-write restores. Works for
  both standard and shell-free / distroless `linux/arm64` images; `amd64`-only
  images are refused.
- **Step builds (`POST /v3/templates`, `GET`/`PUT /templates/{id}/files/{hash}`,
  `POST /v2/templates/{id}/builds/{buildID}`, `GET /templates/{id}/builds/{buildID}/status`)
  and Daytona `Dockerfile` builds.** Work from both wasm templates/snapshots
  (`fromTemplate: "base"` / `FROM base`) and `linux/arm64` OCI images
  (`fromImage` / `FROM <oci-image>`). `RUN`, `COPY`, `ENV`, `WORKDIR`, `USER`,
  `ENTRYPOINT`, `CMD`, `startCmd`, `readyCmd`, and step-cache snapshots all run
  inside a wasm build sandbox and publish the resulting template under
  `<store>/wasm-snapshots/` (with `COPY` uploads under `<store>/uploads/`) when
  `--snapshot-store` is set, or node-locally under `--process-dir/snapshots/`
  and `--process-dir/uploads/` otherwise.

## Standby and warm pool

- **Standby (`POST /sandboxes/{id}/standby`, `GET /sandboxes/{id}/standby`,
  `--idle-standby-after`).** Putting a wasm sandbox in standby stops its `iu`
  process with `SIGSTOP`, keeping its memory resident and its sockets open at
  zero CPU cost. The next guest-agent request (`/exec`, files, envd proxy, port
  forwards, volume mounts), inbound network frame on `--network` nodes, or save
  (`pause`, `fork`, `checkpoints`, `snapshots`) transparently resumes it with
  `SIGCONT` and updates `wakes` and `lastWakeMicros` on `GET /sandboxes/{id}/standby`.
- **Warm pool (`--warm-pool N`, `GET /pool`).** Keeps `N` pre-restored,
  already-reseeded `base` wasm machines parked in `SIGSTOP` standby (with
  pre-accepted `net.sock` streams on `--network` nodes). Plain creates claim a
  spare, wake it, attach the sandbox's own gateway policy, and trigger
  background refill.

## Machines

Long-lived persistent [machines](MACHINES.md) (`POST /machines` and its
lifecycle, `exec`, `files`, `processes`, `runs`, `prompts`, `conversations`,
published `ports`, `reverse` tunnels, `console`, `network` /
`network/decisions`, offline disk `snapshots` + `debugfs` file/archive reads,
and `PATCH` resizing) work on `--backend wasm` under `--machine-dir`:

- **Persistent ext4 root disk (`/dev/wda`).** For a `linux/arm64` OCI template
  (`POST /templates`), the node unpacks its root tree into a sparse ext4
  `root.img` with `mkfs.ext4`. For a kernel-bundled template (`base` or
  `--template NAME=FILE.wasm`), the node formats `root.img` and runs a short
  one-shot seed boot (`rdinit=/hv2/seed-disk`) that copies the bundled
  initramfs and `hv2-guest-agentd` onto `/dev/wda`, syncs, unmounts cleanly,
  and powers off.
- **Boot and shutdown.** Each start runs `unkernel.wasm` with `--disk root.img`
  and `rdinit=/hv2/machine-init`, which brings up `lo` and optional DHCP `eth0`
  via unkernel's busybox, mounts `/dev/wda` as ext4, copies DHCP's
  `/etc/resolv.conf`, pivots root cleanly onto `/dev/wda`, and execs
  `/hv2/agentd` as PID 1. Stopping runs `sync` and remounts `/` read-only
  before stopping `iu` so offline `debugfs` snapshot reads and `e2fsck`
  (`PATCH` `diskGiB` growth) see a clean filesystem.
- **Supervision and cleanup.** `machines::supervise` runs on `--backend wasm`,
  so `autostart` brings machines back after a daemon restart, `restartPolicy:
  "always"` restarts machines after a guest reboot or crash, and a guest
  `poweroff` leaves the machine stopped (`iu` exits 0 on `poweroff`, non-zero
  on `reboot`). Every `iu` child is spawned from a dedicated process-lifetime
  thread with `PR_SET_PDEATHSIG(SIGKILL)` so a daemon crash or kill never
  leaves orphan `iu` processes holding `root.img` locks.
- **Limits.** One vCPU (`cpuCount` must be 1 or omitted on create and `PATCH`),
  and raw disk `image` boot via PVH firmware (along with `userData`,
  `guestAgent`, `agents`, and `desktop`) is refused (`--backend vm` only).

## What is refused

`--disk-slot` (IronUnkernel's `iu --restore` requires matching disk sizes),
multi-vCPU requests (`cpuCount != 1`), firmware disk `image` machines, and
resizing a sandbox created from a memory-only named wasm snapshot.

## Volumes

Shared persistent 9P volumes (`POST /volumes`, `/volumecontent/...`, and
`"volumeMounts"` on `POST /sandboxes`) work on `--backend wasm` the same way
they do on `--backend vm`: `unkernel.wasm` mounts each volume as `9p`
(`9p2000.L`, `trans=fd`) over its host-initiated vsock channel to the daemon's
in-process 9P server (`crate::ninep`).

- Multiple wasm sandboxes can mount the same volume simultaneously and see each
  other's writes live, alongside the `/volumecontent/{id}/...` HTTP API.
- Because `iu` closes open vsock streams when saving memory, active 9P mounts
  are automatically detached and re-mounted over fresh vsock connections on
  resume, fork (both source and child), checkpoint save and restore, and
  snapshot save. As on `--backend vm`, checkpoints and forks do not roll back
  or copy shared volume data, and outside checkpoint file readers mount no
  volumes.

## Disks

A `diskMount` on `POST /sandboxes` works as it does for a VM sandbox: the
disk (`POST /disks`) is the machine's `/dev/wda` (`iu --disk`), mounted at
the path asked for, and held by that sandbox until it ends.

- **Pause and resume.** The pause is `iu`'s `snapshot ... stop`: nothing
  writes the disk after the image is taken, so the resumed machine is given
  the same file, and its page cache still matches it.
- **Fork.** The source runs on, so its disk is copied at the moment its image
  is taken (`snapshot ... copy-disks`, with the guest parked: a clone where
  the filesystem has them, its data extents otherwise). Each fork gets its own
  disk made from that copy, which is then removed. A fork has the disk as the
  image describes it, unsynced writes included, and it and the source write
  apart from then on.
- **Checkpoints.** A named checkpoint (`POST /sandboxes/{id}/checkpoints`)
  copies the disk at the moment memory is taken (`snapshot ... copy-disks`),
  keeps the copy beside the `.iusnap` image, and restores by making a new
  disk from that copy while letting the sandbox's previous disk go unchanged
  (as in [VM disk checkpoints](DISKS.md#checkpoints-of-a-sandbox-with-a-disk)).
  Reading files from a checkpoint copies the checkpoint's disk into a
  temporary scratch directory so the stored checkpoint disk stays untouched.
- **Needs** IronUnkernel 8c2259c or later for a pause, fork, or checkpoint of
  a sandbox with a disk: an older `iu` refuses to save a guest with a writable
  disk.
- Automatic checkpoints (`autoCheckpoint`), taking a named snapshot
  (`POST /sandboxes/{id}/snapshots`), and starting from a snapshot with a
  `diskMount` are refused, as for a VM sandbox with a disk.

## The network

With `--network`, every wasm sandbox gets the gateway a VM sandbox gets: the
same [`Gateway`](../crates/hv2-net/src/gateway/mod.rs), built from the same
network spec (`allowInternetAccess`, `network.allowOut`/`denyOut`, the
node's shields, secrets, Git credentials, egress proxy and workload tokens),
with the same DNS and decision log
(`GET /sandboxes/{id}/network/decisions`). Without `--network` a machine has
no network device at all.

- **The link.** The daemon binds `net.sock` in the sandbox's owner-only run
  directory before it starts the machine, then starts `iu --net net.sock`.
  `iu` hands the guest's Ethernet frames over in QEMU's stream framing, and
  `hv2_net::stream_link::carry` joins them to the gateway. The first
  connection is the machine's; the socket takes no other.
- **The guest.** It configures `eth0` itself, by the gateway's DHCP
  (10.0.2.15, router 10.0.2.2, resolver 10.0.2.3). The create call answers
  once `eth0` has its address, and fails if it has none within 10 seconds.
  When the gateway intercepts HTTPS (such as with `--egress-secrets-file`),
  its CA is appended to `/etc/ssl/certs/ca-certificates.crt` in the guest;
  the MITM acceptor emits uncoalesced TLS 1.2 handshake records for
  compatibility with lightweight BusyBox guests while verifying upstream TLS
  against Web PKI and `--egress-upstream-ca`, and host-scoped secret
  substitution, `SIGHUP` rotation/revocation, fork exclusion, pause/resume
  persistence, workload OIDC JWT-SVID minting (`--identity-issuer`,
  `/.well-known/jwks.json`, `iam.tokens`), static header transforms
  (`network.rules.*.transform.headers`), and node/team-scoped host Git
  credentials (`--git-credential-in-sandbox`, `--team-git-credential`) work
  identically to `--backend vm`.
- **Shields.** Signed ML-DSA-87 shields (`--shield-dir` and `--shield-guests`)
  work live on `--backend wasm`: network rules enforce at each sandbox's
  egress gateway without restarting, and guest syscall rules enforce inside
  `unkernel.wasm` via `hv2-guest-agentd` seccomp user-notify.
- **Private networks.** Its gateway routes to both this node's `/networks` and
  authenticated mTLS cluster private networks (`PrivateNetworks::LocalAndCluster`),
  as a VM sandbox's does (a peer is reached through its agent, over vsock).
  End-to-end tests verify both node-local aliases (including forks) and
  cross-node mTLS `<sandbox-id>.<tag>.hv2.internal` / compose service aliases
  between two clustered wasm nodes, while non-members and revoked members are
  blocked.

`tools/check-wasm-gateway.py` exercises the same link with `hv2-net`'s
`stream_gateway` example, outside sandboxd: an allowed name over TCP both
ways (a 4 MiB download at about 33 MiB/s in WSL), and a name and an address
the policy refuses, each in the decision log.

The gateway is the enforcement point only while the wasm boundary holds. On
Linux `x86_64` and `aarch64`, host-side `seccomp-bpf` confinement restricts
`iu`'s `socket` and `socketpair` calls strictly to `AF_UNIX` (blocking direct
host TCP, UDP, ICMP, raw, packet, netlink, and host vsock sockets with `EPERM`),
layered with Landlock ABI >= 4 TCP bind/connect denial on Linux 6.7+; see
[The boundary](#the-boundary).

## The boundary

The workload's system calls reach the guest's Linux kernel, inside the wasm
machine, never the host's: unlike the process backend, a host kernel bug is
not reachable from the sandbox. But the primary boundary is still software:

- Wasmtime's validator and its Cranelift compiler are the boundary. A bug in
  either lets guest code out of its linear memory, into the `iu` process.
- Each sandbox or machine runs in its own `iu` process under the daemon's uid,
  with defense-in-depth host confinement (no root and no user namespaces
  required):
  - **Always active on Linux:** scrubbed environment (`env_clear()`, keeping
    only `IU_CACHE` — daemon secrets like `HV2_CLUSTER_TOKEN` are never
    inherited), `PR_SET_NO_NEW_PRIVS`, `PR_SET_DUMPABLE(0)`, `RLIMIT_CORE=0`,
    and `PR_SET_PDEATHSIG(SIGKILL)` from an immortal spawner thread.
  - **Seccomp-BPF (Linux `x86_64` and `aarch64`, automatic when supported;
    required by `--require-wasm-confinement`):**
    - Rejects foreign syscall architectures and x32 ABI with
      `SECCOMP_RET_KILL_PROCESS` (preventing 32-bit `int 0x80` / `socketcall`
      ABI bypasses).
    - Restricts `socket` and `socketpair` strictly to `AF_UNIX` (used for
      `vsock.sock`, `control.sock`, `net.sock`), returning `EPERM` for every
      other address family (`AF_INET`, `AF_INET6`, `AF_PACKET`, `AF_NETLINK`,
      `AF_VSOCK`, etc.) — closing direct host TCP, UDP, ICMP, raw, and netlink
      sockets even on kernels older than Landlock ABI 4.
    - Denies high-risk escape/bypass syscalls that `iu` never needs
      (`io_uring_*`, `ptrace`, `process_vm_{readv,writev}`, `pidfd_getfd`,
      `bpf`, `perf_event_open`, `userfaultfd`, `unshare`, `setns`, `mount`,
      `umount2`, `pivot_root`, `chroot`, `open_tree`, `move_mount`, `fsopen`,
      `fsmount`, `keyctl`, `add_key`, `request_key`, `kexec_load`) with `EPERM`.
  - **Landlock (Linux 5.13+, automatic when supported; `--require-wasm-confinement`
    refuses startup without both Landlock and seccomp-bpf):**
    - **Filesystem (ABI >= 1):** `iu` can read only system libraries, its own
      binary, the guest kernel, optional initrd/restore image, its own
      `/proc/self` (never `/proc/<daemon>`), and a **read-only** precompiled
      `IU_CACHE` (preventing `.cwasm` poisoning across sandboxes). Write access
      is restricted strictly to that instance's own private `run_dir` (where
      snapshots are staged before the daemon moves them out) and its own
      attached disk; host files (`$HOME`, secrets) and sibling sandboxes'
      `.iusnap` images or disks return `EACCES`.
    - **TCP network (ABI >= 4, Linux 6.7+):** defense-in-depth denial of direct
      host TCP `bind` and `connect` (`EACCES`) layered alongside seccomp's
      `AF_UNIX`-only socket filter.
    - **IPC scope (ABI >= 6, Linux 6.12+):** enables `LANDLOCK_SCOPE_SIGNAL`
      and `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`, blocking an escaped `iu` from
      signalling `hv2-sandboxd` or sibling `iu` processes (`EPERM`) or
      connecting to external abstract Unix sockets.
- The node trusts `iu`, the kernel files and the agent it was given. Give
  them from paths only the operator can write.

Even with Landlock and seccomp-bpf confinement, this is still software
isolation plus same-uid host confinement — weaker than hardware virtualization.
Use the microVM backend for mutually untrusted tenants. The guardrail
`wasm-backend-is-software-isolation` in the ontology says the same to agents.
