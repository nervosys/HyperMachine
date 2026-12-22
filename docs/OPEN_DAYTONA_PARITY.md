# IronHypervisor against open-daytona

[open-daytona](https://github.com/andylizf/open-daytona) runs isolated Linux
sandboxes for agent reinforcement learning inside ordinary Slurm jobs, with no
root, no Docker and no KVM: each sandbox is a gVisor `runsc` container started
by a node daemon that runs as root of a user namespace of its own. One gateway
admits creates in FIFO order and places them across the nodes, and it serves
the API that the official `daytona` Python SDK speaks, both its 0.x and 2.x
protocols, so an RL harness written for Daytona's hosted service points at it
with one environment variable.

IronHypervisor's part that plays the same game is the microVM sandbox served by
`ih2-sandboxd` and `ih2-control-plane`, its wasm sandbox (`ih2-sandboxd
--backend wasm`, a Linux kernel compiled to WebAssembly in a host process),
and its process sandbox (`ih2-sandbox`), which is what `ih sandbox run`, `ih
jobs` and the agent's `sandbox.*` tools use. This page sits beside [boat](BOAT_PARITY.md),
[boxd and exe.dev](PLATFORM_PARITY.md) and [mxc](MXC_PARITY.md).

open-daytona's column is from its repository (README, `docs/design.md`,
`docs/daytona-compat.md`, `docs/semantics.md`, `docs/known-gaps.md`,
`docs/results.md`), read on 2026-11-30 at the head of its default branch. It is
a reading of what the project says, not a test of it: open-daytona has not been
run here, and nothing on this page is a measured win. IronHypervisor's column
was written from its code on the same day at `fee69dd9`, not from its own
documentation. The wasm backend's entries were added on 2026-12-11 at
`e5e3feb5`, from `docs/WASM_BACKEND.md` and the code it cites, after its
end-to-end tests (`crates/ih2-sandboxd/tests/wasm_backend.rs`, 24 cases) had
passed in WSL2 with a real `iu` and `unkernel.wasm`. Gaps 1–4 entries were
updated and verified on `master` at `52ce2579` (PR #311: `38/38` checks;
`master` `CI`, `Security`, `Coverage`, `Benchmarks`, and `Deploy` workflows
all succeeded).

## The two designs

open-daytona trades isolation strength for deployability. A gVisor sentry is a
user-space kernel, so a sandbox needs neither root, nor `/dev/kvm`, nor a
delegated cgroup, nor `/dev/net/tun`: anything a Slurm job may do, it may do.
The price is that the limits a kernel would hold are polled from outside
(memory every 50 ms, with about 8% overshoot), CPU is a pinned set of at least
four cores with no hard cap, and a stopped sandbox keeps its files but not its
processes.

IronHypervisor's microVM sandbox puts each workload behind a hardware
virtualization boundary with its own guest kernel, so its limits are a guest's
own (a VM with N vCPUs cannot use N+1 host cores; a guest's OOM killer acts
inside the guest), and a paused sandbox keeps its memory and processes. The
price is that it needs KVM (or WHPX/HVF) on the node, which an HPC compute node
rarely gives a user.

The wasm sandbox sits between the two. Like a microVM, its workload talks
to a guest Linux kernel of its own, never the host's, and a paused sandbox
keeps its memory and processes. Like gVisor, it needs no KVM and no root.
Unlike gVisor, it does not need unprivileged user namespaces either: each
sandbox is an ordinary `iu` process under the daemon's uid. The price is that
its boundary is software (Wasmtime's validator and Cranelift compiler), with
seccomp-bpf and Landlock confining each `iu` process on the host. It runs one
vCPU per sandbox and only aarch64 Linux programs inside, and its host must be
Linux.

## The matrix

| | open-daytona | IronHypervisor | Evidence (IronHypervisor) |
|---|---|---|---|
| Isolation | gVisor user-space kernel per sandbox | microVM per sandbox (KVM/WHPX/HVF); wasm sandbox: a guest Linux kernel compiled to WebAssembly in an `iu` process, Wasmtime as the boundary, each `iu` confined by seccomp-bpf and Landlock; process sandbox with namespaces, seccomp, and path confinement by a mount namespace and `pivot_root` (no Landlock) | `crates/ih2-sandboxd/src/main.rs`, `crates/ih2-sandboxd/src/process_backend.rs`, `crates/ih2-sandbox/src/process/linux.rs`, docs/WASM_BACKEND.md |
| Runs with no root | yes: only unprivileged user namespaces | wasm sandbox: yes, and without user namespaces. Process sandbox: yes. microVM sandbox: needs access to `/dev/kvm` | `ih2-sandbox` backends table, `crates/ih2-sandbox/src/lib.rs`, docs/WASM_BACKEND.md |
| Runs with no KVM | yes | wasm and process sandboxes | as above |
| Long-lived sandbox with exec and files, rootless | yes | yes, two ways. `ih2-sandboxd --backend wasm`: E2B and Daytona APIs, pause keeps memory and processes, guest kernel of its own; one vCPU, aarch64 programs only, a software boundary. `ih2-sandboxd --backend process` serves the E2B and Daytona APIs from namespaces with the guest agent as PID 1; pausing keeps files, not processes. Weaker than open-daytona's boundary: shared kernel behind a short seccomp deny list (mount API, namespaces, io_uring, bpf, key rings), a disk cap (`--process-disk-mb`: ENOSPC from a per-sandbox ext4 image when the daemon is root, from `ih2-quotafs`, a FUSE layer the daemon serves, when not; measured, paused when over, where FUSE cannot be mounted), CPU and memory capped where a cgroup is delegated, which the daemon arranges itself through systemd; with none, memory measured every 250 ms and the largest process killed | docs/WASM_BACKEND.md, `crates/ih2-sandboxd/tests/wasm_backend.rs`, `docs/PROCESS_BACKEND.md`, `crates/ih2-sandboxd/tests/process_backend.rs` |
| OCI registry image as a sandbox's root | yes, pulled by its own registry client, run on a shared read-only layer plus a per-sandbox overlay | yes: microVM, packed as an initramfs; process backend, unpacked once into a shared read-only layer under a per-sandbox overlay (no link traversal, setuid stripped); wasm backend, `linux/arm64` images only, packed as an archive the guest pivots into, shared across nodes through `--snapshot-store` | `crates/ih2-sandboxd/src/oci.rs`, `process_backend.rs` |
| Dockerfile builds | one FROM stage; RUN/COPY/ADD in a gVisor build sandbox; shared, LRU-capped image cache across nodes | multi-stage (each stage a template); RUN with heredocs and `--mount`, COPY/ADD `--from`; every step in a microVM, or in a wasm sandbox on a wasm node, its templates and uploads shared through `--snapshot-store` | `crates/ih2-dockerfile/src/lib.rs`, `crates/ih2-sandboxd/src/builds.rs` |
| Memory limit | polled every 50 ms; the largest process is killed (137), the sandbox lives on; ~8% overshoot | microVM: the guest's memory size, enforced by the hypervisor, the guest kernel's OOM killer inside. Wasm sandbox: the guest's memory size (`iu --mem`), its kernel's OOM killer inside. Process sandbox: cgroup `memory.max`, swap 0 | `SANDBOX_SIZES.md`; `linux.rs` cgroup setup |
| CPU limit | pinned to max(cpu, 4) cores, no hard cap; a read-only `cpu.max` shown to the sandbox | microVM: vCPU count, a hard cap on host cores used. Wasm sandbox: one vCPU, always (`cpuCount` other than 1 is refused). Process sandbox: CPU time only | `SANDBOX_SIZES.md`; `linux.rs` `RLIMIT_CPU` |
| Disk cap (ENOSPC inside) | yes, per-sandbox overlay `size=` | volumes with quotas (off by default); fixed-size disks; the microVM root is in guest RAM; process sandboxes: `--process-disk-mb`, ENOSPC from an ext4 image per sandbox as root and from `ih2-quotafs` without root (small files several times slower to create); measured every 5 s and paused when over where FUSE cannot be mounted | `crates/ih2-sandboxd/src/ninep/quota.rs`, `disks.rs`, `disk_image.rs`, `crates/ih2-quotafs`, `disk_cap.rs` |
| Own network stack; block all | yes (gVisor netstack); `network_block_all` | yes: no network device by default; with `--network`, virtio-net behind a policy gateway | `main.rs` `--network`, `crates/ih2-net` |
| Egress allowlist | `--net-mode egress`: names only, TLS SNI checked, public addresses only | per-sandbox policy by name and CIDR, header rules, shields on DNS/SYN/SNI | `crates/ih2-net/src/network_policy.rs`, `SHIELDS.md` |
| Inbound ports, preview URLs | no | yes, `{port}-{id}.{domain}`, native port gateway, custom domains | `crates/ih2-api/src/sandbox_proxy.rs` |
| Docker in a sandbox | no | yes, with the tools image built `--docker` | `tools/check-docker-sandbox-kvm.py` |
| GPU sandboxes | no | no (`enable_gpu` refused) | `crates/ih2-core/src/vm.rs` |
| Stop and start | files kept (`runsc checkpoint`), processes lost | microVM and wasm: pause keeps memory and processes (microVM: diff snapshots; wasm: 60 to 200 ms each way); fork; snapshots. Wasm pauses resume on any wasm node sharing `--snapshot-store` | `main.rs` pause/resume/fork; docs/WASM_BACKEND.md |
| Idle TTL | `idle_ttl_sec` (900 s) deletes | timeout deletes or pauses; idle pause | `crates/ih2-sandboxd/src/idle.rs` |
| Labels, list by labels | yes | yes (`metadata`) | `main.rs` list filter |
| Exec with timeout | yes, exit 124 | yes, `timed_out` and exit code | `main.rs` `ExecRequest` |
| Shell sessions keeping cwd, exported env and functions | yes | yes, through Daytona's session routes: the state is saved in the guest, so it survives a pause and a resume on another node (functions under bash only) | `crates/ih2-cluster/src/daytona.rs` `session_script` |
| Streaming output, PTY | output delivered when the command ends; no PTY | streaming and PTY over envd, PTY over Daytona 0.x | `envd_process.rs`, `daytona/pty.rs` |
| Daytona SDK, unmodified | 0.x and 2.x protocols, 21/21 and 20/20 of its checks | 0.x and 2.x main API and toolboxes, on a node and on the control plane (team keys, placement, interpreter & PTY WebSockets): 10/10 cases of `tools/check-daytona-api-kvm.py` and 8/8 of `tools/check-daytona-cluster-kvm.py` on real KVM (including multi-stage `COPY --from`). The official `daytona==0.190.0` Python SDK (`daytonaio/daytona` `v0.190.0` commit `01c502bb`) passes **96/96** synchronous (`test_e2e.py`) and **10/10** asynchronous (`test_async_e2e.py`) tests (0 skips) on a rootless process node with a local Git mirror and build-only package egress; single- and multi-stage Dockerfiles (`FROM ... AS`, `COPY --from`) and team-scoped 0.x/2.x build contexts are supported on nodes and through the control plane (`tools/check-daytona-contexts-and-multistage.sh`, 6/6 passed) | `crates/ih2-cluster/src/control/daytona_api.rs`; `crates/ih2-cluster/src/daytona_contexts.rs`; `crates/ih2-sandboxd/src/daytona.rs`; docs/DAYTONA.md; `tools/check-daytona-sdk-process.sh`; `tools/check-daytona-contexts-and-multistage.sh`; `tools/check-daytona-api-kvm.py`; `tools/check-daytona-cluster-kvm.py` |
| E2B SDK, unmodified | no | yes, Connect and gRPC | `crates/ih2-api/src/connect.rs` |
| Multi-node placement | least load, image locality preferred, 503 moves on | least loaded among nodes that have the template; 503 moves on; in a cluster mixing microVM and wasm nodes, a multi-vCPU create goes to a microVM node and a paused sandbox resumes only on its own kind | `crates/ih2-cluster/src/scheduler.rs`, `control.rs` |
| Admission queue | FIFO across the pool at 0.8 core per sandbox, queue ids, retry-in-place | `--admission-wait` shares FIFO tickets and atomic per-node slot + core reservations across Redis-backed replicas, fast-rejects impossible requests (`400`/`404`/`422`), forwards `x-ih-queue-ticket` across E2B and Daytona 0.x/2.x, recovers from replica `SIGKILL` and node loss, and exports queue depth, oldest wait, reserved cores and expiry metrics. The memory store keeps a local queue. | [Admission](ADMISSION_QUEUE.md), [two-replica test](../tools/check-shared-admission.sh), [recovery & pilot-drain test](../tools/check-shared-admission-recovery.sh) |
| HPC scheduler (Slurm) | pilot jobs, a shared registry, autoscaling, relay over SSH | Pilot launch, discovery, placement withdrawal and a hardened digest-keyed shared unpacked-image cache (completion markers, cross-process locks, stale recovery). Verified on a live two-node Slurm `24.11.5` cluster (two isolated netns/UTS compute nodes on WSL2 + local shared ext4 cache, Jobs `23`–`27`): two-node `sbatch`, cross-node cache reuse (`6.43 s` cold -> `0.017 s` hit), mixed E2B + Daytona 0.x/2.x two-replica FIFO placement, drain-under-load + replacement, `scontrol reconfigure`, `scontrol requeue`, wall-clock `--signal=B:TERM@20` expiry and `SIGKILL` Redis TTL recovery; physical multi-host NFS/Lustre validation remains site-specific. | [Slurm pilots](../deploy/slurm/README.md), [completion plan](OPEN_DAYTONA_COMPLETION_PLAN.md), [recovery & pilot-drain test](../tools/check-shared-admission-recovery.sh) |
| Record and replay of episodes | `replay/`: record, replay with no model, compare | `ih2-replay` (`crates/ih2-replay`, `replay/`): transparent HTTP recording proxy + live sandbox history exporter (`from-sandbox`, covering E2B, envd, and Daytona 0.x/2.x), deterministic corpus generator, high-concurrency async replay without an LLM across Daytona 0.x/2.x and E2B (with `x-ih-queue-ticket` retries and `/metrics` scraping), and Markdown/JSON comparison with regression gates | `crates/ih2-replay`, [replay/README.md](../replay/README.md), `crates/ih2-sandboxd/src/history.rs` |
| Agent-native repository | `AGENTS.md`, `CLAUDE.md`, skills for deploy and connect | `AGENTS.md`, `CLAUDE.md`, Agent Skills under `.agents/skills/` (`deploy-ironhypervisor-node`, `connect-agent-harness`, verified in CI by `tools/test-agent-skills.py`), MCP stdio/HTTP servers (`ih sandbox vm mcp` / `mcp-http`), and `/agentic/ontology` | [AGENTS.md](../AGENTS.md), [CLAUDE.md](../CLAUDE.md), [deploy-ironhypervisor-node](../.agents/skills/deploy-ironhypervisor-node/SKILL.md), [connect-agent-harness](../.agents/skills/connect-agent-harness/SKILL.md), `crates/ih-cli/src/sandbox_vm_mcp.rs`, `/agentic/ontology` |
| TLS on the API | no: one gateway over plain HTTP | yes, mTLS between nodes, TLS on the API, FIPS option | `crates/ih2-tls` |
| Policy over running sandboxes | no | signed shields: syscalls, network, BPF LSM hooks | `SHIELDS.md` |

## Figures

open-daytona reports, from replaying 1,536 recorded terminal-agent RL episodes
on 48 to 96-core HPC nodes: command round trip 0.070 s median with admission
(0.14 s with all 1,536 at once) against 0.156 s on Daytona's service; a
sandbox ready 4.0 s median after its create with all 1,536 started at once,
against 32.1 s on Daytona; 150 creates at once on one 48-core node ready in
3.8 s p50 with warm images.

IronHypervisor's kept figures are not the same measurement and are not compared
here: create one at a time 18.89 ms median cold and 0.65 ms from the warm pool
([report](benchmarks/2026-10-08/warm-pool-kvm/README.md)); 100 cold creates at
once P50 4.3 to 5.1 s with 16 boot slots
([report](benchmarks/2026-10-03/current-admission-sixteen/README.md)); all on
nested KVM under WSL2 on one workstation. On rootless `--backend process`
(2 nodes + Redis 8.0.2 + 2 control planes on one 24-thread WSL2 workstation,
minimal busybox rootfs, `--process-disk-fuse off`), `ih2-replay` measured
**119** simultaneously live sandboxes (`128/128` ok, `create_to_ready` p50
`6.82 s`, `command_rtt` p50 `17.20 ms` / p95 `306.01 ms`), **204**
simultaneously live sandboxes (`256/256` ok, `create_to_ready` p50 `9.70 s`,
`command_rtt` p50 `13.82 ms` / p95 `229.67 ms`), and **1,536/1,536** recorded
episodes (`6,144` commands) through shared Redis FIFO admission (`command_rtt`
p50 `7.88 ms` / p95 `23.67 ms`, `0` errors, `0` exit-code mismatches, `0`
leaked cores; [report](benchmarks/2026-12-18/episode-replay-scale/README.md)).
There is still no kept multi-node bare-metal 48–96 core HPC measurement with
1,536 simultaneously live sandboxes.

## Where open-daytona is ahead

The [completion plan](OPEN_DAYTONA_COMPLETION_PLAN.md) records the completed
work and acceptance checks for gaps 1–4 (merged on `master` at `52ce2579` via
PR #311 with `CI`, `Security`, `Coverage`, `Benchmarks`, and `Deploy`
passing; physical multi-host HPC NFS/Lustre validation remains site-specific).

Ranked by what an RL team choosing between the two would hit first:

1. **The Daytona SDK.** A harness written for Daytona (Harbor and others) runs
   against open-daytona unchanged. *Closed on Linux process & KVM backends:*
   a node and the control plane serve both Daytona protocols, 0.x (`/api`
   plus its toolbox, build logs, interpreter and PTY WebSockets, and
   `push-access`/S3 build contexts) and 2.x (`/api/v2`, `/api/v2/contexts`,
   and multi-stage images), with team isolation and shell sessions that
   survive pause/resume ([docs/DAYTONA.md](DAYTONA.md)). The official
   `daytona==0.190.0` Python SDK (`daytonaio/daytona` `v0.190.0` commit
   `01c502bb`) passed **96/96** synchronous (`test_e2e.py`) and **10/10**
   asynchronous (`test_async_e2e.py`) checks (0 skips) on a rootless
   process node in WSL2 with a local Git mirror and build-only package
   egress ([check-daytona-sdk-process.sh](../tools/check-daytona-sdk-process.sh)),
   0.x/2.x build contexts, multi-stage Dockerfiles, cache invalidation and
   two-team control-plane interpreter/PTY WebSockets passed 6/6 in
   [check-daytona-contexts-and-multistage.sh](../tools/check-daytona-contexts-and-multistage.sh),
   and real KVM node (10/10) and cluster (8/8) checks passed including
   multi-stage `COPY --from`
   ([check-daytona-api-kvm.py](../tools/check-daytona-api-kvm.py),
   [check-daytona-cluster-kvm.py](../tools/check-daytona-cluster-kvm.py)).
2. **A long-lived sandbox where there is no KVM and no root.** This is
   open-daytona's reason to exist: HPC compute nodes. IronHypervisor's rootless
   sandbox is one-shot and takes no image. Closing it means a long-lived
   rootless backend for `ih2-sandboxd` that runs an OCI image on a shared
   read-only layer with a per-sandbox writable layer and disk cap, exec and
   files into a running sandbox, and the same API, with the process sandbox's
   namespaces, seccomp and shields as the boundary; and stating plainly that a
   shared host kernel is a weaker boundary than gVisor's or a VM's.
   *Started:* the guest agent, which serves every toolbox, now listens on a
   Unix socket when `IH2_AGENT_UNIX` names one, and as PID 1 of a namespace
   it reaps orphans and passes stop signals on; the host's client reaches it
   with `GuestAgent::over_unix`. And the process sandbox can root a
   workload in an image shared read-only under a directory of its own
   changes (`FilesystemPolicy::Layered`: overlayfs, mounted by an
   unprivileged user inside the workload's user namespace), which a second
   run over the same directories finds as the first left it, with a `/dev`
   of its own. And `ProcessGuest` starts the agent that way, as PID 1 of
   its namespaces with no capabilities, and reaches it over its socket;
   stopped and started again, the sandbox keeps its files and not its
   processes. Run as an unprivileged user, no KVM. *Done:* `ih2-sandboxd
   --backend process`, so the E2B and Daytona APIs drive it, with OCI
   images unpacked into the shared layer (docs/PROCESS_BACKEND.md), and a
   seccomp filter refusing the mount API, new namespaces, io_uring, bpf and
   the other calls listed there, and a per-sandbox disk cap
   (`--process-disk-mb`), measured every 5 seconds: a sandbox over it is
   paused, and no file may grow past it; and a CPU cap, `cpu.max` at the
   sandbox's `cpuCount` cores, where the daemon's user has a delegated
   cgroup (as the memory limit already was; ih2-sandbox's
   `Control::CpuRate`). A daemon that has no delegated cgroup makes one: it
   re-executes itself in a systemd scope with `Delegate=yes`
   (`--process-scope auto`, the default), so the caps hold for any user
   systemd runs a manager for. A daemon running as root holds the disk cap
   in the kernel: each sandbox's writable layer is a loop-mounted ext4 image
   of the cap, so a write past it fails with ENOSPC, as open-daytona's
   overlay `size=` gives. A sandbox has users beyond root, as a container
   does, where `/etc/subuid` gives the daemon's user a range: `apt` can drop
   to `_apt`, and root inside keeps Docker's default capabilities (never
   `SYS_ADMIN` or `NET_ADMIN`) in its own user namespace. On a host with
   neither systemd nor a delegated cgroup, memory is measured as
   open-daytona measures it: every 250 ms, and the largest process in a
   sandbox over its size is killed; CPU time is measured every 100 ms and a
   sandbox over its cores has its processes paused until it has paid the
   time back. An unprivileged daemon holds the disk cap too: each sandbox
   mounts `ih2-quotafs`, a FUSE file system the daemon serves, under its
   overlay, and a write past the cap fails with ENOSPC.
   *Also done, another way:* `ih2-sandboxd --backend wasm`
   (docs/WASM_BACKEND.md) needs no KVM, no root and no user namespaces,
   which is less than open-daytona asks of a node. Its workload runs on a
   guest kernel of its own, so a host kernel bug is out of its direct reach, and its
   memory is the guest's own size. A pause keeps processes as well as files,
   and with `--snapshot-store` it resumes on any wasm node. It serves the
   same APIs, OCI images, step builds, volumes, disks, network gateway and
   shields, and works in a cluster beside microVM nodes. Its boundary is
   software, Wasmtime with seccomp-bpf and Landlock around each `iu`,
   weaker than a VM's, and the guardrail
   `wasm-backend-is-software-isolation` says so. Still open for it: more
   than one vCPU, `amd64` programs (the guest runs aarch64 only), a host
   other than Linux, and any measurement at open-daytona's scale. Its kept
   figures are a fork in 21 ms at about 28 MiB each (100 forks in 2.1 s) and
   a pause or resume in 60 to 200 ms, all in WSL2 on one workstation.
3. **Slurm.** *Closed in live Slurm `24.11.5` testing (single-host
   namespaced two-node cluster):* the pilot script starts one rootless node
   per allocation task, advertises slot and core budgets, hardens
   digest-keyed shared image caching (`etc/ih2/.image-complete` markers,
   cross-process `.lock-<key>` coordination, stale lock/staging recovery),
   and withdraws capacity on SIGTERM. Verified with unprivileged `tester`
   across two isolated network/UTS Slurm `24.11.5` compute nodes on WSL2
   (`slurm-node[1-2]`, Jobs `23`–`27`, Redis 8.0.2, two control-plane
   replicas) covering two-node `sbatch`, cross-node shared ext4 cache reuse
   (`6.43 s` cold -> `0.017 s` / `1.06 ms` daemon hit, identical inode and
   mtime), drain under load + cross-replica FIFO replacement, `scontrol
   reconfigure`, `scontrol requeue` (`SLURM_RESTART_COUNT` increment),
   real wall-clock `--time=00:01:00 --signal=B:TERM@20` expiry (`33.6 s`),
   and abrupt `SIGKILL` Redis TTL recovery (`6.2 s`, zero leaked cores)
   ([deploy/slurm/README.md](../deploy/slurm/README.md),
   [completion plan](OPEN_DAYTONA_COMPLETION_PLAN.md),
   [check-shared-admission.sh](../tools/check-shared-admission.sh),
   [check-shared-admission-recovery.sh](../tools/check-shared-admission-recovery.sh)).
   Physical multi-host HPC shared-filesystem (NFS/Lustre) validation
   remains site-specific.
4. **A pool-wide FIFO admission queue.** *Closed on Redis + live Slurm
   `24.11.5`:* creates past capacity wait in strict FIFO order across
   Redis-backed control-plane replicas with atomic per-node slot and core
   reservations, immediate `cores_used` sync, queue IDs and retry-in-place
   across both E2B and Daytona 0.x/2.x APIs
   ([docs/ADMISSION_QUEUE.md](ADMISSION_QUEUE.md)). Invalid or impossible
   requests fail fast (`400`/`404`/`422`) before queueing; replica `SIGKILL`
   and node loss reconcile reservations automatically without leaked cores;
   and `/metrics` exposes queue depth, oldest wait, reserved cores and TTL
   expirations. Verified with live Redis unit tests (`13/13`), two-replica
   simulated Slurm pilots
   ([check-shared-admission-recovery.sh](../tools/check-shared-admission-recovery.sh)),
   and mixed E2B + Daytona 0.x/2.x load across two live Slurm `24.11.5`
   compute nodes and two control-plane replicas (Jobs `23`–`25`,
   [completion plan](OPEN_DAYTONA_COMPLETION_PLAN.md)).
5. **Measured at their scale.** *Tooling closed; single-workstation WSL2
   measurements recorded; bare-metal multi-node HPC scale remains
   site-specific:* `crates/ih2-replay` (`ih2-replay` + [replay/](../replay/README.md))
   provides transparent HTTP episode recording (`record proxy`), live sandbox
   history export (`record from-sandbox` across E2B and Daytona 0.x/2.x),
   deterministic corpus generation, high-concurrency async replay with no LLM
   (with `x-ih-queue-ticket` FIFO retries and Prometheus `/metrics` scraping),
   and Markdown/JSON run comparison with CI regression gates. Verified live on
   a single 24-thread WSL2 workstation running two rootless `--backend process`
   nodes, Redis 8.0.2, and two control planes: **204** simultaneously live
   sandboxes (`256/256` ok, `command_rtt` p50 `13.82 ms`, `create_to_ready`
   p50 `9.70 s`) and **1,536/1,536** queued FIFO episodes (`6,144` commands,
   `command_rtt` p50 `7.88 ms`, `0` errors, `0` exit-code mismatches, `0`
   leaked cores; [report](benchmarks/2026-12-18/episode-replay-scale/README.md)).
   Bare-metal 48–96 core multi-node HPC Slurm benchmarking at 1,536
   simultaneously live sandboxes remains site-specific hardware validation
   ([scaling runbook](../replay/README.md#5-scaling-to-1536-concurrent-sandboxes-on-4896-core-hpc-slurm-nodes)).
6. **An agent-native repository.** *Closed:* [AGENTS.md](../AGENTS.md)
   (canonical AI coding agent guide with workspace map, build/test commands,
   pre-PR policy/ontology gates, and engineering invariants),
   [CLAUDE.md](../CLAUDE.md), and Agent Skills under `.agents/skills/`
   ([deploy-ironhypervisor-node](../.agents/skills/deploy-ironhypervisor-node/SKILL.md)
   and [connect-agent-harness](../.agents/skills/connect-agent-harness/SKILL.md)),
   validated in CI by `tools/test-agent-skills.py` alongside
   `tools/check-docs-against-code.py` and `tools/check-no-local-paths.py`.

## Where IronHypervisor is ahead

Per open-daytona's own documentation, it has no inbound ports or preview links,
no Docker in a sandbox, no PTY, no streaming before a command ends, no TLS, no
pause that keeps processes, no fork or snapshots, no hard CPU cap, and a polled
memory limit. IronHypervisor has each of those (GPU sandboxes neither has). It
also has a hardware isolation boundary, the E2B SDK, multi-stage Dockerfiles,
signed policy over running sandboxes, and FIPS builds.
