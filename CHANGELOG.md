# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Renamed
- **HyperMachine is now IronHypervisor.** The crates, binaries, environment variables, HTTP headers, metrics, Helm charts, SDK packages and guest-side paths are renamed in one step, with no aliases: `hm` becomes `ih` (the `ih` CLI, `ih-*` crates, `IH_*` variables), `hv2` becomes `ih2` (`ih2-core`, `ih2-sandboxd`, `ih2-control-plane`, `IH2_*`, `X-Ih2-*`), and `hv1` becomes `ih1`. Inside guests, `hv2.varstore=` becomes `ih2.varstore=` and `/etc/hv2` becomes `/etc/ih2`, so templates and images must be rebuilt. Prometheus metrics move from `hypermachine_*` to `ironhypervisor_*`, and agent ontology operation ids from `hm_*` to `ih_*`. Stored formats keep their old spelling so existing data still loads: the Redis key prefix `hv2:`, the snapshot magic `HV2SNAP`, the ACPI OEM table id `HMMICROV` and the vTPM manufacturer `HMVT`. Managed API keys starting `hm_` keep working; new ones start `ih_`. Cryptographic labels (the audit chain's MAC domain, managed-key seals, volume tokens, secure-boot and shield signatures) and the quotafs on-disk format are unchanged too, so existing audit chains and signatures verify and existing disks mount. Sandboxes are named with `ih.name` and grouped with `ih.compose.*`; the old `hm.*` keys are still accepted from clients and on stored records, so running sandboxes keep their names and private networks. Host state still under the old name (CLI sessions, local VMs, Type-1 state, agent session records, `~/.hypermachine/jobs`) is used from there, with a one-time notice, until it is moved. Nodes and control planes must be upgraded together. [docs/RENAME.md](docs/RENAME.md) has the full mapping and the upgrade steps.

### Added
- **Machines on Windows, run by Windows' own hypervisor stack.** `ih2-sandboxd` on Windows now serves `/machines`: long-lived Linux VMs, each with its own ext4 root disk (`root.vhdx`), created from any template and started through the Host Compute Service. It needs administrator rights or the *Hyper-V Administrators* group, and takes its kernel and `mkfs.ext4` from an installed WSL, with no distribution. Exec, runs, files, published ports, the console, restart policies and `network` (behind the same egress gateway) work as on Linux. A machine can also mount folders the operator offers (`--share NAME=PATH`, `--share-ro`) and, on a node run with `--share-gpus`, use the host's GPUs. A stopped machine's disk can be grown, and snapshotted and restored. Firmware images, and downloading a snapshot's disk or reading its files, are refused for now. See [docs/MACHINES.md](docs/MACHINES.md#on-windows).
- **`ih exec MACHINE -- PROGRAM ARGS...` runs a program in a machine as if it were local.** No shell, standard streams byte for byte with no limit on size or time, the program's own exit code (128 + N for a signal), and 125 with a line starting `ih: exec failed:` when it could not run. Ending the command ends the program and everything it started. It uses a new node route, `POST /machines/{name}/exec/stream`, on Linux and Windows nodes.
- **Guests now have `/dev/stdin`, `/dev/stdout`, `/dev/stderr`, `/dev/fd` and `/dev/shm`.** The guest agent makes them at start when they are missing. Programs told to read `/dev/stdin` failed before. A machine made earlier keeps the agent it was made with.
- **Finished processes no longer pile up in long-lived guests.** PID 1 of the guest image was a shell reading the console, which never cleaned up a process whose parent had died: each stayed as a zombie. It now waits for them, and a console shell that ends is started again. Templates must be rebuilt with the new `init`; existing machines keep theirs.
- **Creating a machine on a busy Windows host no longer fails after a minute.** The short-lived VM that makes the root disk had 60 seconds to answer, and on a host with every processor in use that was sometimes not enough. It now has 3 minutes. Growing a disk gains the same. A VM that stops by itself is reported at once, and the error says when the host may be too busy.
- **A machine whose creator hangs up is still made.** `POST /machines` stopped where it was when its connection closed, as when a client's own deadline passed. The half-made machine kept its name, was in no list and could not be deleted. It is now finished, and is there to be used or deleted.
- **`ih exec` works through a control plane.** It finds the node that holds the machine and carries the program's streams both ways for as long as it runs, with the `machines` scope and the caller's own team, as the other machine routes do. A program that cannot start gives the node's own reason.
- **`infer_fleet --layered` parks inference clones on disk and wakes them.** After a clone answers over COM1, it is paused, written as a layered snapshot, stopped, restored into a new VM from that snapshot, and asked again. A layered snapshot holds only the pages the clone wrote since its restore, over the template's image and the model file the template names. This is the first test of layered snapshots with a file range in them. Measured with Qwen3-0.6B on KVM: 7.8 to 8.1 MiB on disk per parked clone, 28 to 202 ms to park, 43 to 364 ms to wake, and the woken clone answers correctly, both in the process that built the template and in a new one. At that size a thousand idle agents need about 8 GiB of disk and no memory. It refuses `--vsock`, because an open vsock connection is not part of a snapshot.
- **A snapshot's working set is found once and kept beside it.** `ih2_core::snapshot::working_set` saves the pages a restored guest touches first as `<snapshot>.working-set`, and `load` reads them back. Finding them means restoring a scout guest and giving it the first job, which takes seconds for an inference guest, so that cost now falls on the snapshot, not on every fleet launched from it. The file is keyed to the SHA-256 of the snapshot's header bytes. That header holds every vCPU's registers, so a retaken snapshot ignores an old file, and a copied snapshot keeps its own. Ranges are checked against the snapshot's writable regions, so an edited file cannot name other memory, and the file is written atomically. `infer_fleet --reuse` restores an existing `template.snap` instead of booting a new template, and with `--prefault` it scouts only when no working set has been saved. Measured on KVM with Qwen3-0.6B: the working set is 632.8 MiB in 74 ranges and reads back in 0.2 ms, which skips a 2.0 s scout. A two-clone launch went from 5.7 s to 2.5 s wall time, and a retaken snapshot scouted again.
- **An idle inference unikernel costs the host no CPU.** Between questions, a `serve=1` guest used to poll COM1, which exits to the host on every read, and its workers spun waiting for jobs. Each idle clone burned a full host core per vCPU: four idle 1-vCPU clones used 4.00 cores. Now the first processor checks for input with interrupts off and then halts (`sti; hlt`), woken by the COM1 or vsock interrupt (PIC remapped to 0x20; only those two lines open). Workers keep spinning for about a millisecond after their last job, because a token's ~200 jobs come back-to-back, then halt. Before halting they record that in a counter, and a publisher that finds a sleeper sends a wake IPI (vector 0x30) to the others. The guest reports how many tasks ran on the other processors, so parallelism is measured rather than assumed. `infer_fleet --idle S` restores every clone, holds them idle for S seconds and reports the host CPU used. Measured on KVM: four 1-vCPU clones 0.000 cores; two 4-vCPU clones 0.004 cores (2 ms per clone per second); every clone then answered correctly over COM1 and over vsock. With 4 vCPUs, 75% of tasks ran on the three workers.
- **`infer_fleet --prefault` restores inference clones with their working set already mapped.** A scout is restored first and asked one question. The pages it touched (`VM::touched_ranges`: 634 MiB in 71 ranges, the model plus the guest's buffers) are passed to every clone's `VM::launch_from_snapshot_prefaulted`, which maps them with `KVM_PRE_FAULT_MEMORY` before the guest runs. `--twice` asks every clone its question a second time over COM1. The second prefill runs on memory the first already faulted in, so the difference between the two is what faulting cost. Ten interleaved runs per arm, two 1-vCPU clones each, on a host at 100% CPU: the median cold-minus-warm prefill gap fell from 2.4 s to 1.1 s (mean 3.6 s to 1.1 s), and the plain clone had the larger gap in 8 of 10 pairs. Mean restore-to-first-token fell from 7.2 s to 5.8 s. Prefaulting costs 0.2-1.3 s per restore (mean 0.59 s) and a scout run of about 6 s once per snapshot. Noisy host, so treat these as direction, not size.
- **Agents ask inference unikernels through the capability graph.** The new example `ih2-swarm --example unikernel_inference` boots the inference unikernel once and snapshots it at `ready`, then restores `--servers` copies. It starts three agent unikernels, two of which hold `tool:infer`. Each agent's `infer` tool call reaches the broker, which checks the capability when the call arrives. An allowed call is forwarded to a server over vsock as the same `ToolCall` frame, and the server's `ToolResult` is relayed back under the agent's request id. A refused call gets an `Error`, and no server hears of it. The example checks this at the servers, by the prompts their consoles show. On KVM, two servers restored in 36-37 ms. The agents asked at once: alpha got "Paris" from one server and beta got "…blue." from the other, while gamma was refused in 3 ms. `examples/inference` remains the in-host variant.
- **The inference unikernel answers agents over vsock, including when restored from a snapshot.** In `serve=1` mode the guest brings up a vsock device, if the host attached one, before printing `ready`. A `ih2_agent_proto` `ToolCall` frame whose payload is a prompt gets a `ToolResult` with the same id whose payload is the answer, so an agent's call to an inference tool can be routed to it unchanged. Anything else, and any frame over 64 KiB, is refused with an `Error`. The agent guest's driver (`vsock.rs`) is shared: its rings and buffers are now offsets from a base the caller picks (`Vsock::init_at`). The agent guest keeps 2 MiB; the inference guest uses a page-aligned piece of its heap, because its model module lies across 2 MiB. Its page tables map the vsock register page and nothing more. `infer_fleet --vsock` attaches a device to the template and to every clone, asks each clone over it, and checks the reply frame's kind and id. On KVM, four restored clones accepted connections 5-12 ms after restore (31-46 ms after their VMs were created) and answered correctly.
- **The inference unikernel can be snapshotted with its model loaded and restored as a fleet.** With `serve=1` the guest loads its model, starts its processors, prints `ready`, then answers each line it reads from COM1, each with a fresh key/value cache, ending with `done`. The new example `infer_fleet` boots it once, snapshots it at `ready` with a memory image, then restores N copies at once with `VM::launch_from_snapshot`, each asked its own question. Every restored copy maps the image copy-on-write, so the model and everything the guest built from it are shared, and a copy pays only for what it writes. On KVM, four 1-vCPU clones of Qwen3-0.6B restored in 53-416 ms each (a cold boot to `ready` took 1.2-3.1 s) and answered four different questions correctly. They used 9.4 MiB of anonymous host memory each. The snapshot is 82 KB plus a sparse 670 MiB image. Time to first token was the forward pass, not the restore: the guests measured 6.4-12.4 s of prefill on a host at 100% CPU. This is the base for running many agents per host: an agent's marginal cost is what it writes.
- **A Multiboot module is mapped from its file, and on KVM mapped straight into guest RAM.** `MultibootModule::data` is now a `ModuleData`, which derefs to `[u8]` and is built `From<Vec<u8>>`. Callers that construct a module with `data: vec![..]` add `.into()`. `BootSource` maps each module file read-only instead of reading it, falling back to a read if mapping fails. The KVM backend then maps the same file over the module's guest-physical range, `MAP_PRIVATE | MAP_FIXED`, instead of copying it (`KvmVm::map_file_into_guest`). The guest sees what a copy would have given it: the file, then zeros to the page end. Its writes are its own. Pages come from the page cache on first touch and are shared by every VM booting the same file. Resetting guest memory puts anonymous memory back over mapped modules first, so a reset reads zeros there, not the file. Other backends still copy, but once, from the mapping. Provisioning the inference unikernel's 609 MiB model on KVM went from 3.7-4.8 s (1.3-4.5 s after the borrowed regions above) to 8-104 ms in interleaved runs. Time from the host's first call to the model being loaded went from 7.4 s to 0.4 s. On KVM, as for snapshot memory images, a module file must not be truncated or rewritten in place while a VM booted from it runs; replacing it by rename is safe. Copying backends hold the mapping only while provisioning.
- **The inference unikernel enforces what each page is for.** Before, the boot map left all 4 GiB writable and executable: a stray write could change code or the model, the heap could be run, a null pointer read RAM, and the page under the boot stack guarded nothing. Once its processors are up, the guest builds page tables from its own layout. Code is read-and-execute. Constants, the boot code, the model and low memory are read-only. Data, `.bss`, the heap and the local APIC are read-write and never executable. Page zero, the boot stack's guard page, a guard page under each started processor's stack, and everything else are unmapped. `CR0.WP` makes read-only hold in ring 0, and `EFER.NXE` turns on no-execute. Every processor switches: started ones move from their idle loop. `selftest=` tries one forbidden access (null, text, rodata, model, guard, heap-exec), and passing is a page fault with the error code naming the protection. `tools/check-infer-unikernel-kvm.py` runs all six plus an answer; all pass on KVM with four vCPUs. The host runner now tells the guest its vCPU count (`cpus=`). Told how many processors to expect, the guest waits up to a second for each instead of probing for 20 ms; on a saturated host, a probe had missed a vCPU that was slow to start.
- **`ih2-sandboxd --backend process`: E2B and Daytona sandboxes with no VM, no KVM and no root.** Each sandbox is a set of Linux namespaces with `ih2-guest-agentd` as PID 1, rooted in an image shared read-only under its own overlay. OCI images are pulled and unpacked once into that shared layer; the unpacker never writes through a link and strips setuid and setgid bits. Pausing ends the sandbox's processes and keeps its files and shell sessions. Requests that need a VM's memory or devices are refused rather than faked: memory snapshots, fork, standby, checkpoints, machines, 9P volumes and block disks. It is a weaker boundary than a microVM, and the docs and the ontology (`process-backend-shares-the-host-kernel`) say so: a shared kernel, no seccomp filter, no CPU or disk cap, memory enforced only with a delegated cgroup, and loopback-only network. CI runs it end to end through the E2B, envd and Daytona APIs. See docs/PROCESS_BACKEND.md.
- **The inference unikernel uses every processor it is given.** It starts the other vCPUs itself, one at a time: INIT and STARTUP IPIs through the local APIC, then a trampoline copied to 0x8000 that goes from real mode to long mode on the first processor's page tables. The first number that does not answer within 20 ms is the count, so the guest needs no table of processors. Each started processor spins in a pool and takes matrix-row tasks; a job is a generation number and a next-task index packed in one word, so a lagging worker can never run an old task number against a new closure. `cpus=<n>` caps the count. The pool reaches the engine through a new hook in ih2-infer, `Workers` and `set_workers`. That is how a `no_std` embedder supplies threads; under `std` the hook replaces rayon. Verified on KVM: 4 of 4 vCPUs come up and Qwen3-0.6B gives the same answer as on one. It is not yet measured: the host was at 100% CPU from other work, and four vCPUs timed slower than one, which says nothing about the guest.
- **An inference unikernel: one bootable image that holds a model and runs it.** `ih2-infer-unikernel`, a second binary of `ih2-unikernel` (feature `infer`), is the forward pass with no kernel under it: no scheduler, system calls, filesystem or network stack. The model arrives as the first Multiboot module and the prompt on the command line (`n=`, `raw=1`, `int8=1`, then `prompt=` to the end of the line); the answer streams to the serial port. It turns on the AVX and AVX-512 register state the processor offers (`CR4.OSXSAVE`, `XCR0`), so the engine's widest kernels run; takes its heap from the loader's memory map; and times the prompt and the answer with the TSC, whose rate it reads from KVM's clock page rather than calibrating. It is built for `x86_64-ih2-infer.json`, bare metal with the SSE float ABI (the agent guest's SSE-over-soft-float breaks LLVM once `core` is built with it), with `-Z build-std`. `examples/infer_unikernel` in ih2-core boots it on this repository's own KVM backend. Its first run, on one vCPU of a busy host: Qwen3-0.6B answered "What is the capital of France?" with "The capital of France is **Paris**.", the same tokens llm.asm and the host engine produce, at 6.05 tokens/s; 334 ms from entry to the model loaded, most of it building the tokeniser; and 3.27 s of provisioning on the host, which reads the 610 MiB module from disk and copies it into guest RAM. The image is 176,528 bytes unstripped. CI builds it and runs clippy on it. `Tokenizer::decode_bytes` gives a stream the bytes, since one byte-level token can end inside a character.
- **ih2-infer builds with no standard library, for an inference unikernel.** Without its new default `std` feature the crate is `no_std` with `alloc`: `Gguf::from_static` reads a model already in memory (the region a host shares into every guest) and copies nothing, `Model::from_gguf` loads from it, the float functions `core` lacks come from `libm`, and the tokeniser's maps are hashbrown's. Which wide kernels may run is decided by `ih2_infer::cpu::features`, which asks `cpuid` and `xgetbv` directly, so a guest decides as the host does and never uses AVX-512 its kernel has not enabled; a test checks it against the standard library's answer. `tensor::set_quantised_activations` turns the integer products on in code, since a guest has no environment. The scheduler, file mapping and rayon stay behind `std`, and the host build is unchanged. CI's unikernel job runs clippy on the crate for `x86_64-unknown-none` with no standard library.
- **ih2-infer runs Qwen 3.** A GGUF whose `general.architecture` is `qwen3` loads and generates: the keys are read under the file's own architecture, the head size comes from `attention.key_length` when the file gives one (Qwen3-0.6B's heads are 128 wide in a model 1,024 wide with 16 heads, which the old derivation would have sliced as 64), the per-head query and key norms are applied before the rotation, the rotation is the half-split one Qwen's files are written for (and the dozen probing passes at load are skipped for it), an `output.weight` is used when the file has one, and turns end with `<|im_end|>`. Prompts use ChatML with an empty thought, so Qwen 3 answers rather than reasoning aloud. The tokeniser takes the file's `tokenizer.ggml.pre`: Qwen's rules cut numbers into single digits. `crates/ih2-infer/tests/qwen3.rs` checks five strings token for token against the reference tokeniser, and that Qwen3-0.6B answers "What is the capital of France?" with Paris and stops (it skips without `IH2_INFER_QWEN3`). This is the first step towards an inference unikernel to set against llm.asm.
- **A sandbox with no VM, no KVM and no root: the guest agent in namespaces.** `ih2_agent::process_guest::ProcessGuest` (Linux) runs `ih2-guest-agentd` in a layered root of an image and the sandbox's own changes. The agent is PID 1 of its own user, mount, PID, IPC and network namespaces, with no capabilities and `no_new_privs`, and takes the process sandbox's cgroup limits and syscall shield when asked. The host reaches it over a Unix socket in an owner-only run directory, and every operation the VM sandboxes' agent serves is served. `stop` ends every process and keeps the files: started again over the same directories, a sandbox finds them as it left them, as open-daytona's does. A shared host kernel is a weaker boundary than a VM's or gVisor's, and the module says so. `crates/ih2-agent/tests/process_guest.rs` starts the real agent, runs commands and file operations, stops it and starts it again, as root and as an unprivileged user. CI's containment job runs it and fails if it skips. Two starts, the operations and two stops took 0.28 s on WSL2.
- **A process sandbox rooted in an image, with its changes kept apart.** `FilesystemPolicy::Layered` roots a workload in an image directory, shared read-only, under a directory of this sandbox's own changes: overlayfs, mounted from inside the workload's user namespace, so an unprivileged user needs no helper (Linux 5.11 or later). Writes and deletions land in the changes, and a second run over the same directories finds them. Host paths come in only by `binds`, at paths of the caller's choosing, read-only unless marked writable. `/dev` is the sandbox's own: a small tmpfs with the host's `null`, `zero`, `full`, `random`, `urandom` and `tty`, a private devpts and a `/dev/shm`, and no disk or `/dev/kvm`. The host makes missing mount points in the changes, which the workload wrote on an earlier run. So any symbolic link on the way to a mount point is refused rather than followed; a test plants one. This is the root for the rootless backend (docs/OPEN_DAYTONA_PARITY.md, gap 2). Tested as root and as an unprivileged user.
- **`ih --version` names the commit it was built from**, as in `ih 1.2.0 (37ea91e5)`. Before, a build with the `isolateProcesses` bug below and the build that fixed it both said `ih 1.2.0`. It is the commit checked out when the build ran, and uncommitted changes are not noted. For a build from a source archive, set `IH_BUILD_COMMIT`; with neither, the version shows the release alone.
- **The guest agent on a Unix socket, for sandboxes with no VM.** With `IH2_AGENT_UNIX=<path>` set, `ih2-guest-agentd` listens on that Unix socket (owner-only, mode 0600) instead of vsock. As PID 1 of a namespace it forks: PID 1 reaps every orphan and passes SIGTERM, SIGINT and SIGHUP on, and its child is the agent, so the agent's own waits are never raced. The host reaches it with `GuestAgent::over_unix`. This is the first stage of a rootless backend with no KVM (docs/OPEN_DAYTONA_PARITY.md, gap 2). `crates/ih2-guest-agent/tests/unix_listener.rs` runs the real agent on a socket and as PID 1 of a user and PID namespace; CI's containment job runs it and fails if it skips.
- **Daytona's API on a node: the official `daytona` SDKs, 0.x and 2.x, drive IronHypervisor sandboxes unmodified.** `ih2-sandboxd` serves Daytona's 0.x main API under `/api` and its 2.x one under `/api/v2`, and each sandbox's toolbox under both: create from a template, a registry image (built once into a `daytona-<hash>` template with `--guest-kit`) or a Dockerfile of a single `FROM`; stop and start as pause and resume; exec with both streams, a working directory and variables; sessions whose exports, working directory and (under bash) functions carry from one command to the next, saved in the guest so they survive a pause and a resume elsewhere; background commands read back, their logs over the 0.x WebSocket or 2.x server-sent events; and files (upload, bulk upload and download, info, list, folder, delete). Volumes, GPUs, ports, secrets and build contexts are refused with a clear status, and the lifecycle setters are accepted and not applied, as in open-daytona, whose Apache-2.0 translation layer this ports (`THIRD_PARTY_NOTICES.md`). The main API reaches every sandbox on the node behind the cluster token alone, so it refuses a request the control plane makes for a team; a toolbox serves a team's request only for its own sandbox. Eighteen `node_daytona_*` operations, a `node_daytona` capability and two guardrails describe it in the ontology. `tools/check-daytona-api-kvm.py` drives both protocols on KVM. See docs/DAYTONA.md.
- **Daytona's Dockerfiles of more than `FROM` are built.** A Daytona create or 2.x image whose Dockerfile has steps (`ENV`, `WORKDIR`, `USER`, `RUN` and the rest) is read by the parser `ih build` uses, now its own crate `ih2-dockerfile`, and built once into a template `daytona-<hash>` of its steps: on a node by the node's step builder, through the control plane on one node as the caller's template (under the `templates` scope). A `FROM` that names a template builds on it. A registered 2.x image is checked when it is registered. Several stages, and `COPY` or `ADD` of local files, are 501 (they need a build context; `ih build` does them), and a Dockerfile that does not parse is 400. Both Daytona KVM checks build one and use it from both protocols.
- **Daytona's API on the control plane, with an IronHypervisor API key.** `ih2-control-plane` serves the same 0.x and 2.x routes. The SDKs' `Authorization: Bearer <key>` is accepted as the key on `/api` paths (a session bearer is still the session), under the `sandboxes` scope. Registering an image, or a create that must build one, also needs `templates`: the image is built into the caller's own `daytona-<hash>` template on every node with `--guest-kit` before the sandbox is placed, and the create waits up to 30 minutes. Sandboxes are placed and owned as an E2B create's are; a caller lists and reaches only its team's, and another's reads as 404. Toolbox calls are relayed to the sandbox's node (uploads up to 512 MiB), and the 0.x log WebSocket is answered by the control plane. Eighteen `daytona_*` operations and a `daytona` capability describe it. `tools/check-daytona-cluster-kvm.py` checks it on KVM with two team keys.
- **Shields over jobs: `ih jobs serve --shield-dir` keeps a jobs store's shields, and `ih jobs worker --shield-dir` enforces them on every job (Linux).** A worker runs each job with the trappable system calls trapped, and each call asks the shields in force at that moment, for a sandbox named by the job's id, so a shield loaded or enforced while a job runs reaches it within two seconds. The server serves the same `/shields` routes as ih2-sandboxd, behind the jobs token, so `ih shield --endpoint` works unchanged; the jobs routes now also take the token as `x-api-key`. A worker never writes the registry: it follows it (`ih2_shield::dir::Follower`), checking it again on every read, and refuses one whose log does not extend the last it accepted (a registry put back, or deleted, changes nothing in force), keeping the last good one. Workers write their hits to the shield directory, and `GET /shields/hits` adds them up. System-call rules apply to every job; hook rules to the jobs of a root `--run-as` worker (below). Nine `jobs_*_shield*` operations and a `jobs_shields` capability describe the routes in the ontology.
- **Hook shields over jobs: `ih jobs worker --run-as USER` runs every job as `USER`, and puts the shields' hook rules on each job's cgroup (Linux, root, BPF LSM).** Root sets each job up with no user namespace (its cgroup, namespaces and mounts), and the job's process then empties its capability bounding set, takes the user's uid and primary group, and runs with no-new-privileges, so it can neither write, divide nor leave its cgroup, and holds no capability to touch BPF with. With `--shield-dir` the worker holds a BPF LSM engine and puts every hook rule in force for a job on that job's cgroup alone, before the job starts, through a new `ih2_sandbox::CgroupWatch`; it takes them off when the job ends, follows shield changes every two seconds, and records the kernel's match counts as hits naming the job. A worker that cannot hold the engine says so on start, and a job a hook shield covers then lists "hook shield" as not enforced (a `strict` job does not start). `ih2_sandbox::SandboxSpec` gains `run_as` (a root caller only; uid 0 refused) and `cgroup_watch`. See docs/SHIELDS.md.
- **`ih2_shield::node` and `ih2_shield::dir`: one implementation of a node's shields.** The directory layout, registry restore, attestation key and `/shields` routes moved out of ih2-sandboxd into ih2-shield, behind an `Enforcers` trait for what each service adds (guests for ih2-sandboxd, workers for jobs). `tools/check-ontology-coverage.py` follows routes merged from a library crate.
- **Shields: signed, approved, expiring and measured rules laid over running sandboxes.** A shield refuses chosen system calls (by name and register-value tests on their arguments) or network destinations (CIDR, `*.domain`, ports, protocol), and is added to and removed from sandboxes while they run. It is signed with ML-DSA-87 (IronCrypto), loads only under a key in the node's keyring, and loads in monitor mode, which records matches and refuses nothing. A separately signed directive enforces it; with `--shield-two-keys` that must be another key than the author's, and `--shield-min-monitor` sets how long it must be watched first. Every shield expires within 30 days. Each change is an event in a hash-chained log whose register the node signs over a verifier's nonce. `ih shield attest` checks the signature, the nonce and the log's replay. Process sandboxes enforce syscall rules through a new Linux control, `SyscallShield` (seccomp user-notify, Linux 5.5+; the CI containment job now expects 12 controls). Every VM sandbox's gateway enforces network rules on DNS, at the SYN, and on the name a connection sends. The node serves `/shields` to its operator only, and `ih shield` signs offline. See docs/SHIELDS.md, which also compares shields with OpenAI's Shirudo and states their limits: the attestation key is a file, not a TPM; only system calls in a fixed trappable set can be shielded; and a VM guest's system calls are shielded only with `--shield-guests` (below).
- **Syscall shields in VM guests, opt-in with `--shield-guests`.** The node sends each guest agent the syscall rules in force for its sandbox or machine, and the agent traps them, with the same seccomp user-notify engine, in every program it starts and their children; matches come back into `GET /shields/hits`, checked against the node's own registry. The filter is installed as root without no-new-privileges, so `sudo` and setuid programs still work. It is off by default because it costs every trapped call a round trip to the agent. Only programs the agent starts are covered, and a guest's root can end it by killing the agent: docs/SHIELDS.md lists the limits. An agent from before this release is listed as `unsupported` under `syscallGuests` in `GET /shields`; its sandbox still starts.
- **Hook shields: a shield's `hooks` rules refuse a kernel operation at a Linux BPF-LSM hook.** A rule names a hook from a fixed list (`socket_create`, `sb_mount`, `ptrace_traceme` and others, `ih2_shield_bpf::HOOKS`) and an errno, and refuses that operation whichever system call leads to it. The programs are assembled by hand in the new `ih2-shield-bpf` crate, with no BPF compiler, and are attached only while a rule names their hook. With `--shield-guests` the node sends a guest's hook rules to its agent by a new operation, `SetHookShields`, and the agent applies them to every process in the guest except itself, including ones it did not start. The kernel counts matches rather than recording each call, so a hit in `GET /shields/hits` stands for N matches and adds N to the shield's tally. It needs a kernel with `bpf` in its active LSMs, securityfs, BTF and the function tracer; the stock guest kernel configuration has none of these, so a guest built from it is listed `unsupported` under `syscallGuests`, as is an agent from before this release. `build-kernel.sh --shields` builds a guest kernel with all of them (needs `pahole`), and the new `tools/check-hook-shields-kvm.py` boots it on KVM and checks a `sb_mount` rule end to end: monitored and counted, refused with EPERM when enforced while the agent keeps answering, allowed again when removed; and, against the stock kernel, listed unsupported with nothing refused. A guest's "unsupported" reason (hooks and syscalls) is now the agent's own words, without a "Script error:" prefix. Hook rules apply in VM guests and to the jobs of a root `--run-as` worker (below), not yet to ih2-sandboxd's process sandboxes. Hook rules outlive the guest agent: their maps and links are pinned in bpffs, so a crash or `kill -9` of the agent leaves them in force, and each rule's expiry is enforced by the kernel program itself (a deadline on the boot clock), so a pinned rule still ends on time with no agent; a restarted agent adopts the pins and can lift them. A guest's root can still remove the pins, and a process that is given the dead agent's pid escapes them until they end or are adopted. See docs/SHIELDS.md.

### Fixed
- **An inference server serves every connection, and frames larger than 4 KiB.** Two vsock flow-control bugs. (1) The guest reported one device-wide count of bytes consumed (`fwd_cnt`) on every connection, where the protocol counts per connection. The host computes its window as `buf_alloc - (sent - fwd_cnt)` in unsigned arithmetic, so a connection opened after another had carried data started with a window of zero, and its request never arrived: a server answered only the first agent that connected. The guest now counts each connection separately and starts a new one at zero. (2) While receiving a frame the guest sent nothing, so it never reported the credit it had consumed, and a frame larger than its 4 KiB window stalled. It now sends a `CREDIT_UPDATE` whenever half the window has been consumed unreported. Separately, `infer_fleet` and the `unikernel_inference` broker sent each frame with one call to `VsockDevice::send`, which takes only what the window allows and returns that count, so a large frame was cut off after its first window. Both now send until everything is taken. The broker also gave every agent's first call the same host port, so two agents on one server collided. `infer_fleet --twice` over vsock now asks again on a second connection. Before the fixes, a second connection and a 6,000-byte prompt both timed out. After them, a 5,030-byte prompt is answered, second connections are answered, and two agents share one server.
- **A worker processor in the inference unikernel can take an interrupt or a fault.** Workers boot through the SMP trampoline and stay on its GDT, where the 64-bit code segment was `0x18`. Every IDT gate names `0x08`, which in that GDT was the 32-bit code segment. A worker's first interrupt therefore ran 64-bit code as 32-bit code and triple-faulted, and a page fault on a worker would have done the same instead of printing a `FAULT` line. The descriptors are reordered so `0x08` is 64-bit code, as in `boot.rs`. Workers also software-enable their local APIC: they come out of INIT/SIPI with it disabled, and a disabled APIC discards fixed IPIs. Without that, a halted worker never woke and the first processor quietly ran every task alone. Neither showed until workers began to halt.
- **A VM restored from a KVM snapshot gets its serial port's registers back.** On KVM, a snapshot captured the in-kernel PIC, I/O APIC, PIT and clock but none of the devices this process emulates. So a restored VM's 16550 came back with every register reset: interrupt enable, line control, divisor, modem control and scratch. A guest that had enabled the receive interrupt and was halted waiting for input was never woken by any, and a Linux guest's serial receive interrupts silently stopped. Snapshots on every backend now save and restore the devices that export their own state (COM1, the I/O APIC model, the PM1 block, the PM timer), as the WHPX and HVF path already did. An older KVM snapshot has an empty device list and restores as it did before. Found when restored inference unikernels, halted between questions, never woke for a question sent over COM1.
- **Booting a Multiboot guest with a large module no longer copies it over and over.** `LoadedBoot::memory_regions_borrowed` and `data_regions_borrowed` built owned copies for Multiboot, and `highest_address`, a bounds check, went through them. So provisioning the inference unikernel copied its 609 MiB model twice before writing it to guest memory once. Each copy was fresh memory faulted in 4 KiB at a time. `MultibootProtocol::prepare_guest_memory_borrowed` now borrows each module's bytes. The data-only form never materialises the kernel's `.bss`, though the `.bss` still takes part in the overlap check. `highest_address` uses the data form. In alternating runs of the two binaries on KVM, provisioning the model went from 5.3-6.4 s to 1.4-2.3 s, with the same bytes in the guest (tested against the owned form).
- **The agent unikernel no longer changes its target's float ABI.** It turned SSE on for the whole crate (`-C target-feature=+sse,+sse2`) over the soft-float `x86_64-unknown-none`. Rust 1.100 warns that this will become a hard error (rust-lang/rust#162235), and it already refuses `#[target_feature]` for SSE on that target, so a future stable release would have failed every build of the guest. The flag is gone and all compiled code is soft-float. The one loop that wanted vectors, the weight sweep, is SSE2 in inline assembly (`mac_sse2`): bytes widened to words, `pmaddwd` against a rolling multiplier, four 32-bit lanes. It saves and restores the eight XMM registers it uses. On every boot that sweeps, the guest checks it against the plain loop over the shared region and over pseudo-random bytes, and panics if they disagree. Extracted verbatim and fuzzed on the host, it agreed over 20,000 random lengths and unaligned starts and a 64 MiB run past the lanes' 32-bit wrap, and the fuzz catches a planted lane-pairing bug. CI now fails the guest's build if the ABI warning reappears.
- **Slave-PIC interrupts were lost two ways in the userspace 8259.** Lowering a slave line dropped the master's cascade (IRQ 2) whenever the slave had nothing *deliverable*, which ignores a request waiting behind a line in service. An IRQ 12 raised again during its own handler was therefore lost once the handler's EOI made it deliverable; the IronOS desktop's mouse saw this and stopped draining its controller. Acknowledging a slave interrupt also cleared the cascade outright, losing a second slave request already waiting, such as IRQ 14 behind IRQ 12. The cascade now follows the slave's unmasked requests after every raise, lower, acknowledge, EOI and mask write. A request held behind an in-service slave line no longer stands in front of master lines 3 to 7 (the serial ports). Three tests cover these cases. Found by the IronOS session by reading the code.
- **The tokeniser cut text around spaces differently from the reference.** A run of spaces before a word was kept whole, where Llama 3's and Qwen's rules give its last space to the word (`a   b` is `a`, `  `, ` b`): the check meant to see what followed the run looked at the run's own last character, which is always a space. And a space before a number went to the number, where both families' rules leave it a piece by itself. Both changed the token ids a prompt reached the model as.
- **A workload in its own PID namespace (`isolateProcesses`) escaped its deadline, never saw the end of its stdin, and hung writing more than 64 KB.** The intermediate process that waits for it held every descriptor it inherited: the pipe std's spawn reads until exec, so the parent's spawn (and with it the deadline and the writing of stdin) waited for the workload to end; and its copies of the stdio pipes. It now closes them all. The process group is made before that fork, so the deadline's group kill reaches the workload, and the workload gets SIGKILL when the intermediate dies, even if it left the group. Four tests in `ih2-sandbox` cover the deadline (also after `setsid`), stdin, and 2 MB on each output stream; the first failed on the old code, the workload running 30 s past a 2 s deadline.
- **The process sandbox was said to use Landlock; it does not.** docs/SECURITY_AUDIT.md and the open-daytona scorecard credited `ih2-sandbox` with Landlock. Its path confinement is a mount namespace and `pivot_root`; Landlock is used only by `ih2-sandboxd`'s jail for the ext4 tools. Both now say so.
- **Two rustdoc links in ih2-cluster were broken under `--document-private-items`** (`ClusterStore` in `control/key_api.rs`, `TeamId::template_prefix` in `control.rs`), so the sweep's doc step failed; both now name their full paths.
- **A shield directory others could write was trusted.** A keyring, or the directory holding it, writable by its group or others is now refused, by ih2-sandboxd on start and on `POST /shields/keyring`, and by jobs workers: whoever can change the keyring decides which shields load. A node creating its `--shield-dir` makes it 0700, and holds a lock on it so that two processes never write one registry. A node whose keyring is group-writable (a umask of 002) no longer starts until it is `chmod go-w`.
- **Every program the guest agent ran inherited its vsock listener and the host's connection.** The listener was opened, connections accepted and three descriptors duplicated without close-on-exec, so any program started through the agent could `accept()` the host's next connection on the agent's own port, and one left running in the background kept the port bound after the agent died, so no new agent could start. All are close-on-exec now (`SOCK_CLOEXEC`, `accept4`, `F_DUPFD_CLOEXEC`); found by the hook-shield KVM check, whose restarted agent could never bind.
- **Template builds through E2B's JS SDK could fail with two `COPY`s of the same files, or a slow upload.** The SDK asks for every `COPY`'s upload link at once, and an identical `COPY` shares the hash; the node voided the first link when the second was asked for, so the first upload got 403 and the build stopped. Links for the same scope, template and hash now stand side by side, each single-use. A link also now lasts two hours instead of 30 minutes, past the SDK's one-hour upload timeout.
- **E2B's `Volume.connect()` failed on every volume after tokens were hashed.** The SDK reads the content token from `GET /volumes/{id}`, which had started answering `"token": null`, so it sent no credential. The node now also keeps the token sealed with AES-256-GCM (IronCrypto, under a `.token-key` in the volume root, bound to the volume ID) and `GET` returns it again; the plaintext is still never on disk. A wrong token or a missing volume now answers `401` (one body), which the SDK raises as an authentication error, instead of `404`, which it raised as a missing path. Volumes made while tokens were only hashed answer a null token until rotated.
- **`GET /volumes` on the control plane answered an empty list when no node answered.** A client could not tell "no volumes" from "no node to ask". It now answers 503 when no live node answers 200.
- **`POST /sandboxes/{id}/refreshes` always answered 404.** The control plane relayed it, but no node served the route, so E2B's keep-alive failed on every call. The node now serves it: `{"duration": seconds}` (default 300, 0 to 3600, otherwise 400) moves a sandbox's end to that many seconds from now when that is later than its current end, and never brings it in; 204 on success, with the same 401/403/404 checks as `/timeout`.
- **Team keys and signed-in members got 403 on `/environments` and `/usage`.** The
  key check granted no scope for either route, so only an administrator reached
  them, though the docs describe both as a team's own. `/environments` now needs
  the `sandboxes` scope and `/usage` the `events` scope (`GET` and `HEAD` only),
  both in the `developer` preset. The handlers already keep each team to its own
  environments and usage, and an observer is still refused.
- **`/sandboxes/{id}/network` answered a wrong method with an empty body
  labelled JSON.** The control plane relayed every method to a node that
  serves only `PUT`, so `GET`, `POST` or `DELETE` came back as the node's bare
  405 under `content-type: application/json`. The control plane now refuses
  them itself with a JSON 405 and `Allow: PUT`, after the usual key and
  ownership checks, and sends nothing to the node.
- **The control plane dropped a checkpoint archive's `content-disposition` and
  `x-ih2-archive-skipped`.** Its forward of a sandbox's routes passed on only the
  node's status and `content-type`, so a caller going through the control plane
  could not tell a whole archive from one with entries left out, and got no file
  name. Those two headers now travel with the body, and so does a machine
  snapshot disk download's `content-disposition` (the machine routes' relay
  had the same gap).
- **A snapshot could tear while network or vsock traffic arrived.** Pausing a
  VM parked only its vCPUs; the vsock and network delivery threads kept
  writing receive rings and raising the interrupt line, so a snapshot read
  guest memory, device state and the interrupt controller at different
  moments, and a sandbox restored from it could miss the guest agent's
  traffic. A pause now holds host-to-guest delivery (packets stay queued on
  the host side) and `resume` delivers what was held; standby does not
  hold. Under CPU stress failed creates from a template fell from 3 of 240
  to 0 of 720, on the old-agent and batch-agent images; unstressed, 0 of
  240. See `docs/benchmarks/2026-11-13/restore-loop-kvm`.
- **A sandbox restored from a snapshot could be deaf for good** ("guest
  agent did not answer request 1 in time"). KVM's in-kernel I/O APIC
  latches a raise of a masked edge pin and then swallows every later raise
  until the line is released; the virtio vsock line raised during restore
  could land masked, and the snapshot then carried the latched bit, so
  every restore of it was deaf. `KvmVm::irq_line` now releases a line
  before asserting it. Under CPU stress failed creates fell from 9 of 224
  (and 8 failed template builds) to 3 of 240 (0); unstressed, 0 of 450.
  The remaining 3 are fixed by the entry above. Snapshots taken
  before this fix that already hold the bit are not repaired. See
  `docs/benchmarks/2026-11-13/restore-loop-kvm`.
- **A template COPY holding hard links failed on images with a shell.**
  The COPY's repack moved each file under its destination but left a hard
  link naming its upload path, so the guest's `tar -x -C /` could not find
  it. Links now move with the file they name; a hard link to a file the
  COPY leaves out is an error.
- **A checkpoint archive answered 502 when the guest could not read one
  file** (`/proc/*/clear_refs`, an I/O error). Such a file is now left out
  and counted in `x-ih2-archive-skipped`, as the shell `tar` went on past
  it. Both found by, and verified with, the new
  `tools/check-template-user-owner-kvm.py` and
  `tools/check-agent-batch-failures-kvm.py`, which also show a repository
  and COPY land owned by a non-root template user (uid/gid 1000) on
  shell-free, new-agent and old-agent images. See
  `docs/benchmarks/2026-11-13/template-user-owner-kvm`.
- **Large trees through the guest agent were up to 17x slower than the
  shell.** Each file operation opened its own connection (2-3 ms). A new
  additive `batch` operation runs up to 512 filesystem operations on one
  connection (2 MiB reply cap, files over 256 KiB still written alone);
  repo unpack, template COPY and the checkpoint archive use it, and fall
  back to one operation per connection on an older agent. At 5,000 files
  unpack and COPY are now level with the shell path and the archive about
  2x (was 8x, 8x and 17x); timings taken on a busy host. See
  `docs/benchmarks/2026-11-13/agent-ops-batch-kvm`.
- **Template builds work on a shell-free image.** COPY lays its files in
  through the guest agent (directories, files, symlinks; owner and octal
  `--chmod` per listed path), WORKDIR is made by the agent, USER of a user
  already in `/etc/passwd` runs nothing, and the base environment falls
  back to the agent's own when there is no busybox. RUN steps, a
  non-octal `--chmod`, `--chown user:group`, an owner missing from
  `/etc/passwd` (a bare uid included) and creating a user still use the
  shell, and on a shell-free image fail with a message saying so. A COPY
  with an owner now also sets that user's group, and file times are not
  kept. See `docs/benchmarks/2026-11-13/build-noshell-kvm`.
- **Mounting a sandbox's disk no longer needs a shell in the guest.** A
  new additive guest-agent operation, `mount_block` (only `/dev/vd*`
  devices, only ext4, an absolute target other than `/`), waits for the
  swapped disk's size, drops caches and mounts it; old agents keep the
  `busybox sh` script. `tools/check-block-disk-kvm.py` no longer expects a
  disk sandbox's checkpoint to be refused (it has been supported since
  `check-disk-checkpoint-kvm.py`). See
  `docs/benchmarks/2026-11-13/disk-mount-agent-kvm`.
- **`quinn-udp` 0.5.16** for RUSTSEC-2026-0538 (receive loop can spin after
  a truncated datagram), which failed the Security workflow's audit.
- **Checkpoint archive and freeze no longer need a shell in the guest.**
  Three new additive guest-agent operations (`read_link`, `make_symlink`,
  `signal_process` with named signals only, never pid 1 or the agent;
  protocol still 3) let the node build `.../checkpoints/{name}/archive`
  itself (symlinks kept; devices, sockets and FIFOs counted in an
  `x-ih2-archive-skipped` header; 413 past 64 MiB compressed, 256 MiB read,
  64 MiB per file or 200,000 entries) and stop the reader's programs with
  no `/bin/sh`. A shell-free guest now gets a working archive (was 400)
  and a frozen checkpoint read. A repository's symlinks unpack through
  the agent too; a member written through an earlier symlink in the same
  archive is refused. Old agents keep the shell path. See
  `docs/benchmarks/2026-11-13/agent-ops-archive-kvm`.
- **Node-initiated guest commands now use the guest agent's filesystem
  operations first.** Process listing (`GET /sandboxes/{id}/processes`,
  `GET /machines/{name}/processes`), the unpack of an environment's
  Git/Lit repository, the checkpoint file listing and file read, and the
  desktop screenshot cleanup no longer need `/bin/sh`, `cat`, `tar` or
  `chown` in the guest, so they work on a no-shell image. An agent from
  before the operations (`is_unsupported_op`) still gets the old shell
  command, so responses on images with a shell are unchanged. Checkpoint
  `.../archive` stays on the shell and answers 400 on a no-shell guest;
  opening a checkpoint on one skips the freeze of its programs. See
  `docs/benchmarks/2026-11-13/agent-ops-kvm`.
- **Every CI job failed on rustc 1.100.** Its new unreachable-code lint
  rejected `e.to_string()` on `ThreadRng`'s `Infallible` error in
  `ih2-core` `crypto::fips` (now an irrefutable `let Ok(())`), and its
  clippy flagged index-only range loops in ih2-core (gdb, dirty tracking,
  perf), ih1-arm (vGIC), ih1-core (interrupts) and ih2-context, and a
  needless bool in ih2-cluster; all rewritten as iterators.
- **Guests with no shell broke three more node paths.** Machine boot's
  network setup now adds the egress CA through the agent's file writes
  when `/bin/sh` is missing (and, like the shell path, skips a CA the
  bundle already holds); shell-form exec on such a guest answers 400 with
  advice instead of 500 (sandbox exec points at `argv`; machine exec and
  runs say the route needs a shell); and desktop readiness reads its
  marker file instead of running `/bin/test`. Checked on KVM for sandbox
  exec (docs/benchmarks/2026-11-12/urltrace-noshell-kvm); the machine
  paths are not yet run on a guest.
- **Seven ih2-cluster tests failed on Windows CI with error 10013.** Each
  bound an ephemeral TCP port and then UDP on the same number, but Windows
  reserves port ranges per protocol, so a port free for TCP can be
  forbidden for UDP. The tests now use a port they have bound for both.
- **A sandbox could erase its own first entries from the node's egress record.** The
  record held 512 decisions and dropped the oldest, so a guest making hundreds of refused
  lookups pushed out the entries for what it did first. It now keeps the first 256 and the
  most recent 256. `GET /sandboxes/{id}/network/decisions` gives each entry a sequence
  number `seq` and a time `at` (milliseconds since the epoch), and reports `recorded` and
  `dropped`, so a gap is visible instead of silent. Checked on KVM, 3 of 3 runs
  (`docs/benchmarks/2026-11-11/urltrace-decision-log-kvm`): after 723 recorded decisions,
  the first fetch's entries were still entries 1 to 3, 211 were reported dropped, and the
  URL-tracing driver flagged the record as incomplete.
- **An `allowOut` list alone did not restrict a sandbox on a deny-default node.** Once a
  request configured anything, the policy's default became allow, so a sandbox created
  with only `allowOut: ["example.com"]` could reach any site, and a tenant could turn the
  operator's deny into allow by naming one host. When the operator's default is deny and
  the request gives an allow-list and nothing else, the default now stays deny. Every
  other combination keeps E2B's semantics. Shown on a live guest (case 10 of the URL
  tracing check, 3 of 3 runs).
- Two tests that failed CI for reasons unrelated to the code under test: one scanned the
  shared temporary directory for any new entry, the other matched its marker digits
  anywhere in any process's command line.
- **Standalone VM networking gave a rejoining sandbox an address still in use.** A
  member's address was chosen by counting members, so after any member but the newest
  left, the next to join was given one another member held, and a connection to its
  alias could reach the wrong VM (3 of 7 probes did). It is now the lowest address no
  current member holds. Found by the feature's first check on real KVM
  (`tools/check-standalone-network-kvm.py`, three sandboxes with a disconnect and
  reconnect): the reconnect case failed 3 of 3 runs before the fix and all nine cases
  pass 3 of 3 after it (`docs/benchmarks/2026-11-11/standalone-network-kvm`).
- **The WHPX multi-vCPU IO-APIC timer panic, measured fixed.** The I/O APIC's
  interrupt callback used to deliver via `runtime.spawn` (`vm.rs`), queuing the
  actual WHP interrupt-injection call behind whatever else the tokio runtime's
  worker threads were doing; under host load that could delay a guest's first
  timer tick past its own IO-APIC calibration window, panicking with
  `Kernel panic - not syncing: IO-APIC + timer doesn't work!`. A new
  `HypervisorBackend::request_lapic_interrupt_sync` (default `None`) lets a
  backend answer without the trait's required `async`; WHPX implements it as a
  direct call to the existing synchronous FFI call, and the callback now tries
  it first, only falling back to `spawn` when it answers `None`. Three runs of
  40 two-vCPU boots each (`apic=verbose`), 24 busy host threads,
  `--test-threads=1`: 0 of 120 panicked this way, against 9 of 60, 7 of 28
  (`no_timer_check`) and 8 of 40 (a vCPU-thread priority boost) before it, all
  three of which are documented in `docs/BOAT_COMPLETION_PLAN.md`. One
  unrelated hang (no panic string) in the 120 runs; not claiming that is fixed
  too. The 17 WHPX Linux tests (both fixture runs) and all 2448 `ih2-core`
  unit tests still pass. NOT VERIFIED: more than three batches of 40; HVF (no
  sync override exists for it); any effect in CI (no kernel fixture there).

### Changed
- **All TLS runs on IronCrypto, TLS 1.3 only, with post-quantum key exchange first; `ring` and AWS-LC are gone.**
  - **The provider.** Every rustls server and client config, and every reqwest client, takes `ih2-tls`'s provider. It is `ic-rustls`, IronCrypto's rustls provider; IronCrypto went from 0.2 to 0.11 for it.
  - **Key exchange.** The hybrids SecP384r1MLKEM1024, X25519MLKEM768 and SecP256r1MLKEM768 are offered ahead of P-384, X25519 and P-256. A TLS 1.3 peer with only classical groups still connects.
  - **TLS 1.2 is refused.** This holds everywhere, including the sandbox egress relay and `ih2-urltrace`. So a guest whose only client is TLS 1.2 (BusyBox 1.37 `wget`) cannot use secret substitution, and TLS 1.2-only upstream servers cannot be reached through the relay.
  - **The FIPS build.** It now drops ChaCha20-Poly1305, X25519 and X25519MLKEM768, and `--fips` puts IronCrypto in approved mode after its self-tests. It no longer claims a CMVP-validated module: IronCrypto has no certificate. See docs/FIPS.md.
  - **Builds and licensing.** No crate builds C or needs CMake or Go for TLS. The FIPS build's open licensing question about AWS-LC's OpenSSL license is gone with it.
  - **Other crypto moved too.** The egress relay's interception certificates, the control plane's test CAs, the node's workload-identity JWTs (ES256) and the cloud registry logins (HMAC-SHA256, RS256) all moved from `ring` and rcgen's `ring` backend to IronCrypto, through `ih2_tls::certs`.
  - **Key checks.** `ih2_tls::keys_match` checks a certificate against its key by signing and verifying, since IronCrypto's keys do not report a SubjectPublicKeyInfo to rustls.
  - **The CI gate.** The FIPS job fails if any feature of any crate brings `ring` or AWS-LC back.
  - **Not measured.** Throughput was not measured.
- **A conversation's key/value cache holds half floats, so an agent costs half as much to keep.** `ih2_infer::Session` stored every key and value as an `f32`, which is 224 KiB per token for Qwen3-0.6B. The cache is the one part of an agent that cannot be shared with another agent. It now stores IEEE half floats, as llama.cpp does by default: 112 KiB per token. Attention widens one key/value head's positions at a time into scratch held by the worker, not by the agent. The widening runs sixteen at a time with AVX-512 and eight at a time with F16C, both chosen at run time like the other kernels, and falls back to one at a time. `cpu::Features` gains `f16c` for this. A test checks that every one of the 65,536 half bit patterns widens alike on every path. Measured on KVM with the inference unikernel: a parked clone (a layered snapshot) went from 7.8 to 8.3 MiB on disk to 4.6 to 4.8 MiB, and a running clone's private memory from 11.1 to 8.5 MiB. Where the heap is what limits the inference server's context budget, the budget doubles. Answers are unchanged token for token compared with the `f32` cache: three short questions, asked first and again after parking, the first line of a 64-token poem, an answer after a 464-token prompt, and the host `generate` example on two prompts. Speed is the same within noise on a fully loaded host (134 against 144 ms per token on one prompt, 150 against 143 on the other).
- **A snapshot names its boot module's file instead of copying it into the memory image.** On KVM a Multiboot module is mapped into the guest from its file, and an inference guest's module is its model, but a memory image used to copy those pages anyway. Every template was then a copy of the model: on disk, in the time the image takes to sync, and in the page cache, where two templates booted from one model shared nothing. The header now records each such range (`file_ranges`: guest address, length, absolute path, SHA-256 of the bytes, and any pages the guest wrote there, which are still stored in the image), and a restore maps the file there again. Layered snapshots name the same ranges as the snapshot they were restored from. Measured with Qwen3-0.6B Q8_0 (639 MB): the image goes from 685,432 KiB on disk to 60,972 KiB, and taking the snapshot from 1.3 to 2.3 s down to 0.87 to 1.7 s, hash included, on a loaded host. Restored guests answer as before, on 320 to 321 KVM mappings of 2 MiB against 322 when the model was copied. A restore checks the file's digest first and refuses a file that changed (tested by flipping one byte of the model). The check also stops a header naming a host file whose contents its writer did not know. The digest is computed once per process for each file identity (device, inode, size, modification time), so the first restore in a process takes about 0.5 s more, and later ones take nothing extra. A module's file is synced and its unmapped page-cache pages dropped once before it is mapped, so a just-downloaded model is read back in 2 MiB folios rather than the 4 KiB ones its writes left: without that, a clone restored after a fresh copy ran on 123,447 4 KiB mappings. Moving such a snapshot to another host now needs the model at the same path, unchanged. Snapshots without modules, such as Linux sandboxes, are not affected, and older snapshots restore as before.
- **A guest restored from a memory image runs on 2 MiB pages, so its first answer no longer pays for its first touch.** On KVM a restore maps the snapshot's image over guest RAM. That mapping now carries `MADV_HUGEPAGE`, and `write_memory_image` syncs the image and drops it from the page cache. Before, the writes had left the image cached in 4 KiB folios, and every restore reused them. Now the first restore reads it back in 2 MiB folios, and KVM maps it in 2 MiB pages. Measured on a restored Qwen3-0.6B inference guest: 157,003 KVM mappings of 4 KiB became 322 of 2 MiB plus 2,154 of 4 KiB. In interleaved runs, the first answer's prefill went from a median of 3.15 s to 1.84 s, faster in 6 of 6 pairs and the same as the second answer. Prefaulting a working set fell from ~190 ms to ~5 ms, and the slowest of four concurrent clones answered in 7.1–9.7 s rather than 11.5–12.4 s. Sharing is unchanged: a write splits the 2 MiB mapping and copies only the 4 KiB written, so each clone still holds 8.2 MiB of anonymous memory. Taking a snapshot now also waits for the image to reach the disk, so a crash cannot leave a template half-written. That makes snapshotting slower, a cost paid once per template.
- **The agentic ontology describes the fixed behaviour.** Its entries for webhooks (signatures, redaction, delivery state, address checks, 400 answers), scoped keys and roles, tenant binding, image approval and deprecation (409 answers), `ih serve` (loopback by default, key on every route but `/health`, peer-keyed rate limit) and the guardrails that name them now match the code.
- **`ih sandbox vm` prints JSON on every success.** `pause`, `delete`,
  `checkpoint delete`, `network disconnect`, `network delete`, `disk delete`
  (and `volume delete`, `machine delete`) printed nothing; each now prints one
  small object (`{"deleted": ID, "kind": ...}`, `{"sandboxID": ID, "status":
  "paused"}`, and so on; `{"status": "ok"}` for any other empty reply), and a
  reply with a body is printed as before. `exec` and `checkpoint cat` still
  print raw bytes. `disk inspect` and `disk delete` take a disk's name as well
  as its ID. An API error with an empty body names the method and path, and a
  404 says the route may need a control plane. Scripts that relied on empty
  stdout from these commands see a JSON line now.

- **`enable_gpu` on a VM is refused instead of ignored.** The flag was accepted by
  the REST API, gRPC, the MCP `vm.create` tool (`gpu_enabled`) and
  `AgentVMBuilder::enable_gpu`, and nothing read it: a caller asking for a GPU VM got
  a VM with no GPU and no error. `VM::new` and `VM::new_with_backend` now return a
  configuration error when it is set. The schemas say so, and `docs/gpu.md` is
  rewritten to describe what GPU code exists (host-side VFIO, a software `wgpu`
  device) and what does not.
- WHPX's synchronous interrupt request answers with an error when the partition is
  gone, instead of falling back to a spawned task that could only log the same
  failure on every timer tick after shutdown.
- **Code that reported success without doing the work now refuses.** None of it was
  reachable from a running guest on KVM or WHPX; each returned success for something it
  did not do:
  - HVF (macOS): an MMIO exit was reported with zeroed data and no instruction decode,
    `kick_vcpu` was a silent no-op, an interrupt for an unknown vCPU was accepted, and
    more than one vCPU was advertised although no interrupt reached the others. These
    are now errors, and HVF advertises one vCPU. Exception vectors and error codes are
    read from the VM-exit interruption fields, and hypercall arguments from the guest's
    registers. Cross-checked for x86_64 macOS with clippy; NOT run on a Mac.
  - macOS TAP (`ih2-net`): `create` opened a socket, never attached it to utun, and
    returned a device name. It returns an error.
  - SEV and TDX launch "measurements" (a copy of the first 48 input bytes), live
    migration `start`/`complete` (an in-memory queue with no transport), NVMe
    read/write/identify (success with no data moved), the older `devices::virtio::VirtioNet`
    (zero-filled packets), `TapBackend::open`/`send`, the Jaeger, Zipkin and OTLP span
    exporters (buffered, never sent), and container `stop` and cgroup `freeze`.
  - UEFI `reset_system` called `std::process::abort()` on the host process; it returns
    `UNSUPPORTED`.
  - `CpuVendor::detect` always answered Intel on x86_64; it reads CPUID leaf 0.
- CI: six steps that could not fail were found to be hiding real results (Miri fails
  on a KVM test, the security-lint clippy does not compile `ih2-sandbox`, `ih1-boot`
  does not build, the fuzz crate does not
  build, cargo-geiger runs against a virtual manifest, and the SBOM is 134 bytes). They
  are still non-fatal, and their names and comments now say so and say why. (The
  seventh, Gitleaks, is now a real gate; see Security.)

### Added
- **`ih sandbox vm volume rotate VOLUME_ID` rotates a volume's content token.** It posts to `POST /volumes/{id}/token` with the platform API key and prints the volume with its new token; the old token stops working. Sandbox API errors are reported by status and route, as the other volume commands report them.
- **Every HTTP route is now in the agent ontology; the coverage allowlist is empty.** 115 operations: templates and builds, volumes, volume content and disks, environments, webhooks, usage, team telemetry, identity documents, metrics, cluster inventory and the warm pool on the control plane and the node (the node serves ih2-cluster's environments and events routers, which the gate now follows), plus `ih serve`, the MCP HTTP server and `ih jobs serve`. Eighteen new guardrails, each sourced (O7 volume reserve and limits, O8 upload hash, O14 residuals, volume token as the only credential, local servers' auth), and the open-mode guardrails now cover the new routes. `tools/check-ontology-coverage.py` resolves `.merge(other_crate::module::f(..))` (self-test included), which also clears its two "declared but no route found" warnings.
- **ih2-api's own routes are in the agent ontology.** 71 operations in nine capabilities (VM console and exec, image admission, agent sessions, runtime, GPU fabric, VM snapshot records, events and webhooks, health and metrics, `/agentic` discovery and plans), each with its auth, status codes and, where a handler is a stub, simulation or in-memory only, a plain statement of it, and eight guardrails sourced from the security docs. The ih2-api allowlist is empty (174 to 103 overall), and the coverage tool now accepts `.fallback(` after a method handler.
- **The agentic ontology describes sandbox networking, ports, domains, names,
  metrics, logs, events and registration recovery, on the control plane and
  the node.** 28 control plane operations and 22 node operations (egress
  rules and decisions, the TCP/UDP/UDP6/reverse tunnels, public ports, web
  sharing, custom domains, names, private network tags and tunnels, the node's
  local networks, metrics, logs, events, and the pending-registration and
  reconcile routes), with request and response shapes and status codes read
  from the handlers. It records that a node's `/networks` has no owner
  check. Seven new guardrails (egress rules replacing the whole policy,
  public ports, custom domains, web sharing, private-network source trust,
  the reconcile answer's access token, event metadata) and the open-control-
  plane and open-node guardrails now name these routes. The coverage allowlist
  shrinks from 222 to 174 routes.
- **The agentic ontology describes `/machines` and a sandbox's fork,
  checkpoints and snapshots, on the control plane and the node.** Machine
  lifecycle, commands, runs and files, prompts, ports and disk snapshots
  (35 control plane operations in five capabilities, `machine_*`) and the
  node's 45 (`node_machine_*`, which add conversations and the desktop; the
  control plane does not route them), plus `fork_sandbox`, the seven
  checkpoint routes, `snapshot_sandbox` and `list_snapshots` (10 each, in
  `sandbox_fork_and_snapshots` and `sandbox_checkpoints`). Request and
  response shapes and status codes are read from the handlers, including what
  the control plane does and does not pass on (`content-disposition` and
  `x-ih2-archive-skipped` travel; `content-length` does not), its 64 KiB cap on a create body, a create that answers 503
  with the machine already made, and a machine `exec` with no `timed_out`
  flag. Three new guardrails (runs keeping command lines and output,
  coding agents run with the caller's key and `unattended`, a desktop's noVNC
  with no password) and the open-control-plane, open-node, `--proxy-open` and
  shared-snapshot guardrails now name these routes. The coverage allowlist
  shrinks from 322 to 222 routes.
- **The agentic ontology describes the sandbox routes of the control plane
  and the node.** `sandbox_lifecycle` and `sandbox_commands` (control plane,
  19 operations) and `node_sandbox_lifecycle` and `node_sandbox_commands`
  (`ih2-sandboxd`, 20, ids prefixed `node_`) cover create, list, detail,
  delete, connect, timeout, pause, resume, standby, resize, owner adoption,
  node reboot, exec, command history and processes, with request and response
  shapes and status codes read from the handlers. Operations now belong to
  `ih2-api`, `ih2-cluster` or `ih2-sandboxd` through `operation_component`.
  Three guardrails: open nodes (`--allow-unauthenticated`), `--proxy-open`,
  and the command history keeping output; the open control plane guardrail
  now names the sandbox routes. The coverage allowlist shrinks from 361 to 322
  routes; fork, checkpoints, networking, ports, logs and `/machines` remain.
- **The agentic ontology describes the control plane's sign-in and snapshot
  sharing routes, and a CI gate keeps it complete.** `sso_sign_in`
  (`/auth/login`, `/callback`, `/session`, `/guest`, `/logout`, `/cli-token`)
  and `team_template_sharing` (`/templates/{id}/shares[/{team}]`) are modelled
  with request and response shapes, and four new guardrails (open
  `--allow-unauthenticated` mode, non-revocable SSO sessions, guest URLs
  needing a `--guest-domain`, shared snapshots carrying memory). New
  `tools/check-ontology-coverage.py` extracts every axum route from ih2-api,
  ih2-cluster, ih2-sandboxd, ih-cli and ih2-jobs and fails CI if one is
  neither declared (`docs/ontology-operations.json`, kept in sync by a test)
  nor in `tools/ontology-coverage-allowlist.txt`, which can only shrink.
- **The agentic ontology has guardrails, and describes the managed API key
  interface.** `/agentic/ontology` gains a top-level `guardrails` list
  (`id`, `severity`, `title`, `description`, `applies_to`, `condition`,
  `mitigation`, `reference`); tool exports append a warning line to any MCP
  tool a guardrail names. The control plane's `POST/GET /keys`,
  `DELETE /keys/{id}` and `GET /teams/{team}/members` are modelled as the
  `managed_api_keys` capability, with two guardrails for the O12 residuals: a
  Redis user shared by nodes and control planes can revive a revoked key, and
  keys revoked before revocation records existed have no record. See
  `docs/AGENTIC_ONTOLOGY.md`.
- **Keys can be made, listed and revoked through the control plane's API.**
  `POST /keys` makes a key and shows its secret once (`ih_` and 32 random bytes); `GET /keys`
  lists metadata only; `DELETE /keys/{id}` revokes it; `GET /teams/{team}/members` lists a
  team's principals from policy-file and managed keys. Managed keys live in the cluster store
  (memory and Redis, indexed by SHA-256 so a lookup is one `HGET`), never in the policy file;
  a key no policy names is looked up on that request with no cache, so a revocation holds on
  the next request on every control plane, an expired one is 401, and a store error is 503.
  `preset`, `scopes`, `role` and `teamId` are validated by the policy file's own code, and
  lifetime is 60 seconds to 90 days (`--managed-key-max-ttl-secs`). Administrators manage
  any key; a `team-admin` manages only its own team's and cannot escalate (its team,
  member/viewer roles only, no `admin` scope, only scopes it holds, nothing outliving its own
  expiry); everyone else gets 403. Policy-file keys cannot be deleted through it, and a key a
  team-admin made outlives the team-admin that made it. See `docs/API_KEY_ROTATION.md` and
  `docs/TEAMS.md`. A team-admin may name a principal only if no key outside its team, and no
  administrator's key, carries it, since principals are global. Verified: 22 HTTP tests over a
  memory store, the store contract on a real Redis, and `tools/check-key-api-kvm.py` on KVM,
  22 cases in three runs, with two control planes over one Redis (revocation on both, restart,
  expiry, 503 with Redis down). SSO sessions (an administrator member, a team-admin member, the cookie's same-origin rule) are covered by tests
  against a fixture provider, not KVM. A team-admin could name the principal of a signed-in member outside its team
  or an administrator member; that is now refused. Not verified: a real identity provider, more than one node,
  concurrent revokes. See `docs/benchmarks/2026-11-15/key-api-kvm`.
- **A browser seen drawing a machine's desktop.** `tools/check-desktop-browser-kvm.py`
  creates a machine with a desktop on KVM, opens noVNC through its published port in
  headless Chromium, and checks the canvas is the guest's 1280x800, is not blank, matches
  the API's own screenshot (mean difference 0.04 of 255), and that keys typed in the
  browser reach the guest's terminal. Three runs plus a fourth; WebRTC, sound, clipboard,
  recording and the proxy login are not verified. See
  `docs/benchmarks/2026-11-15/desktop-browser-kvm`.
- **Team roles in the key policy file.** `role` accepts `viewer` (an alias of `observer`)
  and `member` (an alias of `operator`), and a new `team-admin`: an operator that can also
  adopt an owner (`POST /sandboxes/{id}/owner`) on a sandbox of its own team. It needs a
  `team_id`, cannot hold the `admin` scope or the `read-only` preset (each rejects the whole
  file), and is never an administrator: another team's sandbox, node routes,
  `/cluster/events` and template builds stay 403. Owner adoption still never transfers an
  existing owner or changes a team. Existing keys behave as before. Checked on KVM, 33 cases
  in three runs; see `docs/TEAMS.md` and `docs/benchmarks/2026-11-15/team-roles-kvm`.
- **API key presets.** A control-plane key policy entry may name a `preset` -- `read-only`
  (inventory; observer), `developer` (sandboxes, templates, volumes, events,
  inventory; operator), `machines` (machines, inventory, events; operator) or `admin` (admin;
  operator) -- that expands to those scopes and that role when the policy file is loaded or
  reloaded. Explicit `scopes` are added to a preset's, except that `read-only` rejects any extra
  scope or `role: operator`; an unknown preset rejects the whole file at start and at reload,
  which keeps the old keys. Entries without a preset are unchanged. Presets live only in the
  policy file: there is still no key-creation API. Checked on KVM in three runs of 25 cases
  (`docs/benchmarks/2026-11-14/key-presets-kvm`).
- **Guest-agent filesystem operations, for guests with no shell.** `list_dir`, `stat`,
  `make_dir`, `remove` and `set_attr` (protocol version unchanged, additive) let the host list,
  inspect, create, delete and chown/chmod guest files without running `/bin/sh`, `mkdir`, `rm`,
  `stat` or `tar` in the guest; `AgentVM` gets matching `*_in_guest` methods. `remove` never
  follows symlinks and refuses `/`. An older agent drops the connection on them, which the host
  reports as `is_unsupported_op` (after confirming the agent is alive) so callers can fall back
  to a shell. Documented in [docs/GUEST_AGENT.md](docs/GUEST_AGENT.md). Tested against
  tempdirs and a scripted channel; not yet run in a real guest, and no route uses them yet.
- **URL tracing in throwaway microVMs** ([docs/URL_TRACING.md](docs/URL_TRACING.md)). For
  following a possibly malicious link without opening it: `tools/urltrace.py URL` runs one
  fresh sandbox per hop, each allowed to reach only that hop's host name, with the new
  `ih2-urltrace` program as the guest's one job (one request, no redirect followed, one JSON
  report: certificate chain and whether it validated, status, headers, next URL, body hash).
  The guest is assumed compromised, so each hop also keeps the node's own record of what the
  sandbox tried to reach, and the driver flags any disagreement. Checked on KVM, 13 cases, 3
  of 3 runs (`docs/benchmarks/2026-11-11/urltrace-kvm`): a sandbox pinned to one name was
  refused another name, another site's address, the metadata address and the host. The
  guest image has no shell: it is a kernel, the guest agent as PID 1 and the tracer, built
  with the new `build.sh --no-busybox`, and the driver runs the tracer through the exec
  API's new `argv` form, which no shell interprets. That image passes 16 cases, 3 of 3
  runs (`docs/benchmarks/2026-11-11/urltrace-noshell-kvm`). Known gaps: it fetches and does
  not render (no JavaScript); no real malicious site has been traced; other node features
  that run a shell in the guest (process listing, builds, and more) do not work with a
  shell-less image.
- **`POST /sandboxes/{id}/exec` takes `argv`**: a program and its arguments run directly,
  with no shell. `cmd` is unchanged; giving both, or neither, is refused.
- **The guest agent can be the guest's init.** As PID 1 it mounts `/proc`, `/sys`, `/dev`
  and `/tmp` and links `resolv.conf` before serving, so an image needs no shell script to
  boot. A node can now create sandboxes from such an image: it installs its egress CA
  through the agent's file operations when the guest has no `/bin/sh`.
- **Standalone-node VM-to-VM networking for sandboxes.** `ih sandbox vm network create|list|inspect|rm|connect|disconnect` joins sandboxes on one node to each other by a DNS alias, with no cluster or mTLS needed -- the gap the existing cluster-only private networking left for a single node. A sandbox's gateway checks its current membership live on every DNS question and connection, so a disconnect or reconnect after boot takes effect at once, with nothing to restart. Dialing a peer goes over its vsock port-forward channel, the same primitive a published machine port already uses, not its virtio-net device. 9 new unit tests on the registry; `ih2-sandboxd`'s existing 117 pass unchanged. NOT VERIFIED against a live guest: this repo has no Linux KVM host to run it on.
- **`ih-tui`, a new terminal dashboard** for Type 2 VMs and sandbox VMs over the same APIs `ih-gui` and `ih sandbox vm` already use; and a Sandboxes tab for `ih-gui`, which previously showed only Type 2 VMs.

### Security
- **An inference server refuses a prompt it cannot hold, before running any forward pass.** The inference unikernel had no bound on prompt length. Every token adds a key and a value to the cache in every layer, 224 KiB for Qwen3-0.6B, so one 64 KiB vsock frame (about 8,000 tokens of a one-word prompt, up to ~16,000 of ordinary text) asked for gigabytes. A failed allocation panics, which halts the server for every agent it serves, and attention over that many positions holds its processor for minutes first. The server now has a context budget: `ctx=N` (default 2,048), capped by the model's trained context and by what half of three quarters of the free heap holds. It is printed as `context  :` at boot. A prompt plus its answer limit over the budget is refused straight after tokenizing: as an `Error` frame over vsock and a `refused  :` line over COM1, giving the token counts. A COM1 line over 16 KiB is refused whole instead of being answered truncated. Measured on KVM: a 65,000-byte prompt (8,137 tokens) was refused 1.3 s after it was sent, transfer included. `infer_fleet --prompt TEXT --expect-refusal` checks this, and a run expecting a refusal of an ordinary question fails.
- **The tokenizer is no longer quadratic in the length of a word.** `ih2_infer::Tokenizer` applied BPE merges by rescanning every pair of a pre-token after every merge and cloning two strings per pair. A pre-token is a whole run of letters, so one 64 KiB word cost minutes of CPU: measured at 0.7 s for 4 KiB, 3.8 s for 8 KiB and 19.1 s for 16 KiB in a release build, or about eight minutes for the 64 KiB that a vsock frame to an inference server can carry. All of that ran on the server's only serving processor, before it could even tell the prompt was too long. Merges now come from a min-heap ordered by rank, then position, over a linked list of symbols, which is O(n log n). Stale heap entries are recognised by the symbol lengths they were pushed with. Tokens are identical: a test compares the new merge with the old loop on 4,000 random words whose rules overlap, chain and tie, and most of those words merge at least twice. Another test checks that a 64 KiB word merges in under 2 s.
- **A sandboxed workload could lift its own memory and process limits.** On the host's network the workload's sysfs shows the whole cgroup tree, and the workload owns its cgroup's files, so it could write `max` to its own `pids.max` or `memory.max`, or move itself into its caller's cgroup. Reproduced with a non-root caller in a delegated cgroup. ih2-sandbox now puts a limited workload in a cgroup namespace rooted at its cgroup, with a user namespace that keeps its own uid when the caller is not root, and gives it a cgroup2 mount of its own. On a hierarchy mounted `nsdelegate` (systemd's default) the kernel refuses both moves. The probe rehearses them and reports memory and process count as unenforced where they are not refused. A root workload can still leave, and a workload can still write the limit files of another cgroup its user owns; see docs/SANDBOXES.md. Where a non-root caller cannot make a user namespace (Ubuntu's default `kernel.apparmor_restrict_unprivileged_userns = 1`) or cgroup2 lacks `nsdelegate`, memory and process count are now reported as unenforced, where before they were applied and could be lifted. New test: `a_workload_cannot_lift_the_limit_it_runs_under`.
- **Any API caller could abort a node with one large number.** `idleTimeout` and an exec's `timeout_secs` overflowed; the first saturates now, the second is clamped to a day, and no guest wait is set past 30 days. A sandbox proxy authentication line with a timestamp of `i64::MIN` also aborted the node before its MAC was checked.
- **A VM's `memory_gb` was not bounded** over REST or MCP, and a large one aborted the server. The schemas' 1 to 4096 is now enforced. An envd file upload whose body stopped after a multipart boundary also aborted it.
- **A guest could abort a node through numbers it reports.** Dropped-output counts, a signal, a snapshot's GPT, file-watch output that is not ASCII, and a `COPY` archive's tar header each reached unchecked arithmetic, slicing or an allocation.
- **9P: a guest could fill the host disk or the node's memory.** Writes into a sparse file skipped the disk reserve; pipelined reads built gigabytes of replies before sending any; directory listings held host files outside the open-file caps. Each is bounded now.
- **A machine's prompts were kept after their runs,** and a conversation's messages without limit. Prompts now go with their runs, and a conversation is sent at most 2 MiB.
- **A GPU reservation's `duration_hours` aborted the API server** when it overflowed; it is 1 to 8784 now. Secret substitution looks a host's bindings up once a request, not once a string, and the opt-in request quota and replay check no longer grow without bound.
- **A guest could hold a node's checkpoint readers indefinitely.** A file read had a timeout per chunk and none overall, so a guest answering a byte at a time kept one of two readers for days. A read now also has its timeout plus its size limit at 256 KiB/s, and stopping a checkpoint's processes has three minutes in all.
- **A virtio chain could name a full-size indirect table in every ring slot.** The specification forbids an indirect descriptor that continues its chain, and it is now refused; accepted, one kick could make the host read and decode gigabytes of guest tables that no byte budget counted.
- **An address opened through an allowed name let a guest reach other names served from it.** Only the TLS SNI was checked, and not if the guest waited out the gateway's 300 ms sniff or sent its ClientHello a byte at a time, so on a shared (CDN) address `allowOut example.com` opened the sites there. The SNI or `Host` a connection starts with is now checked, late or in pieces, with a ClientHello put back together across TLS records; TLS or HTTP that names no one host (no SNI, two `Host`s, a target naming another host) is refused on such an address, which clients that send no SNI will notice. SSH, SMTP and the like go by address as before. This is not isolation between sites sharing an address: later plain-HTTP requests on a connection, domain fronting and encrypted SNI are not seen.
- **TLS header, secret and credential injection did not check the address.** As for plain HTTP, the address connected to must now be one the name resolves to.
- **A guest could start host DNS lookups without limit.** At most 64 are in flight per sandbox, and 256 names are remembered per address.
- **Five ways a guest could abort the node daemon, and every VM on it.** Release builds abort on overflow and panic, and one process hosts every VM. On Windows (WHPX), stepping over an instruction at the top of the address space overflowed; it now wraps as the processor does. A build's `RUN` step that wrote a non-object to `/etc/ih2/image.json` panicked the build's launch settings; it now counts as absent. `/proc/<pid>/stat` numbers chosen to overflow skip that process in a process listing. A checkpoint archive's guest-supplied sizes (a symlink's is not capped) and a reader agent sending more bytes than the file size it claimed could overflow the archive's budgets; the sums saturate, and a guest file read now refuses more bytes than its limit, whatever size the guest claimed. Undeliverable IOAPIC interrupts, which a guest can cause, no longer log a warning each time.
- **A template built by a team was recorded with no team on the node, so every team could start from it and no team could delete it.** A build made for a team (a node reached with the cluster token, since the control plane refuses team keys on builds) was kept as an operator's snapshot. It is now recorded under that team, so only that team lists, starts from and deletes it, and a rebuild by the same team replaces it. A team build whose name another team or an operator holds is refused with 409, where it used to replace that template; administrator and principal builds are unchanged.
- **`ih serve`'s rate limiter kept one entry per client address forever**, so many addresses (an IPv6 range, or a trusted proxy's forwarded ones) grew it without bound. It now tracks at most 10,000 clients: ended windows are dropped first, and while every entry is live a new client is refused until one ends.
- **`ih jobs serve` changed state on GET, and returned a claim token to any reader of a receipt.** `GET /api/v1/jobs` first requeued or failed every running job whose lease had lapsed, so a cache, crawler, retry or prefetcher could change the queue; the REST listing now only reads (the CLI's `ih jobs list` still reaps, and claims reap as before). `POST /api/v1/schedules/{id}/publish` took the horizon from the body's `now_ms`, so a caller could commit occurrences early or skip them; the server's clock is now the only horizon, and a body naming `now_ms` is refused. `GET /api/v1/schedules/{id}/receipts/{scheduled_ms}` returned the claim token, which `POST` needs, so a reader could record a completion as the claimer; a receipt now shows the claim's occurrence and worker only. The token is returned only to the claimer at claim time, so operator recording over HTTP needs it from the claimer's own record.
- **A snapshot or template delete was not checked on the node.** `DELETE /templates/{id}` on a node took no team and checked nothing, so whoever reached it with the cluster token deleted any team's or principal's snapshot or scoped build, and removed it from the shared store for every node. The control plane already refused other teams' names, but did not tell the node the team, so the node could not refuse. The control plane now sends the caller's team with the delete, and the node deletes only what that team may: its own snapshots, or a principal's own scoped templates. Another scope's name is 404, as a missing one is. An administrator's delete (no team) is unchanged, and so is any operator template or build made before scopes: those stay with administrators.
- **A template-build upload token was keyed by files hash alone, and uploads were stored under the hash node-wide, so one team could pre-seed a hash another team's build would `COPY`.** A `GET .../files/{hash}` link is now bound to the caller's scope (its team, or the node's own for an administrator), template and hash, and expires after 30 minutes; a `PUT` to any other template or hash is refused, and the bytes go to the scope the link was issued to. Uploads and cached build steps are stored per scope, so first-writer-wins holds within a scope only and a `COPY` reads its own build's scope. The node records each build's scope at `POST /v3/templates`, and the control plane now forwards a key's team on the template routes (the upload `PUT` still carries none). Uploads already on a node are not migrated: they are no longer found under the new names, so a build re-uploads its files once. Cached build steps of unscoped builds keep their names.
- **A node served its webhooks, usage and block disks to any team, and disks had no team at all.** The node's events, webhook and usage routes read no team, and the webhook and usage handlers treat a missing team as every team's, so whoever held the cluster token listed, read, changed and deleted every team's webhooks and delivery records, and read every sandbox's usage. Block disks (`/disks`, node only) had no team: any caller could list, read or delete another team's disk, and a sandbox could attach it by name. The node now reads the team header the control plane sends, on its environments, events, webhooks, usage and disks routes, as its volumes already did: a team reaches only its own, another team's resource is 404, and a request with no header is an administrator's. A disk made after this is its team's, with an ID derived from the team and the name; a disk made before it has no team and is visible to administrators only. A node without a cluster token refuses the team header.
- **Volume content tokens were stored in plaintext, returned by every `GET /volumes/{id}`, could not be rotated, and a wrong token was distinguishable from a missing volume.** `meta.json` now keeps only the token's SHA-256; volumes written before this are migrated on first read and keep their token. `GET` returns `"token": null`, and the token is shown once, by create and by the new `POST /volumes/{id}/token` (rotate, authorised as `GET`/`DELETE` are; the old token stops working at once). A wrong or missing content token now answers `404` with the same body as a missing volume, where it answered `401`. Deleting a volume renames it out of the namespace first, so a failure part way through removing its files no longer leaves a taken, unlisted name.
- **`ih serve` listened on `0.0.0.0` with no TLS, left every read open without `IH_API_KEY`, and let
  a client evade its rate limit by changing `X-Forwarded-For`.** It now binds `127.0.0.1` by default
  (new `--bind ADDR`). With no `IH_API_KEY`, a non-loopback bind is refused unless
  `--allow-unauthenticated` is passed, which prints a warning. With a key set, every route except
  `GET /health` requires it, not only the six mutating ones. The rate limiter is keyed on the socket
  peer; `X-Forwarded-For` is honoured only from the new repeatable `--trusted-proxy ADDR` peers. It
  is still plain HTTP with no TLS, so expose it only behind a TLS-terminating proxy. Anything that
  reached `ih serve` from another host must now pass `--bind` and either `IH_API_KEY` or
  `--allow-unauthenticated`.
- **`ih2 serve` listened on `0.0.0.0` with no authentication by default, and an API key could not
  be told from any other.** The REST and gRPC servers now bind `127.0.0.1` unless told otherwise,
  and with no API key they refuse to start on any other address unless `--allow-unauthenticated`
  (`server.allow_unauthenticated`) is given, as the node and control plane already did. New
  `--host ADDR` overrides the bind. gRPC, which no key ever covered, now checks the same keys. A key
  in `keys` is still an unscoped administrator, but `scoped_keys` (or `IH2_API_SCOPED_KEYS`,
  `role:tenant:key,...`) gives a key a role (`viewer`: reads only; `operator`: writes except the
  image allowlist, the runtime fleet and the GPU fabric apart from reservations; `admin`) and an
  optional tenant. `permission_middleware.rs` is still installed nowhere: its table leaves most
  routes unmapped and nothing maps a key to a principal, so installing it would have allowed most
  of the API without checking. **Existing deployments listening on `0.0.0.0` with no key will not
  start** until a key or `--allow-unauthenticated` is set.
- **Any tenant could end every tenant's agents, and the tenant was whatever the caller wrote.**
  `POST /api/v1/agents/reap` reaped the whole fleet; it now reaps only the requesting tenant's idle
  agents. A key bound to a tenant now sets `X-Tenant-Id` itself and gets `403 TENANT_MISMATCH` for a
  different one; with no key, or an unscoped one, the header is still the caller's word and is
  documented as trusted only behind a proxy that authenticates.
- **Any caller could cancel any tenant's GPU capacity reservation.**
  `DELETE /api/v1/gpu-fabric/capacity/reservations/{id}` now needs the reservation's tenant (from the
  key, else `X-Tenant-Id`), or an unscoped admin key; anyone else gets `404`. A tenant-bound key
  can no longer create a reservation for another tenant.
- **A revoked or denied image could be approved again, and `deprecate` admitted an image that was
  never approved.** `approve` is now refused (`409`) from `Denied` and `Revoked`, both final for a
  reference. `deprecate` is refused (`409`) unless the image is `Approved` or already `Deprecated`,
  and a deprecated image must now pass the same signature and trusted-signer checks as an approved
  one. Admission by digest refuses a digest if any entry carrying it is denied or revoked; it used
  whichever entry the map yielded first. Still true, and documented: `POST /api/v1/images` records
  every submitted signature as unverified and nothing verifies one, so with the default
  `require_signature` the REST `approve` answers `422` always.
- **The `ih2-api` event webhooks are signed with a real HMAC and no longer a request relay.**
  `X-IronHypervisor-Signature` was a 64-bit `DefaultHasher` of secret and body written as `sha256=<hex>`:
  unverifiable by any receiver and forgeable. It is now `sha256=<hex>` of HMAC-SHA256 (IronCrypto) over
  the exact body bytes, keyed by the webhook's secret, the same form as GitHub's `X-Hub-Signature-256`
  (known-answer test on RFC 4231 case 2, and a test that a delivered header verifies against its
  delivered body). Webhook URLs were unvalidated and redirects were followed, so anyone who could register
  one could make the server POST to its own network (cloud metadata, internal services). Registration now
  answers 400 for a scheme other than http/https or a host that is or resolves to a loopback, private,
  link-local, CGNAT, multicast, unspecified, documentation, benchmarking or tunnel-prefix address (IPv4,
  IPv6, IPv4-mapped); delivery re-checks and connects only to the addresses it checked, so DNS rebinding
  cannot swap one in; redirects are not followed and a system proxy is not used. Operators who need
  internal receivers set `server.allow_private_webhooks` (`ServerConfig::allow_private_webhooks`, default
  off). Custom webhook headers can no longer override `X-IronHypervisor-*`, `Host` or the framing headers,
  and their values (often credentials) are returned as `[redacted]` by the read routes. `failure_count`
  (consecutive failures) and `last_triggered` are now updated, and a non-2xx answer counts as a failure.
- **The shipped deployments now use the per-role Redis users (O12).** The compose file and the
  `ironhypervisor-sandbox` Helm chart no longer give the control plane and the nodes one shared
  `requirepass`. The store gets an ACL file with `ih2-control-plane`, `ih2-node` and `ih2-gateway`
  (default user off), the control plane connects as the first and each node as the second, and a node
  cannot read, delete or rewrite managed keys or their revocation records. Compose writes the file
  with `tools/redis-acl.py`; the chart cannot run Python, so it embeds the table as
  `files/redis-acl-table.txt` and `tools/redis-acl.py --check-file` (run in CI) fails if the copy
  drifts. **Upgrade:** compose now requires `IH2_STORE_CONTROL_PLANE_PASSWORD`,
  `IH2_STORE_NODE_PASSWORD` and `IH2_STORE_GATEWAY_PASSWORD` (`IH2_STORE_PASSWORD` is gone); the chart's
  Secret has `store-password-control-plane`, `-node` and `-gateway` instead of `store-password`
  (an `existingSecret` must carry them), `auth.storePassword` is replaced by `auth.storePasswords.*`,
  and an external store takes `store.url` (control plane) and `store.nodeUrl` (nodes).
- **A Redis error could abort a node.** A Redis server or proxy that answers MULTI with an error (for example an ACL user without `+@transaction`) made redis-rs underflow a counter, and release builds abort on that. Node registration and removal now use EVAL scripts instead of MULTI/EXEC, and clippy forbids `redis::Pipeline::atomic` and `redis::transaction`.
- **A node could undo a key revocation through Redis (O12).** Nodes, control planes and the native
  gateway shared one Redis user, so a node could delete a revoked managed key's revocation record and
  write the old key record back. `tools/redis-acl.py` now prints one Redis 7+ ACL user per role; the node
  user has no access to the managed-key, tombstone or team-telemetry keys, and the default user is off.
  On KVM the node user's `HDEL`/`HSET` are refused (`NOPERM`) and the revoked key stays 401, where the old
  shared user revives it. A deployment that keeps one shared Redis user (the shipped compose and Helm
  charts) is unchanged. See `docs/API_KEY_ROTATION.md` and `docs/benchmarks/2026-11-17/redis-acl-roles`.
- **Template builds by a key with a principal and no team were shared node-wide.** They are now
  stored under that principal's scope; other principals and team keys can neither see, use, rebuild
  nor delete them.
- **The control plane no longer starts open by accident.** With no API key, key file or single sign-on
  configured it refuses to start; pass `--allow-unauthenticated` to run it open as before.
- **A key with a principal and no team saw every team's resources.** Such a key now sees, and acts on,
  only what its principal created: events, webhooks, machines, volumes, snapshots, templates, shares
  and telemetry. It cannot read the cluster event log. Records made before this change are hidden
  from it.
- **A node's sandbox proxy accepted anyone who could reach it.** A node with a cluster token now
  requires each proxy connection to begin with a signed, single-use, time-limited line, which the
  control plane sends. Use `--proxy-open` for the old behaviour.
- **A guest could fill the host disk through a volume.** Growing a volume is refused once its
  filesystem would fall below 5% free (at most 2 GiB) or 1% of inodes (`--volume-reserve-percent`).
  `--volume-max-bytes` and `--volume-max-inodes` add per-volume quotas.
- **The e2fs tools that read guest disks now run confined.** `debugfs`, `e2fsck` and `resize2fs` run
  under Landlock, writing only their scratch directory or image, with resource limits and a timeout.
  A host without Landlock refuses them unless `--allow-unconfined-e2fs-tools` is given.
- **Registry pulls no longer reach internal addresses.** The registry, the bearer realm and every
  redirect must resolve to public addresses, and the connection is pinned to the checked address.
  Use `--allow-private-registries` for a registry on a private network. `--registry-allow HOST`
  restricts pulls to listed hosts.
- **A revoked managed key could be revived by writing its old record back.** Revocation now leaves a
  sealed record that authentication checks.
- **A guest could reach its own node's public address.** Under an allow-default egress policy the
  gateway refused only reserved ranges. It now also refuses the host's interface addresses, read at
  start.
- **One caller could replace another's template-build upload.** Uploads are now published with a hard
  link that refuses an existing name, and are capped at 4 GiB each and 256 files or 64 GiB per node. A
  refused upload is no longer published anyway. `--verify-upload-hash` additionally checks the content
  hash (off by default: E2B's SDK names uploads by a file-list hash).
- **Errors showed clients node URLs and Redis messages.** They are now logged, and clients get a
  generic message.
- **The CLI sign-in callback took any code sent to its port.** `ih sandbox vm login` now sends a
  random `cliState` that the control plane echoes and the CLI requires. A new CLI cannot sign in
  through an older control plane.
- **The webhook address filter missed NAT64, 6to4, Teredo and `198.18.0.0/15`**, and webhooks were
  unlimited. Each team may now have 100.
- **A guest can no longer abort the node through a virtio device.** `ih2-sandboxd` hosts every VM's
  devices in one process built with `overflow-checks` and `panic = "abort"`, so an arithmetic
  overflow reachable from guest memory took down every VM on the host. Fixed in `ih2-core`:
  queue rings are now checked when the driver enables a queue (aligned, sized for the negotiated
  queue, wholly inside guest RAM) and a refusal leaves the queue disabled and sets NEEDS_RESET; all
  ring-address arithmetic is checked; every descriptor's `addr + len` must be guest RAM before a
  device sees it (previously `0xFFFF_FFFF_FFFF_FFFF` in `QUEUE_DRIVER` or a blk status descriptor
  overflowed); drivers may only accept features the device offered, on both MMIO and PCI (an
  unmasked CSUM bit reached `finish_offloaded`, whose 32-bit checksum sum also overflowed on a large
  frame; it now sums in 64 bits and drops an over-limit frame first); and the PCI transport ignores
  a kick before DRIVER_OK as MMIO already did.
- **A guest can no longer make a device do unbounded work per kick.** An `avail.idx` behind the
  device's position read as 65 535 pending chains, each of up to 64 MiB, drained on the vCPU thread
  under the device lock. A queue whose driver has published more chains than the ring holds is now
  stopped, logged once and reported as NEEDS_RESET until reset; a kick serves at most one chain per
  ring slot and a byte budget (blk 256 MiB, net and vsock a full ring of maximal chains); net and
  vsock queues refuse a chain over 256 KiB and 1 MiB (was 64 MiB). Guest-triggered `warn` logs for
  unmapped MMIO, unknown exits and malformed vsock/blk traffic are demoted to `debug` after the
  first few.
- **The secrets scan is now a real CI gate.** `gitleaks/gitleaks-action` exited at "missing gitleaks
  license" on every run, so nothing had ever been scanned. The Security workflow now installs the
  gitleaks CLI at a pinned version, checks the tarball against a hard-coded sha256, and runs
  `gitleaks git --redact --exit-code 1` over the full history with the new `.gitleaks.toml`; a
  finding fails the job, and the SARIF report is uploaded as an artifact. The default rules gave 2,543
  findings over history and none was a real credential (benchmark content hashes, redaction and RFC 7515
  test vectors, doc placeholders); the config allowlists those by exact path, rule and value, and
  history now scans to 0. A planted GitHub token and private key, including one in `docs/benchmarks/`,
  are still caught. See `docs/security/SECRET_SCANNING.md`.
- **A template share could be steered at any other route on a node (path injection).** `PUT` or
  `DELETE /templates/{id}/shares/{team}` put the decoded `{team}` straight into the node URL, so
  `x%2F..%2F..%2F..%2F..%2Fsandboxes%2F{victim}` was resolved to `DELETE /sandboxes/{victim}` and sent
  with the cluster token: any key with the `templates` scope could delete or re-network another team's
  sandbox. `{team}` must now be a team ID (and `.` and `..` are no longer valid team or principal IDs),
  node URLs are built from percent-encoded path segments, and a path the control plane repeats to a node
  as the client wrote it (sandbox, machine and volume routes, tunnels) is refused with 400 if any segment
  is `.` or `..` in any spelling. `tests/request_confinement.rs` drives the traversal at a fake node
  and asserts it receives nothing outside `/templates/{name}/shares/{team}`.
- **Private guest URLs handed a member's sign-in to any domain.** The sandbox is named by the first label
  of a guest URL, and the domain was ignored, so `/auth/guest?url=https://8080-S.evil.example/x` redirected
  a signed-in member to `evil.example` with a handoff its owner could redeem at the proxy for a pass.
  Guest URLs are now `{port}-{sandbox}.{domain}` for a domain given with the new repeatable
  `--guest-domain`, or a bound custom domain; anything else is 400 at `/auth/guest`, and the proxy refuses
  a handoff or a pass for any other host. **`--sso-guest-urls` now fails to start without a
  `--guest-domain`.** See `docs/SSO.md`.
- **A compromised node could make itself an administrator through the shared store.** Managed API keys
  sit in a store nodes can write to, with nothing to say who wrote a record, so a node could add one
  naming the `admin` scope under the digest of its own secret. Each managed key is now sealed with an
  HMAC-SHA256 over every field, under a secret only control planes hold
  (`--managed-key-secret-file`, at least 32 bytes, the same file on every control plane); a record that
  does not verify is refused with 503, is not listed or counted, and an administrator may still remove
  it. **Without the flag managed keys are off:** `/keys` answers 503 and no managed key authenticates.
  **Keys made before this have no seal and stop working.** See `docs/API_KEY_ROTATION.md`.
- **One team could lock every other team out of making keys.** The 1000 managed-key limit was global; it
  is now per team (administrators' team-less keys are one bucket). A stored key record that cannot be
  decoded is skipped and logged instead of failing every listing, count and revocation.
- **`GET /cluster/nodes` showed every node's URLs, signing key and every team's snapshot names to any key
  with the `inventory` scope.** Administrators still get the raw record; everyone else gets each node's
  id, load and version and the templates they may start.
- **The control plane repeated a caller's `Authorization` header to nodes**, including a signed-in
  member's session bearer (`Bearer hms1.`), which a compromised node could replay. It is now repeated only
  to the volume content API, whose bearer is the volume's own token, and never when it is a session token.
- **A template image could write files anywhere on the node's host.** `ih2-sandboxd` unpacked a
  template's cpio onto the host to make a machine's root disk, following symlinks the image itself
  had made: a symlink `a -> /etc/cron.d` and then a file `a/x` wrote `/etc/cron.d/x` as the node's
  user, and a directory entry `a/` (a different key from `a`) after the symlink changed the
  target's mode. Templates come from client-chosen registry images and Dockerfiles. The tree is now
  written by descriptor: each directory is opened from the one above it with `O_NOFOLLOW`, files are
  made `O_CREAT|O_EXCL|O_NOFOLLOW` and their modes set on the descriptor, and any symlink (or file)
  where a directory belongs refuses the whole template. Cpio names are normalised (no trailing
  `/`, no empty, `.` or `..` component, no NUL) so `a` and `a/` are one entry; the scratch tree is
  mode 0700 (guest files keep their modes, setuid included, which `mkfs` needs). The initramfs
  builder now resolves its own placements (`etc/ssl/certs` as a link, `bin -> usr/bin`) through the
  image's links, so what it writes never has an entry below a symlink. The OCI layer unpack and
  the initramfs writer touch no host path: both are in memory.
- **The node's API and proxy listened on `0.0.0.0` with no authentication by default.** A standalone
  `ih2-sandboxd` let anyone who could reach it run commands, read files, create machines, and reach
  every `proxy: true` machine port (noVNC desktops included) by a guessable id. They now listen on
  `127.0.0.1` unless the node has a cluster token or mTLS (cluster mode), when they listen on
  `0.0.0.0` as before. New `--bind ADDR` (both listeners) overrides it; a non-loopback address with no
  token or mTLS is refused at start unless `--allow-unauthenticated` is given, which warns loudly at
  every start; a clustered node that advertises a non-loopback address but would listen on
  loopback is refused. The cluster token guards the API, not the node's proxy port, which the
  control plane reaches without it: keep that port to the control plane. `docs/MACHINES.md` no
  longer implies a node's noVNC is behind a login.
- **Registry content could exhaust the node's memory.** A tar header claiming a 2^40-byte file was
  `Vec::with_capacity`'d, aborting the node; gzip and zstd layers were decompressed with no limit; a
  blob was buffered whole before its size was checked, so a chunked response had no limit; a
  `COPY` upload (up to 4 GiB) was read whole into memory. Layers now stream through a reader that
  fails at 4 GiB unpacked per image (headers counted, shared across layers), 2 GiB per file and 1 000 000
  entries; nothing is sized from a header; blobs and manifests are counted as they arrive; each
  registry request has a time limit (60 s, 10 min for a blob) and the shared HTTP client has a 120 s
  total and 60 s read timeout. A `COPY` upload streams under the same kind of cap (2 GiB, 1 000 000
  members). Whiteouts no longer scan the whole image.
- **A request could panic `build_from_image`.** The digest after `@` in an image reference was
  sliced `[..16]`, which splits a multibyte character, and was used in a file name. The name now
  takes 16 hex digits of a real `sha256:` digest and a hash of anything else.
- **A guest could exhaust the node's file descriptors through 9P, and keep setuid bits on a
  volume.** Fids were unbounded and each open one held a host descriptor in the shared daemon. A
  mount now holds at most 4096 fids and 2048 open files, and the node 16384 open files across all
  mounts, refused with `EMFILE`/`ENFILE` (a refused create makes no file); a directory is listed
  a screenful at a time instead of built whole. Create, mkdir and chmod over 9P, and the volume
  API's create, mkdir, chmod and PUT, no longer store setuid or setgid bits (the sticky bit stays).
- **An image's environment could inject shell into `etc/ih2-env`.** Keys were written unescaped
  (`export {key}=...`); a key that is not `[A-Za-z_][A-Za-z0-9_]*` is now dropped.

## [1.2.0] - 2026-11-09

### Fixed
- **A WHPX guest now sees the hypervisor-present CPUID bit.** The partition exits on CPUID leaf 1 (exit list `[1]` plus the `X64CpuidExit` extended exit, without which the list does nothing); the monitor returns WHP's own result with ECX bit 31 set and steps past the instruction, as the KVM backend already did. Measured on one Windows host: `/proc/cpuinfo` in a real Ubuntu guest lists `hypervisor` 0 times before and once per vCPU after (1 and 2 vCPUs), and the two root-disk tests now assert it (they fail on the old code). The 17 WHPX Linux tests pass before and after; the guest's TSC calibration lines are unchanged. Follow-up on timing (2026-11-09, the two root-disk tests, 1 and 2 vCPUs): interleaved with and without the change, 40 runs each, the median mount time is 1.21 s against 1.23 s. Slow runs happen on both sides and are unexplained: over 92 runs with the change, 3 took 9.5, 16.5 and 120 s (the last is the test's boot deadline: a hang); over 84 runs without it, 1 took 120 s (also a hang). 3 of 92 against 1 of 84 does not tell the two apart, so a boot hang of roughly 1 in 80 exists either way and whether the change alters its rate is NOT known. CAUSE OF ONE HANG FOUND (a 142-run loop of the two root-disk tests, 2026-11-09): the 120 s run was a guest kernel panic at 0.001 s of guest time, `Kernel panic - not syncing: IO-APIC + timer doesn't work!` in `setup_IO_APIC`, on the 2-vCPU guest (the guest's own check that IRQ 0 arrives through the I/O APIC; the PIT tick reaches it through a host task, so a late tick fails the check; that mechanism is inferred from the code path, not shown). With `panic=1` the guest then reboots and the test sees no disk until its deadline. 1 of 142 runs. Not fixed. Reproduced under load (24 busy host threads, the 2-vCPU root-disk test): 5 of 28 and 9 of 60 boots panicked this way without any option. Adding `no_timer_check` from the product code (vm.rs, non-KVM, more than one vCPU) did NOT cure it: 7 of the first 28 boots under the same load panicked (4 of 60 in an earlier round), with the option on the guest's command line; the saved console shows the kernel still ran its timer test (`8254 timer not connected to IO-APIC`, then the Virtual Wire and ExtINT attempts, then the panic). That change was reverted, not shipped. An earlier result of 0 of 88 boots with the option passed through the test's command line (`HV2_TEST_EXTRA_CMDLINE`) is NOT trustworthy: I did not check on those runs that the option reached the guest, and it contradicts this. The cause of the panic and any fix are unknown. Separately, 2 of 142 runs mounted in 7.0 and 9.4 s with no panic (cause unknown), and many runs spend 10-28 s of wall time outside the guest (process start or teardown on this host; the test itself reports 1-2 s). NOT VERIFIED: the vendor leaves 0x40000000 and up (Linux logs no hypervisor name); a Windows guest; anything in CI (no kernel fixture there); more than 2 vCPUs with the bit; HVF.
- **A 2-vCPU WHPX guest snapshotted during boot restores into a guest that finishes booting.** Test `a_two_vcpu_guest_snapshotted_during_boot_still_boots_when_restored` pauses 20, 80, 200 and 500 ms after launch, snapshots, restores into a fresh VM and waits for the initrd's ready marker: all four delays, 3 of 3 runs, one Windows host, not CI. NOT VERIFIED: that an application processor was still waiting for INIT/SIPI at any of those instants (the delays are host time and the state was not read back); more than 2 vCPUs; delays under 20 ms.
- **A WHPX snapshot now carries the vCPU's queued interruption and interrupt shadow.** `VCpuSnapshot::whp_pending` (16 bytes: the pending-interruption register, then the interrupt-state register; `#[serde(default)]`, so older snapshots load and skip it). Unit tests `a_queued_nmi_survives_capture_and_restore` and `an_interrupt_shadow_survives_capture_and_restore` put each into a fresh vCPU, capture, clear, restore and read it back (the cleared read is the control); the 12 Linux snapshot, fork and SMP tests still pass on one Windows host. WHP refuses some combinations, found by running them: an external interrupt cannot be queued on a vCPU that has not run, and the shadow is refused once an NMI is queued; so restore writes the shadow, then the event, and a refused event is logged, not fatal. NOT VERIFIED: an external interrupt in flight in a running guest (only an NMI was queued, in a fresh vCPU); a snapshot with both registers set; `WHvRegisterPendingEvent` (not captured); KVM and HVF are unchanged. FOUND IN CI: once (run on `a69417f5`) a `windows-latest` runner refused a register read on a fresh vCPU with HRESULT 0xC0350005, so `capture_snapshot` failed; the register was not identified. A rerun on a later runner passed both tests (`a05ccbbb`), so it is intermittent and runner-dependent, not reproduced. The tests now skip on that error and print the refused registers; a skip there means they did not run.
- **The WHPX Linux tests can be made to fail instead of skip.** A skipped test passes, so a runner without the kernel fixture reported green having tested nothing. `HV2_REQUIRE_GUEST` now turns every skip in `linux_whpx_boot.rs` (all 45 sites, through one `skip!` macro) into a failure. Checked on one Windows host: unset, 16 of 16 pass vacuously as before; set with no kernel, 16 of 16 fail; set with the kernel and disk, the two root-disk tests pass. NOT DONE: CI does not set it, because CI has no kernel or initrd to fetch yet; nothing in the repository builds the 6.6.52 fixture kernel, so that recipe has to be written or the fixture hosted first.
- **The Ubuntu root now runs the distribution's own init program, not only mounts.** With no initrd the PCI root-disk tests boot `init=/bin/sh -- -c "echo HV2_ROOT_INIT_$((6*7)); ..."` from the mounted root and require the computed `HV2_ROOT_INIT_42` on the console (the command line cannot satisfy it): 3 of 3 runs for 1 and for 2 vCPUs on one Windows host, not CI. NOT VERIFIED: systemd or a login; a writable root; networking in that guest; KVM; HVF.
- **A real Ubuntu 24.04 root filesystem mounts from a virtio-blk disk on PCI, with 1 and with 2 vCPUs, on WHPX.** Tests `a_root_filesystem_mounts_from_a_virtio_blk_disk_on_pci` and `..._with_two_vcpus` boot the 6.6.52 fixture kernel with no initrd against the cloud image's first partition (`root=/dev/vda1 ro`, attached read-only) and wait for `EXT4-fs (vda1): mounted filesystem`: 3 of 3 runs each, about 1.0-1.4 s to the mount, one Windows host, not CI (no fixtures there; both tests skip without `HV2_TEST_DISK`). The initrd is now optional in that test. NOT VERIFIED: booting to the distribution's init or a login (only the mount); the distribution's own kernel and initramfs (the image carries no initramfs); a writable root; level-triggered lines; KVM; HVF.
- **An 8-vCPU WHPX Linux guest can be snapshotted and restored into a fresh VM.** Test `a_second_whpx_vm_with_eight_vcpus_continues_from_a_snapshot` passed 3 of 3 runs (~10 s each) on one Windows host, not CI (CI has no kernel fixture). NOT VERIFIED: more than 8 vCPUs; interrupts in flight at snapshot; level-triggered I/O APIC lines; KVM; HVF still refuses.
- **A Linux guest with 2 vCPUs on WHPX can be snapshotted and restored into a fresh VM.** The snapshot now carries what a multi-vCPU guest needs and a fresh partition starts without: each vCPU's emulated local APIC page (`WHvGetVirtualProcessorState`, state type `InterruptControllerState2`, new FFI), the I/O APIC (programmed redirection entries, register select, level and masked-edge bitmaps; new `export_state`/`import_state`), and the ACPI PM timer's count (a restored timer carries on from it). A vCPU also keeps its activity state: an application processor of a fresh partition is held in startup suspension until an INIT/SIPI, and writing its registers did not release it, so the restored copy ran only the boot processor and never answered (112 s timeout). Verified on the Windows host with kernel 6.6 + busybox: `a_second_whpx_vm_with_two_vcpus_continues_from_a_snapshot` (a fresh VM continues the guest's shell state, answers a `sleep 1` in ~5 s) and `a_two_vcpu_whpx_guest_returns_to_its_snapshot` (same VM), 3 of 3 runs each. Controls: with the local APIC page not restored the fresh-VM test fails (108 s, no answer); with the I/O APIC and PM timer not saved it fails too (112 s), so at least one of those two is needed and which was not isolated; the same-VM test passes even without the APIC page, so it does not discriminate. A fresh VM with 4 vCPUs also continues from its snapshot (`a_second_whpx_vm_with_four_vcpus_continues_from_a_snapshot`, answered in ~4.3-4.5 s, 3 of 3 runs). The ACPI PM1 block (the enable and control registers) is now saved and restored too, covered by a unit test only: the busybox guest used here is not known to write those registers, so no guest test shows the effect. NOT VERIFIED: more than 4 vCPUs, a guest that depends on its PM1 state across a restore, a snapshot taken while an AP has not yet started or is mid-INIT, interrupts in flight at the snapshot (the pending-interruption registers are not captured), level-triggered I/O APIC lines, a disk-backed guest with several vCPUs, repeated runs beyond 10 (the nine multi-vCPU Linux tests whose names contain `vcpu` -- 2/4/8-vCPU boots, two busy loops, the PCI data disk, the state write-back, and the 2- and 4-vCPU snapshot/fork tests -- were run together 10 times on the Windows host on master 2db31952: 10 of 10 runs passed, 90 test executions, no failure; this is one host under varying load from other sessions, and not CI), KVM multi-vCPU snapshots, HVF (still refused with `NotSupported`). These tests need local kernel/initrd fixtures and do not run in CI.
- *(Superseded for WHPX by the entry above.)* The refusal of multi-vCPU snapshots described next now applies only to backends other than KVM and WHPX; the WHPX refusal test was removed.
- **A 2-vCPU Linux guest reads and writes a virtio-blk data disk on PCI.** Test `a_linux_guest_with_two_vcpus_reads_and_writes_a_pci_data_disk` (kernel 6.6 + busybox initrd, local fixtures, not run in CI): the guest writes `DISKMARK-42` to `/dev/vda`, reads it back, and the bytes are in the host's image file. The guest's own `/proc/interrupts` shows the device as `7-edge virtio0` on `IO-APIC` (5 interrupts, all on CPU 0); the kernel logged `can't derive routing for PCI INT A` / `no GSI`, so the device used a legacy edge IRQ, not an ACPI-routed level-triggered line. NOT VERIFIED: level-triggered PCI interrupts through the I/O APIC, a PCI *root* disk (`root=/dev/vda1`) with several vCPUs (needs a distribution initramfs fixture not available here), interrupt delivery to a vCPU other than 0, repeated runs for flakiness (three runs, three passes).
- **A snapshot of a guest with several vCPUs on an emulated local APIC is now refused, not written wrong.** The WHPX snapshot keeps no local APIC, I/O APIC or ACPI PM timer state (the vCPU record's `lapic` is empty), so a 2-vCPU snapshot used to succeed and restore a guest whose interrupt controllers were at reset. `VM::snapshot` now returns `NotSupported` for `vcpu_count > 1` on a non-KVM backend that executes guest code; test `a_snapshot_of_several_vcpus_is_refused_not_written_wrong` (passes on the Windows host; the 1-vCPU snapshot tests still pass). NOT VERIFIED: actually saving and restoring multi-vCPU state (not built), KVM multi-vCPU snapshots, HVF.
- WHPX: a Linux guest with 2 vCPUs now boots to userspace (`tests/linux_whpx_boot.rs`
  `a_linux_guest_with_two_vcpus_brings_both_online`). Five causes, found one after another by tracing the vCPU loop
  and the kernel's `apic=verbose` log:
  (1) the 8259 lost half the PIT's ticks: IRQ0 raised while a request was waiting was absorbed, so a guest counting
  jiffies ran slow against its local APIC timer (100 ticks took 198 ms, now 101 ms; measured once on the dev host with a busy-waiting Multiboot guest. A timing test of this was added and removed: on the CI runner the same 100 ticks took 241 ms, which depends on the runner's nested-virtualization speed, so master CI went red on `f97ceea3`; the logic is covered by deterministic unit tests instead).
  Coalesced ticks (at most 50, none while IRQ0 is masked) are now handed back one per delivery, as KVM's PIT does; this also changes
  single-vCPU guests. (2) No ACPI PM timer existed at the address the tables name (0x408), so Linux calibrated the
  APIC timer against an assumed TSC and then rejected it (`APIC timer disabled due to verification failure`); a
  3.579545 MHz `AcpiPmTimer` makes it report `PM-Timer result ok`. (3) The I/O APIC ignored the redirection entry's
  destination mode: Linux sent the UART (IRQ 4) to logical destination 0x02 (a mask meaning CPU 1) and it was used as
  APIC ID 2, so the interrupt vanished and userspace never printed; the mode now reaches `WHvRequestInterrupt`.
  (4) An edge raised while its I/O APIC pin was masked was dropped; it is now latched and delivered on unmask.
  (5) Nothing answered the PM1 event/control block at 0x400, so ACPI saw every fixed event pending
  (`No installed handler for fixed event - PM_Timer`). Also `interrupts_deliverable` no longer answers "yes"
  unconditionally under APIC emulation (it checks IF, interrupt shadow and the queued slot again); whether that change
  was necessary was not isolated. Verified, Windows host with WHPX, Linux 6.6 bzImage and a busybox initrd: the guest
  prints `hv2-cpus-2-end` from `grep -c ^processor /proc/cpuinfo` (3.7 s to a shell); the 1-vCPU Linux tests
  (boot, snapshot, fork, PCI data disk) and the 14 SMP tests pass; 2438 lib tests; clippy on Windows and Linux.
  CPU 1 also does work: two shell busy loops (200,000 iterations) in the guest took 361 ms against 253 ms for one on 2 vCPUs
  (ratio 1.43), and 469 ms against 258 ms (ratio 1.82) on 1 vCPU as the control (`a_linux_guest_runs_two_busy_loops_in_parallel_on_two_vcpus`,
  fastest of three, one run of the test; the speed-up is real but not perfect). A repeat run measured 215 ms and 216 ms (ratio 1.0), so the ratio varies with host load. A Linux guest with 4 vCPUs also
  boots and reports four processors (`a_linux_guest_with_four_vcpus_brings_all_four_online`, 7 s, two runs). NOT VERIFIED:
  more than 8 vCPUs under Linux (8 vCPUs now boot to userspace and report 8 processors: test
  `a_linux_guest_with_eight_vcpus_brings_all_eight_online`, 3 of 3 runs on the Windows host, 3.5-3.7 s; not run in CI, which has no kernel fixture), true scaling beyond those comparisons,
  several runs for flakiness (each Linux result is one or two runs), level-triggered I/O APIC lines and PCI
  interrupts in I/O APIC mode, a PCI root disk with 2 vCPUs, other kernels or distributions, snapshots of a
  2-vCPU guest, KVM and HVF.
- WHPX, several vCPUs: a vCPU halted in HLT now wakes for 8259 (PIC) interrupts. With the local APIC emulated the
  hypervisor parks a halted vCPU inside its run call, and a vector written to the pending-interruption register did
  not end that, so the PIT tick never arrived (reported by Botnix: 0 HLT exits with 4 vCPUs against 2,432 with one).
  `WhpxVcpu::inject_ext_int` injects the vector and also clears the vCPU's internal halt state; only vCPU 0 takes PIC
  vectors, as on a PC. Tried and rejected: delivering the vector as a fixed interrupt through `WHvRequestInterrupt`
  wakes the vCPU but leaves it in service in the APIC, so a guest that acknowledges only the 8259 gets one tick; an
  ExtInt pending event did not wake it either and stalled Linux earlier. Verified: a Multiboot guest on 2 vCPUs
  remaps the PIC, programs the PIT, `sti; hlt`, and takes five ticks (it took 1 inject then stopped before; one run).
  A Linux guest with 2 vCPUs was NOT fixed by this alone; see the first entry above (2026-11-03).
- A WHPX VM with the I/O APIC (several vCPUs) no longer keeps its partition alive after `stop`: the I/O APIC's
  interrupt callback held the backend strongly, the PIC's line observer held the I/O APIC, and the PIT task kept the
  PIC, so a second VM in the same process failed to map guest memory (`0xC0370008`) until the process ended. The
  callback is now weak. `VM::stop` also keeps kicking vCPUs while it waits for them (a kick only lands while a vCPU
  is inside its run call; whether that was needed in practice is untested). The new SMP tests had been passing
  vacuously in places for this reason, and in CI (parallel test threads) two of them shared one image file; each
  run now has its own file and the tests run one VM at a time.

### Added
- Apple SMC register protocol (`devices/applesmc.rs`, `VM::set_apple_smc_osk`): `AppleSmc` answers the
  System Management Controller's ports 0x300-0x31F (read, write, key-by-index and key-type commands; `#KEY`, `REV`, `$Num` and a
  few plain keys), the same protocol QEMU's `applesmc` speaks. The 64-byte OSK is not in this repository: the operator passes it
  before provisioning, and without it no SMC is present. Verified: 7 unit tests; on WHPX a hand-assembled guest reads the first
  byte of a supplied `OSK0` and `OSK1` through the ports, and a VM with no key gets nothing. NOT VERIFIED: any macOS guest booting
  with it, which keys any macOS version needs, SMC state in snapshots, KVM/HVF.
- WHPX guests can have more than one vCPU (`backends/whpx.rs`, `whpx_ffi.rs`, `tests/whpx_smp_boot.rs`): a
  partition with `vcpu_count > 1` asks Windows to emulate the local APIC in xAPIC mode, so the BSP can start each
  application processor with INIT and SIPI as on hardware, and a Multiboot guest finds an ACPI RSDP (0xF0000)
  and a MADT with one LAPIC per vCPU plus the I/O APIC. A single vCPU keeps the userspace PIC and no APIC, unchanged.
  Verified on this host, three runs of the first test and one of the others: a hand-assembled Multiboot guest with
  4 vCPUs wakes the APs, each writes its APIC ID to shared memory, and the BSP prints `0123`; a second guest scans
  the BIOS area, walks RSDP -> RSDT -> MADT and counts 4 LAPICs; a 1-vCPU guest still runs; the Linux WHPX tests
  still pass. Parallelism measured: every vCPU spins the same fixed loop (2^31 decrements); the whole guest took
  0.61-0.90 s with 1 vCPU and 0.74-0.91 s with 4 over three runs on a 24-thread host, where running in turn would
  take about four times as long (the test takes the fastest of three runs per side and asserts under three times, and only on hosts with at least 8
  threads: single runs on this busy host varied from 1.0x to 2.5x; the fastest-of-three form gave 0.74-0.96 s for
  1 vCPU against 0.80-1.13 s for 4 in three runs). The emulated LAPIC timer fires: a guest arms it
  periodic on vector 0x40, halts, and takes five interrupts through its own IDT (one run, BSP only).
  The I/O APIC is emulated at 0xFEC00000 (`IoApicDevice`, a PIC line observer forwards each raised ISA line to it,
  and `WHvRequestInterrupt` delivers what it routes to the emulated LAPIC): a guest wrote redirection entry 4
  through IOREGSEL/IOWIN, enabled the UART's transmit-empty interrupt, halted, and took vector 0x41 (one run).
  A Linux 6.6 guest with 2 vCPUs (the same ACPI tables are now written on the Linux boot path) finds the MADT and
  I/O APIC and brings CPU 1 up through INIT/SIPI (`smp: Brought up 1 node, 2 CPUs`, one run), but it does NOT reach
  userspace: the kernel reports `APIC timer disabled due to verification failure` and idles at the i8042 probe, so a
  Linux guest with more than one vCPU still does not work. With `apic=verbose` Linux's own calibration succeeds
  (`lapic delta = 1249960`) and its verification then waits 75 jiffies for a timer interrupt that never comes. Bare
  guests show the emulated timer is not the cause: it also fires one-shot, its current-count register falls, and a
  busy-waiting vCPU takes it with Linux's vector (0xEC) and divide (16). Suspect, untested: the vCPU loop's userspace
  PIC injection interfering with the hypervisor's own interrupt delivery (superseded 2026-11-03: the causes were elsewhere, see Fixed). NOT VERIFIED at the time: a Linux guest with more than one vCPU (the emulated APIC stalled a Linux guest
  in idle on 2026-10-21, and the userspace PIC is still wired to vCPU 0 only), more than 4 vCPUs, the I/O APIC beyond one
  edge-triggered pin, level-triggered lines and EOI, the LAPIC timer on an AP or in one-shot or TSC-deadline mode, and snapshots of a multi-vCPU guest.
- WHPX guests can be snapshotted and restored, into the same VM or a fresh one (`backends/whpx_state.rs`,
  `interrupt.rs`, `devices/timer.rs`, `devices/serial.rs`, `vm.rs`): a vCPU's general registers, segments, descriptor
  tables, CR0-4/8, EFER, APIC base, XCR0, x87/SSE registers and 14 MSRs (the TSC, IA32_XSS and the CET user and
  supervisor state among them); the emulated 8259 PIC, 8254 PIT and COM1 UART (new `export_state`/`import_state`,
  saved under the machine-state tag `userspace-pic-pit`; `Device` gained default `export_state`/`import_state`
  and `MachineState` a `devices` list); guest memory through the existing snapshot file. Checked on WHPX with a
  Linux 6.6 guest and the sandbox initramfs, 1 vCPU, 1 run each: (1) pause, read the vCPU state, write it back,
  read again: equal apart from the TSC; (2) set a shell variable, snapshot, change it, restore into the same VM:
  the variable is back and `sleep 1` returns in 1.3 s; (3) snapshot, stop that VM, `launch_from_snapshot` into a
  second VM: the variable is there and the guest answers (`sleep 1` took 4.7-4.9 s of host time with
  `ClockOnRestore::Fresh`, which leaves the new vCPU's TSC as it is, and 1.2 s with `Continue`, which restores it;
  1 run each). Two first attempts at (3) failed and are why the state
  list is what it is: without the UART's registers the copy printed nothing for 111 s (its interrupt enables
  were clear), and without IA32_XSS the guest's XRSTORS of a buffer holding CET state faulted ("Bad FPU state",
  then a panic). The SDK's XMM control-status struct in `whpx_ffi.rs` was 8 bytes where it is 16; nothing used it
  before. `WhpxBackend::save_machine` still refuses on its own (the VM layer holds the PIC, PIT and UART).
  NOT CAPTURED: the XSAVE area (AVX, AVX-512 and other wide vector state), the remaining CET registers (shadow-
  stack pointers other than PL3, ISST), pending-interruption and interrupt-shadow registers, debug registers,
  halted vs runnable, the i8042. Snapshots now also carry every virtio-PCI transport (the three disks and the
  network device, matched by name), not only the PCI vsock. Verified once on this host: a guest wrote a marker to a
  PCI data disk, was snapshotted, and a second VM restored from it read the marker back after the page cache was
  dropped, then wrote a second one that reached the image file. NOT VERIFIED: more than one vCPU, a PCI network
  device or a root disk through a restore, a disk written during the snapshot, fork of many copies, and the sandbox
  daemon on Windows (it still serves no machines).
- Compose accepts `restart: "no"` (and `false`); the other policies are refused with the reason
  (unit-tested only).
- `hm sandbox vm run --network PROJECT`: join a compose project's private network so its services
  resolve by bare name (cluster node with private networks). Checked on KVM (3 of 3 runs).
- `hm sandbox vm run -v NAME:/path`: mount a named volume (created if missing, kept afterwards); host
  directories are refused. Checked on KVM (3 of 3 runs).
- `RUN --mount=type=bind|tmpfs|cache` in `hm sandbox vm build`: the mount lasts for one RUN (a bind
  source is copied in, targets are removed afterwards; a cache is not kept between builds). `secret`,
  `ssh` and `--network` are refused. Checked on KVM (3 of 3 runs).
- `COPY <<EOF /dest` in `hm sandbox vm build`: each here-document is written as a file by a build
  step (no upload); `--chmod`/`--chown` apply. Checked on KVM (3 of 3 runs).
- `hm sandbox vm run -i`: send standard input (to its end, up to 256 KiB) to the command. Checked on
  KVM (3 of 4 runs; the fourth stalled in an unrelated cold-boot case). Not interactive.
- `hm sandbox vm build`: `FROM <earlier stage>` builds on that stage's result. Checked on KVM (a
  chain of three, 3 of 3 runs); the stage's `ENV`, `WORKDIR` and `CMD` carry over (`USER` and
  `ENTRYPOINT` not verified).
- `hm sandbox vm build`: `ADD` of a local tar archive unpacks it into the destination, as Docker
  does; a zip is copied whole. Checked on KVM for tar and tar.gz (build check now 9 cases, 3 of 3
  runs). `ADD` of a URL is still refused.
- `hm sandbox vm build`: `RUN` here-documents (`RUN cat <<EOF > f`, and `RUN <<EOT` as a script).
  Checked on KVM (build check now 8 cases, 3 of 3 runs). `COPY <<EOF` is still refused.
- `hm sandbox vm build`: the `SHELL` instruction (JSON form) for shell-form `RUN`, `CMD` and
  `ENTRYPOINT`. Checked on KVM (build check now 7 cases, 3 of 3 runs).
- `hm sandbox vm compose`: `healthcheck:` (`test`, `interval`, `retries`, `disable`) and
  `depends_on: condition: service_healthy`; `up` waits for the dependency's test to exit 0 and
  fails, taking back what it started, after `retries` failures. Checked on KVM (6 cases, 3 of 3
  runs). `restart:` is still refused.
- `hm sandbox vm run -p PORT`: publish a container port like `docker run -d -p`; the image starts
  detached, the sandbox is kept (`--lifetime`), the public port is printed. 3 cases added to the compose
  ports check on KVM (9 cases, 3 of 3 runs). Fixed on the way: `compose up` with a key that has no
  principal failed at the new network join before reaching the port step; it now skips the network.
- Private VM networks: a sandbox can reach another by its compose service name
  (`web.<project>.hv2.internal`) when both have the same owner, the service label and the project
  tag match, and exactly one sandbox matches. `hm sandbox vm compose up` now joins each service to
  the private network named after the project and sets a `search <project>.hv2.internal` line in the
  guest, so a service reaches a sibling by name (`nc server 8080`). On a node without private
  networks it says so and carries on. Checked on KVM on one cluster node (6 cases, 3 of 3 runs);
  two nodes and UDP are NOT VERIFIED.
- `hm sandbox vm build` builds multi-stage Dockerfiles: `FROM x AS name`, `COPY --from=name|N` of a
  file, a directory or a glob, chains of stages. Each earlier stage is built as a hidden template and
  its files are read out of a sandbox of it and uploaded as a context; no daemon change. Refused by
  name: `FROM` an earlier stage and `COPY --from=IMAGE`. 5 cases, 3 of 3 runs, and the 6-case build
  check 3 of 3 (`docs/benchmarks/2026-10-28/hm-multistage-kvm/`). Failure cleanup of the hidden
  templates is not verified.
- A compose project under `--userns-remap` survives a checkpoint, a restore and a fork (both containers
  running, the volume's data intact): 3 of 3 runs; the first version of the check failed 4 times on a
  mistake in the check itself (`docs/benchmarks/2026-10-28/docker-userns-remap-compose-kvm/`).
- A 128 MiB Docker volume and a 64 MiB bind-mounted file are byte for byte as they were at a checkpoint,
  and a fork has them: a new case in `check-docker-sandbox-kvm.py`, 3 of 3 runs
  (`docs/benchmarks/2026-10-28/docker-big-data-checkpoint-kvm/`).
- Disk checkpoints, three runs in a row each: XFS, Btrfs and ext4 10 of 10 every time (extents shared on XFS
  and Btrfs); a `--disk-slot` node 2 of 3, the failed run an empty read of the guest's counter after a restore,
  likely a race in the check (`docs/benchmarks/2026-10-28/disk-checkpoint-repeat-kvm/`).
- `tools/check-fork-busy-kvm.py`: 560 of 560 forks of a busy or idle sandbox answered; the mid-build fork
  failure did not reproduce without Docker. One cold boot in 14 stalled (both vCPUs halted, timer armed),
  cause unknown (`docs/benchmarks/2026-10-28/fork-busy-kvm/`).
- A published port reached through the node proxy from a second network namespace (veth pair), with
  the namespace's own loopback as a control: `check-docker-sandbox-kvm.py --netns`, 3 of 3 runs
  (`docs/benchmarks/2026-10-28/docker-netns-proxy-kvm/`). One kernel, not a second machine.
- 20 runs of the 18-case Docker check with logs kept: 19 passed; run 11 failed in the mid-build
  fork case (the restored fork never answered on vsock), cause unknown
  (`docs/benchmarks/2026-10-28/docker-flake-chase/`).
- Disk checkpoints on Btrfs (loop-mounted): 10 of 10 cases, and the disk copy shares extents, as on XFS.
  One run (`docs/benchmarks/2026-10-25/disk-checkpoint-reflink-kvm/btrfs/`).
- A fork in the middle of `docker build`: the build finishes in the fork and the parent. 18 cases,
  3 clean runs (9 of 10 runs clean); one run failed in the existing published-port case, cause unknown
  (`docs/benchmarks/2026-10-26/docker-build-fork-kvm/`).
- A checkpoint in the middle of `docker build` with a two-container compose project running: after
  the restore the build finishes by itself and the project is back. 17 cases, 3 runs in a row
  (`docs/benchmarks/2026-10-26/docker-build-checkpoint-kvm/`).
- `--userns-remap` in a sandbox: a container's root maps to uid 100000, and a file it writes is owned
  by that uid on the guest. 16 cases, 3 runs in a row
  (`docs/benchmarks/2026-10-25/docker-userns-remap-kvm/`).
- A `RUN` step that needs the network during `docker build` in a sandbox: it fetched from a
  server on the guest's bridge. 15 cases, 3 runs in a row
  (`docs/benchmarks/2026-10-25/docker-build-network-kvm/`).
- A Docker named volume across a checkpoint and a fork, on real KVM: the data is as it
  was at the checkpoint after a restore, and a fork has it. 14 cases, 3 runs in a row
  (`docs/benchmarks/2026-10-25/docker-volume-checkpoint-kvm/`).
- Disk checkpoints on a `--disk-slot` node: `tools/check-disk-checkpoint-kvm.py --daemon-arg=--disk-slot`,
  10 of 10 cases, one run (`docs/benchmarks/2026-10-25/disk-checkpoint-slot-kvm/`).
- Disk checkpoints on a filesystem with reflinks: `tools/check-disk-checkpoint-kvm.py --work-dir`
  now records whether the checkpoint copy shares extents with the disk. On a
  loop-mounted XFS (`reflink=1`) it did and 10 of 10 cases passed; on ext4 it
  did not and 10 of 10 passed (`docs/benchmarks/2026-10-25/disk-checkpoint-reflink-kvm/`).
  One run each. NOT VERIFIED: Btrfs, a real block device, `--disk-slot` nodes.
- `/dev/kvm` in a sandbox: `build-kernel.sh --kvm` (`tools/guest-image/kvm.fragment`).
  Checked on real KVM on an AMD host, 2 cases, 3 runs in a row
  (`tools/check-kvm-sandbox-kvm.py`, `docs/benchmarks/2026-10-23/kvm-sandbox-kvm/`):
  a program in the guest creates a VM and runs a vCPU to an I/O exit and HLT.
  NOT VERIFIED: Intel hosts, a real guest inside the sandbox, checkpoint or fork with a VM running.
- Docker together with `/dev/kvm` in a sandbox: `check-docker-sandbox-kvm.py --nested`
  runs a nested VM to an I/O exit and HLT from the guest and from a container given
  `--device /dev/kvm`, on a `--docker --kvm` kernel. 14 cases, 3 runs in a row on KVM
  (`docs/benchmarks/2026-10-24/docker-kvm-sandbox-kvm/`). NOT VERIFIED: Intel hosts,
  a real guest OS in the nested VM, a checkpoint with a nested VM running.
- Docker's engine in a sandbox: `build-tools-image.sh --docker docker-X.tgz` and
  `build-kernel.sh --docker` (`tools/guest-image/docker.fragment`: memory cgroups,
  overlayfs, veth, bridge, user namespaces, NAT, iptables raw). The guest uses
  legacy iptables and a `runc-nopivot` runtime, since the root is an initramfs.
  `--compose BIN` adds `docker compose` (the release binary, as a CLI plugin).
  Checked on real KVM, 13 cases, 3 runs in a row (`tools/check-docker-sandbox-kvm.py`,
  `docs/benchmarks/2026-10-23/docker-sandbox-kvm/`), including `docker build` from
  `scratch` and from a pulled `busybox`, a published port reached through the node's
  port proxy, a checkpoint and fork that carry a running container, and a two-service
  `docker compose up` with a volume that outlives `down`, and a checkpoint and fork
  that carry the running project, and `docker compose build` (BuildKit runs `runc` from PATH, so the no-pivot wrapper is now installed as `runc` too), and two projects side by side.
- `build-tools-image.sh --systemd` builds a sandbox template whose first process is
  systemd (Ubuntu 24.04, `tools/guest-image/init-systemd`; `build.sh` takes `--init`).
  Checked on real KVM, 5 cases, 3 runs in a row (`tools/check-systemd-sandbox-kvm.py`,
  `docs/benchmarks/2026-10-23/systemd-sandbox-kvm/`). NOT VERIFIED: Docker,
  `/dev/kvm` in the guest, OCI-built images, other distributions, several nodes.
- A team can share a snapshot with another team: `PUT`/`DELETE
  /templates/{id}/shares/{team}` and `GET /templates/{id}/shares` on the control
  plane. The team shared with lists it and starts sandboxes from it; it cannot
  read, extend, revoke or delete the share (404). Revoking stops new starts at
  once. Nothing is scrubbed from a shared snapshot, so the request must carry
  `acknowledgeContents: true`. The list is kept in the snapshot store and
  survives a node restart. Checked on real KVM through a control plane with three
  teams, 6 cases, 3 runs in a row (`tools/check-snapshot-share-kvm.py`,
  `docs/benchmarks/2026-10-23/snapshot-share-kvm/`). NOT VERIFIED: several
  nodes (the share is sent to each and the store is followed every 2 seconds), a
  node that was down when a share was revoked, and any removal of secrets.
- A machine sends webhooks: `machine.lifecycle.created`, `.started`,
  `.stopped` and `.deleted`, signed as a sandbox's are, to a webhook that names
  them in `events` (one with no list keeps getting sandbox events only) and
  only to the machine's own team's. The payload has `machine_name` where a
  sandbox's has `sandbox_id`; `GET /events/sandboxes` does not list them.
  Checked on real KVM through a control plane with two teams and a loopback
  receiver, 5 cases, 3 runs in a row (`tools/check-machine-webhooks-kvm.py`,
  `docs/benchmarks/2026-10-23/machine-webhooks-kvm/`). NOT VERIFIED: a guest
  that stops by itself or a node restart (no event), snapshots (no event), a
  failing receiver for a machine event, several nodes.
- Compose `ports:` checked on real KVM through a real control plane and
  `hv2-native-gateway` (`tools/check-compose-ports-cluster-kvm.py`,
  `docs/benchmarks/2026-10-23/compose-ports-cluster-kvm/`): `up` reserves the
  container port and prints the public one, a TCP client of it reaches the
  service's listener in the guest, another principal cannot see the
  reservation, `down` closes the port, and a key with no `principal_id` fails
  naming the port and leaves no sandbox. 6 cases, 3 runs in a row. Found on the
  way: a team-scoped key is refused (403) the template build `compose` makes for
  an `image:` service. NOT VERIFIED: UDP/`both` through compose, several nodes,
  more than one published port.
- A sandbox that holds a data disk can be checkpointed by name (it was
  refused with 409). The node copies the disk's image beside the memory file
  while the guest is paused, so the two are of one moment. Restoring makes a
  new disk from the copy (`NAME-restored-NNNNNNNN`), starts the replacement on
  it, and only then swaps, letting go the disk the sandbox held, unchanged;
  a restore that fails deletes the new disk and the sandbox keeps what it had.
  Automatic checkpoints and templates from a sandbox with a disk stay
  refused. Checked on real KVM, 10 cases (`tools/check-disk-checkpoint-kvm.py`,
  `docs/benchmarks/2026-10-23/disk-checkpoint-kvm/`), including a restored
  sandbox checkpointed again and a 1 GiB disk with 400 MiB of data restored
  byte for byte. NOT VERIFIED: a filesystem with reflinks (WSL's ext4 has
  none, so the copies were full), `--disk-slot` nodes, and disks much beyond
  1 GiB. A filesystem with reflinks is now checked: see the entry above.
- Checked on real KVM with Ubuntu 24.04's cloud image (a GPT disk with four
  partitions): a machine's snapshot is listed and archived from its root
  partition without one being named, the archive equal file for file to the
  disk mounted through a loop device, and a partition that is not the root
  filesystem refused. In the same guest, `/dev/kvm` works: a program created
  a VM and ran a toy real-mode program under nested virtualization (AMD host,
  WSL2); sandboxes, whose template kernel has no KVM, have none
  (`tools/check-machine-snapshot-ubuntu-kvm.py`,
  `docs/benchmarks/2026-10-23/machine-ubuntu-snapshot-kvm/`). NOT VERIFIED:
  an Intel host, a larger nested guest.
- `tools/check-team-telemetry-kvm.py --otelcol PATH` runs the team telemetry
  check with the real OpenTelemetry Collector (contrib 0.163.2, bearer-token
  auth) as red's destination: 7 cases pass on KVM, metrics read back from the
  collector, logs and traces accepted
  (`docs/benchmarks/2026-10-23/team-telemetry-otelcol-kvm/`). Usage in the
  push stays a rolling 24 hours: a running total would read the whole,
  never-trimmed ledger on every push.
- Webhook deliveries carry `hv2-signature` (`v1=` HMAC-SHA256 over
  `<timestamp>.<body>`) and `hv2-signature-timestamp`, beside the unchanged
  `e2b-signature` that E2B's verifiers expect. Rotating `signatureSecret`
  keeps the old secret signing too for `overlapSeconds` (a day by default, 0
  for none, a week at most): the header then holds two `v1=` values. See
  `docs/WEBHOOKS.md`. 3 unit tests, one a loopback delivery after rotations,
  one against RFC 4231's vector. NOT VERIFIED: another vendor's verifier,
  and a webhook stored by an older node is read as having no old secret.
- `GET /machines/{name}/snapshots/{id}/archive?path=&partition=` downloads a
  directory of a machine's disk snapshot (`/` for all) as a gzipped tar,
  without booting it: `debugfs rdump` into a scratch directory of the
  node's own, then `tar | gzip`, then the scratch is removed. Links are
  kept; capped at 64 MiB of archive, 256 MiB or 500,000 entries read (413)
  and 3 minutes (504). Routed through the control plane too. Checked on real
  KVM (4 cases, `tools/check-machine-snapshot-archive-kvm.py`) and 2 unit
  tests on a `mkfs.ext4 -d` image. NOT VERIFIED: a partitioned disk image or
  Ubuntu's cloud image (the fixtures are gone), a filesystem that was not
  cleanly unmounted, the archive over 64 MiB, and a non-root node's
  ownership on KVM (a non-root unit-test run passes). The route through a
  control plane and Redis is checked, for its team only
  (`docs/benchmarks/2026-10-23/machine-archive-cluster-kvm/`).
- `--team-git-credential TEAM=PREFIX=VAR` (repeatable): a team's sandboxes'
  own `git` is given the team's credential by the gateway, before the
  node's `--git-credential-in-sandbox` ones; other teams' sandboxes and ones
  with no team never get it, and two teams may hold different tokens for one
  prefix. Held only on the host. Needs a clustered node and a cluster token
  (attribution), and `--network`. Checked on real KVM, 4 cases
  (`tools/check-team-git-kvm.py`, `docs/benchmarks/2026-10-22/team-git-kvm/`)
  and a unit test. Also checked through a real control plane and Redis, the
  team coming from the API key (3 cases,
  `tools/check-team-git-cluster-kvm.py`,
  `docs/benchmarks/2026-10-23/team-git-cluster-kvm/`). NOT VERIFIED: a real
  GitHub or GitLab, and a server-side environment clone (it does not use the
  team's credential).
- A sandbox's own `git` can use the node's `--git-credential` without the
  guest holding it: with `--git-credential-in-sandbox`, the gateway sets
  `Authorization: Basic` on a guest's HTTPS request whose scheme, host, port
  and path prefix are the credential's URL, replacing any the guest wrote
  (new `hv2_net::host_credentials`, `Gateway::set_host_credentials`,
  `mitm::intercept_with`). A look-alike host, another port, a path outside
  the prefix and one that climbs out with `..` or an encoded dot or slash
  get none. It applies to every sandbox on the node, not per team. Checked
  on real KVM with the host's git and curl in the guest, 6 cases
  (`tools/check-git-in-sandbox-kvm.py`,
  `docs/benchmarks/2026-10-22/git-in-sandbox-kvm/`), and 7 unit tests.
  NOT VERIFIED: a real GitHub or GitLab (the server is a Python dumb-protocol
  one), `git push`, the smart protocol, HTTP/2, a credential per team or per
  sandbox, and a Debian-based template (the guest was busybox plus copied
  binaries).
- A sandbox of a size of its own can now be snapshotted into a template
  (`POST /sandboxes/{id}/snapshots`); it was refused. The snapshot keeps the
  size beside its base, in the store record too (`cpuCount`, `memoryMB`,
  absent on older records), and a sandbox started from it is that size; the
  node advertises it at that size for placement. Asking for another size on
  that create is refused, and a template build on such a snapshot is
  refused. Checked on real KVM with the sized-checkpoint script (case 5) and
  a unit test of the record. NOT VERIFIED: a store shared between nodes
  (another node reading the new fields), a control plane placing by the
  advertised size, and a snapshot above 1 GiB.
- A sandbox of a size of its own (`cpuCount`, `memoryMB`, or resized) can now
  be checkpointed, by hand or automatically; it was refused. Its memory is
  written whole, as a pause writes it. A checkpoint records the size it was
  taken at and a restore is at that size, so a sandbox resized after a
  checkpoint is restored to the checkpoint's size and its record updated (it
  was restored at the sandbox's size at the time, whatever the checkpoint
  held); the checkpoint file reader boots at that size too. Checked on real
  KVM in WSL2, 4 cases (`tools/check-sized-checkpoint-kvm.py`,
  `docs/benchmarks/2026-10-21/sized-checkpoint-kvm/`). Still refused: a
  sandbox with a data disk, and making a sized sandbox a template. NOT
  VERIFIED: a checkpoint of a sandbox restored from a sized template, memory
  sizes beyond 1 GiB, and a checkpoint index surviving a node restart (it
  never did).
- A team's telemetry destination ending in `/v1/metrics` is now also sent
  the team's sandbox events (created, paused, resumed, deleted, expired, lost,
  forked) as OTLP logs, to `/v1/logs` under the same operator prefix and
  headers: oldest first, at most 500 a push, once each (a cursor on time plus
  the ids at that millisecond), again after a refused push, and nothing from
  before the destination or the control plane began. Tested against a
  loopback collector (`team_telemetry::tests`, 4 new tests: the path swap, the
  cursor, per-team filtering with oldest-first order and no repeat, retry
  after a 503). NOT VERIFIED: against a real OpenTelemetry Collector or
  backend, a Redis-backed store's event tail across control planes, a team
  with more than 500 new events in one interval under load, and traces or
  command output (not built).
- A team's telemetry destination ending in `/v1/metrics` is also sent a
  span to `/v1/traces` for each sandbox that has ended (created or forked to
  deleted, expired or lost; pauses and resumes as span events; ERROR for a
  loss), once each, kept on a cursor apart from the logs' so one signal's
  failure neither repeats nor drops the other. Tested against a loopback
  collector (3 new `team_telemetry` tests). NOT VERIFIED: a real
  OpenTelemetry Collector or tracing backend, spans inside a sandbox, and a
  sandbox whose start has left the event tail (not sent).
- `GET /sandboxes/{id}/checkpoints/{name}/archive?path=` downloads a
  directory of a sandbox's checkpoint (`/` for everything) as a gzipped tar,
  built in the same reader guest as `/files` and `/file`, so the sandbox and
  the checkpoint are untouched. Modes, owners and symlinks are kept; for `/`
  the kernel's `/proc`, `/sys`, `/dev` and `/run` are left out; at most 64 MiB
  compressed (413). The control plane forwards the route. Verified on KVM
  (WSL2) in a busybox guest: [`tools/check-checkpoint-files-kvm.py`](tools/check-checkpoint-files-kvm.py),
  7 cases, [evidence](docs/benchmarks/2026-10-21/checkpoint-archive-kvm/README.md).
  NOT VERIFIED: GNU tar in the distribution template, an archive over 64 MiB,
  the route through a running control plane, and a machine snapshot's archive
  (not built).
- A Linux guest on a non-KVM backend is told its TSC frequency
  (`tsc_early_khz=`, measured once on the host over 100 ms) unless the command
  line already sets `tsc_early_khz` or `tsc=`. Before, the guest timed its TSC
  against the PIT through port-I/O exits, failed ("Unable to calibrate against
  PIT") whenever the exits were slow, fell back to the tick as its only clock and
  ran at about half speed (a 30 s busy loop took 65 s of host time). Verified on
  WHPX with a Debian 13 cloud kernel: `Switched to clocksource tsc-early`, and
  the root mounts at guest 5.03 s after 6.76 s of host time including VM
  setup. NOT VERIFIED: a long-running guest's drift against the host (the
  frequency is a 100 ms measurement), HVF, and a host whose TSC is not invariant.
  `tsc=reliable` is appended with it (unless `tsc=` is set): the watchdog's
  only reference is the tick, which loses interrupts here, and it marked the
  TSC unstable 1.7 s into boot. Measured by the Botnix session on Debian 13
  with both flags: guest time within 10 ms of host time over a 30 s busy loop
  and seven `sleep 10` (9.998 to 10.022 s); with the frequency alone, 5% slow.
  The cost: nothing checks the TSC, so the host's must be invariant.
- `VM::attach_data_pci`: a third, writable virtio-blk disk on PCI (slot 7, BAR
  0xd0070000, IRQ 7), `/dev/vdc` after the root and seed disks, for a guest to
  hand results back through a raw image the host reads once the guest has
  synced and the VM is stopped. Verified on WHPX with a busybox guest that
  writes a computed line and syncs (`HV2_TEST_DATA`; probe: `HV2_DATA`). NOT
  VERIFIED: on KVM or HVF, with a Debian root disk, and a guest killed before
  `sync` (its page cache is lost, by design of the guest, not the device).
- A WHPX guest can have more than 3 GiB of RAM: the partition maps the ranges of
  `memory::ram_ranges` (RAM below the 0xC0000000 device hole, the rest from
  4 GiB) from one host buffer, as the KVM backend does, and host-side reads and
  writes follow the same map. Debian 13 boots with 4, 8 and 16 GiB (e820 shows
  the two ranges; `HV2_TEST_MEMORY_MIB` in `tests/linux_whpx_boot.rs`). Before,
  one block was mapped at GPA 0 across the PCI window. Boot images are placed
  below the hole; one vCPU only; HVF NOT verified.
- A WHPX guest calibrates its TSC and runs on the `tsc` clocksource: port 0x61
  (PIT channel 2's gate and output, the speaker bit, the refresh toggle) now
  exists, so the kernel's calibration against channel 2 measures real time
  ("tsc: Using PIT calibration value", "Switched to clocksource tsc"). The port
  sits inside the i8042's range, so the keyboard device carries it. Debian
  13 reaches its login prompt in under 20 s of host time. Verified on WHPX only;
  KVM has an in-kernel PIT and port 0x61 and is untouched. HVF NOT verified.
- A second, read-only disk reaches a WHPX guest: `attach_seed_pci` (existing) adds
  a virtio-blk device at PCI slot 6, `/dev/vdb` beside a root disk, and the
  guest reads it (`tar -xOf` a tar stream with no filesystem prints the file;
  `HV2_TEST_SEED` in `tests/linux_whpx_boot.rs`). Debian's kernel reports
  `[vdb]` with the right size next to the root `[vda]`. One extra disk only;
  writable and further disks are NOT supported, and nothing was verified on HVF.
- A root filesystem on a virtio-blk disk over PCI mounts on WHPX
  (`a_root_filesystem_mounts_from_a_virtio_blk_disk_on_pci`, `HV2_TEST_DISK`:
  Debian 13's 6.12 kernel and initramfs mount `/dev/vda1` read-only and start
  systemd in about 1.2 s). Three things were missing, each alone enough to stall
  it: an MMIO exit now decodes the instruction behind it (`backends/x86_mmio.rs`:
  `mov`/`movzx`/`movsx`/`movsxd` loads and stores, length computed because WHP
  reports none) so a load gets the device's answer and RIP steps over the
  instruction (before, the access carried the instruction's first bytes as data
  and the guest re-executed it); the device model now shares the partition's RAM
  (`guest_memory_host_addr`), so a virtio device reads the rings the guest
  wrote; and the probe stops attaching a second `Machine` whose PCI root is not
  the VM's. Not handled: `rep movs` and read-modify-write forms (refused with
  their bytes), RAM above the PCI window (guest RAM is one block at GPA 0), and
  a guest clock that runs slow (see the next entry).
- A WHPX guest's clock runs about 2x slow instead of about 15x: on Windows 11
  a timer-resolution request can be ignored for a process with no window, which
  left every wait at about 15.6 ms, so the process now says (power-throttling
  class, `IGNORE_TIMER_RESOLUTION` clear) that it must be honoured, and a
  halted vCPU wakes when a line is raised instead of waiting out its poll.
  Measured on WHPX: `sleep 1` in the guest takes 2.2 s of host time (it took
  14.5 s). The guest still falls back to the jiffies clocksource because TSC
  calibration against the PIT fails, and ticks raised while one is waiting are
  merged, which is the remaining slowness.
- A WHPX guest that goes idle is woken again. `interrupts_deliverable` ignored
  an interruption already queued in the vCPU's single pending-interruption
  slot (injected on an earlier entry, the run cancelled before the guest took
  it), so the next injection overwrote it. The lost vector's 8259 in-service
  bit stayed set and masked that line for good; when it was IRQ 0 the guest's
  timer stopped and `sleep 1` never returned. Verified on WHPX by
  `tests/linux_whpx_boot.rs` (`HV2_TEST_INITRD_SHELL`: `sleep 1` then an
  echo; fails without the change). NOT fixed: guest time runs about 12x slow
  (TSC calibration against the PIT fails, so the clocksource is `jiffies`, and
  ticks arrive at the host's coarse timer rate), so `sleep 1` takes about 12 s.
- Device interrupts reach a WHPX guest. Port-I/O devices (the UART's IRQ 4
  transmit interrupt, and anything else behind `IoOutcome.interrupt` or the
  interrupt sink) were driven through `set_irq_line`, which does nothing on a
  backend without an in-kernel controller, so a guest's userspace console
  output never arrived (kernel printk polls and was unaffected). They now raise
  the userspace 8259 there. Verified on WHPX with an initramfs that prints from
  `/init` and runs a shell (`HV2_TEST_INITRD_MARKER` in `tests/linux_whpx_boot.rs`;
  fails without the change). KVM is untouched (its tests pass); IRQ delivery on
  HVF is NOT verified.
- A Linux kernel boots to userspace on WHPX (`tests/linux_whpx_boot.rs`, 1 vCPU,
  1 GiB, `nolapic noapic`; KVM and 30 hv2-core test binaries unaffected). WHPX
  now enters Linux through the 32-bit boot protocol the loader lays the images
  out for (it used the 64-bit entry, which faulted on the first instruction),
  and a pending PIC interrupt now cancels a running vCPU so a guest spinning on
  a timer tick gets it. Block root, network, SMP and RAM above 3 GiB on WHPX
  are not done.
- `hm sandbox vm compose` accepts named volumes: a top-level `volumes:` declares
  them, a service mounts one with `name:/path`. They are created as
  `PROJECT-NAME`, mounted over 9P, and survive `down`. Bind mounts, `:ro` and
  volume options are refused. Checked on KVM (8 of 8 cases, 3 of 3 runs).
- `hm sandbox vm compose logs [SERVICE] [--tail N]` prints the tail of each
  service's command output (`/tmp/hm-compose.log`). Checked on KVM (3 of 3 runs).
- `hm sandbox vm compose` accepts `ports:` (short syntax): each container port
  becomes a public-port reservation, printed as `service: container port N/tcp
  is public port M`. The gateway chooses the public number, so a requested host
  port is not honoured; ranges and the long syntax are refused. Parsing is unit
  tested; the compose-to-gateway path is NOT verified end to end.
- `VM::send_pointer(dx, dy, buttons)` moves the guest's PS/2 mouse. The i8042
  now has an auxiliary port: `0xA7`/`0xA8`/`0xA9`, `0xD4` forwarding to the
  mouse, status bit 5 on mouse bytes, and IRQ 12 when the guest sets bit 1 of
  its command byte. `dy` is positive up (PS/2); a move over 255 on an axis is
  split into packets, and a move that does not fit the 16-byte output buffer
  is refused whole. Refused too until the guest enables reporting (`0xF4`).
  Verified by a polling guest on WHPX and KVM (`tests/pointer_delivery.rs`, 6 of
  6 KVM runs). IRQ 12 delivery to a guest is NOT verified on WHPX/HVF.
- `VM::send_serial(&[u8])` sends bytes to the guest's COM1 as if typed at its
  serial console; the guest reads them from port 0x3F8 when line-status bit 0
  is set, and its replies come back through `console_output`. A host may leave
  at most 4096 bytes unread (it grew without bound before); more is refused and
  none of the call is queued. A guest polling COM1 got `abc
` echoed as `bcd
`
  and 600 more bytes in order, none lost, on WHPX and KVM; the test fails
  without the limit. The receive interrupt (IRQ 4) is not delivered on WHPX or
  HVF, so a guest there polls.
- A VM can have a linear framebuffer: `VM::attach_framebuffer(width, height,
  gpa)` before provisioning maps host memory into the guest outside RAM
  (`XRGB8888`, rows packed), so a guest draws with plain stores and no VM exits,
  and `VM::screendump()` returns the raw bytes with width, height, pitch and the
  channel shifts. The guest is told through the Multiboot information structure
  (flag bit 12, fields at offsets 88-115); a kernel not booted by Multiboot is
  refused. A guest read the address and size from the info, drew the first and
  last pixels, and the host read them back exactly, on WHPX and on KVM; the test
  fails when the buffer is mapped at the wrong address. Not done: a graphics mode
  the kernel's header asks for is ignored (the size is the caller's), the
  framebuffer is not in snapshots, and a frame read while the guest draws can be
  half done. `MultibootInfo` gained a `framebuffer` field.
- `VM::send_key(&[u8])` sends PS/2 set-1 scancodes (a press is `0x1E`, its
  release `0x9E`, extended keys carry `0xE0`) to the guest's keyboard
  controller; up to 16 bytes at once, all or nothing. On WHPX and HVF the
  keyboard now raises IRQ 1 on the VM's interrupt controller (before, it only
  tried the hypervisor's, which does nothing there), and raises it again as the
  guest drains each byte: a guest that reads one byte per interrupt used to see
  the first byte of a make/break sequence and never the rest. A halted guest
  receives six bytes in 3 to 7 ms on WHPX, and the test fails without the
  re-raise. On KVM the interrupt goes through the queued sink, which cannot
  re-raise exactly (a stale pulse read an empty buffer, a seventh IRQ 1 for six
  bytes), so it is not done there; six bytes arrived intact in 6 of 6 runs, but
  a coalesced pulse could lose one. No REST route or CLI command yet.
- `hm sandbox vm build -t NAME [CONTEXT]` builds a Dockerfile (FROM, ARG, ENV,
  WORKDIR, COPY, RUN, USER, ENTRYPOINT, CMD) into a template with no Docker,
  uploading the context with `.dockerignore` honoured, and
  `hm sandbox vm run --template NAME` runs it with its ENTRYPOINT and CMD. The
  build API accepts `ENTRYPOINT` and `CMD` steps and records them in the
  template. Checked on KVM (6 cases, 3 runs); multi-stage builds are refused.
- `hm sandbox vm run` and `build` take `--registry-user` and
  `--registry-password-env VAR` to pull from a private registry; the password
  comes from the environment and is never echoed or logged. Checked on KVM
  against a Basic-auth registry on localhost (6 cases, 3 runs).
- `hm sandbox vm compose -f FILE [-p NAME] up|down` starts the services of a
  compose file (`image` or `build`, `command`, `environment`, `depends_on`),
  each in a VM of its own, detached and in dependency order, and removes them.
  No `ports`, `volumes`, networks between services or health checks yet (the
  first two are refused). Checked on KVM (6 cases, 3 runs). Adds
  `serde_yaml_ng`; its `unsafe-libyaml` is unmaintained and is accepted in
  `deny.toml` with a reason.

### Security
- A sandboxed Linux program could write through a read-only mount. It ran as
  root in its user namespace with that namespace's capabilities, and
  `mount -o remount,rw,bind` on a read-only grant, or a read-only mount of an
  isolated root, succeeded. Where the caller could write the underlying path,
  so then could the program. Every capability is now dropped before the
  program starts, the bounding set included.

### Added
- OpenBSD 8.0 as a machine on KVM: installed to a virtio disk over the serial console (sets over HTTP
  through the machine's NIC) and booted from its own EFI system partition, with `pf` enabled
  (`docs/benchmarks/2026-10-30/openbsd-install-pf-kvm/`, 1 install and 1 boot). Not verified:
  SentryWall's own `pf` code on it, repeatability, restarting the machine.

### Fixed
- A virtio driver that never writes `queue_size` got a queue that was never ready: virtio 1.x defines
  the register as the device's maximum until written, but readiness and the ring arithmetic required a
  size the driver had written. OpenBSD's driver reads the size and uses it as is, so its first disk
  request was never served and the kernel waited at `softraid0`. Fixed in `GuestQueue` (the maximum is
  used when no size was written). OpenBSD 8.0's miniroot now boots on KVM to the installer shell
  (`docs/benchmarks/2026-10-30/openbsd-boot-spike/`, 2 runs). Not verified: `pf` (the ramdisk has no
  `pfctl`), real disk I/O past the installer's first reads, and Ubuntu's checks re-run after the change.
- WHPX stopped a guest whose MMIO instruction straddled a page boundary:
  WHP gave only the bytes on the first page (`[66]`, length 0), the decoder
  refused them and the vCPU died. The instruction is now read again through
  the guest's page tables (`WHvTranslateGva`) when the bytes WHP gave do not
  decode. Checked on this host with a Botnix kernel that put a 16-bit store
  on a page edge: the unfixed code reproduces the error, the fixed code boots
  to the expected console line (1 run each; not a repeated check). Not
  verified: an instruction that crosses into a page the guest has not mapped,
  and HVF, which has its own exit path.
- A keystroke on WHPX or HVF could be followed by an interrupt for an empty
  keyboard buffer (a stray `0x00` read from port 0x60, about one
  `key_delivery` run in fifteen). The i8042 raised IRQ 1 on the userspace PIC
  and also through the interrupt sink, whose queued pulse reached the same PIC
  later, sometimes after the guest had read the byte. It now raises on the PIC
  alone when it has one. 0 failures in 200 runs afterwards; KVM, which has no
  userspace PIC, is unchanged and was not run.
- PS/2 mouse movement packets now set byte 0 bit 3, which a driver uses to
  resynchronise; they never did.
- A guest on WHPX or HVF had no interval timer. The legacy machine attached
  COM1, the RTC and the keyboard controller but no PIT, so a kernel's writes to
  ports 0x40-0x43 hit an unhandled port and its IRQ 0 never came; one that did
  STI and HLT to wait for a tick waited forever. A PIT is now attached off KVM
  (KVM keeps its in-kernel one). The PIT also ignored the divisor a guest
  programmed and ticked at a fixed 18.2 Hz; it now follows it (divisor 11932 is
  about 100 Hz), re-timing at once when the counter is written. A pending
  vector is injected only when the guest's interrupt flag is set and there is no
  interrupt shadow, and WHPX asks Windows for 1 ms timer resolution so a 10 ms
  tick is not rounded to 15.6 ms. A 32-bit guest that programs the 8259 and PIT
  and halts counts 20 ticks in about 204 ms on WHPX and 201 ms on KVM, and the
  test fails without the change. Mode 3 (square wave) still fires at half its
  rate; mode 2, which Linux and Botnix use, is exact.
- A Multiboot guest was told it had 127 MiB above 1 MiB whatever the VM's
  memory size, so a guest that trusted `mem_upper` or the memory map would use
  memory that does not exist. The map and `mem_upper` now come from the VM's
  size. Found by running a custom kernel (64 MiB VM, 130048 KiB reported).
- On Windows (WHPX), setting a partition's processor count failed with
  `0x80370302` (`WHV_E_UNKNOWN_PROPERTY`): the property code was 0x1000, and
  the SDK's is 0x1fff. 0x1001, named `ProcessorRoot`, is `ProcessorFeatures`.
  Found by running a guest on this host; a test now pins these codes to the SDK
  header. Nothing past this call has been run on WHPX.
- More WHPX definitions differed from the Windows SDK, found by comparing every
  constant in `whpx_ffi.rs` with `WinHvPlatformDefs.h`: the MSR register names
  (EFER, STAR, LSTAR and the rest are 0x2001..0x200b, not 0x29..0x33), the
  pending-interruption, interrupt-state and deliverability registers (0x8000_0000
  and up, and one 64-bit word of bits each, not structs of 4-byte flags), and
  `WHV_UINT128` (16-aligned). The register value union was 24 bytes wide, not 16,
  so a register array had the wrong stride. Tests pin all of it to the SDK.
- WHPX crashed the Windows CI test jobs with `STATUS_STACK_BUFFER_OVERRUN`:
  `WHV_RUN_VP_EXIT_CONTEXT` was 184 bytes where the SDK's is 224, so
  `WHvRunVirtualProcessor` wrote past the caller's stack buffer. It and four
  other structs (`WHV_VP_EXIT_CONTEXT`, the memory-access and I/O-port
  contexts, `WHV_X64_VP_EXECUTION_STATE`) now have the SDK's sizes, checked by a
  test. The crash only showed once the partition property above was fixed,
  because until then no test got as far as running a guest.
- WHPX guests could not make progress: a port `IN` or `OUT` exit left RIP on the
  instruction, so the guest repeated it for ever. `run` now steps over it
  (string and REP forms are still not emulated). Boot segments had no D or G
  bit, which ran a 32-bit entry as 16-bit code; and the long-mode check read the
  wrong attribute bit. The Multiboot and Linux boot paths no longer reset the
  segments they had just set.
- Dropping a WHPX backend without `shutdown` deleted the partition before its
  vCPUs, so each vCPU called `WHvDeleteVirtualProcessor` on a dead handle and
  the process crashed in about half of the single-threaded test runs (5 in 8).
  A VM's memory is now freed after its partition, and mapping it is retried for
  up to half a second when the hypervisor still holds a recycled block, which
  failed in 5 of 20 parallel runs. After both, on the final tree: 8 of 8
  serial and 20 of 20 parallel runs of the 60 WHPX unit tests pass on this host. Several of those
  tests asserted nothing before, and three were wrong (they expected 64-bit
  mode with a 32-bit CS, or counted injections that never happened) and are
  corrected; two ran a guest that never exits and now use `kick`.
- Completing a port `IN` on WHPX rewrote every segment register as a real-mode
  segment, so a protected- or long-mode guest lost CS.L, D and G and the next
  instruction ran as 16-bit code (a triple fault). Found by running a custom
  kernel's boot; a test that runs a 32-bit guest through `IN`, `OUT` and `HLT`
  failed with the old code (CS attributes 0x409B became 0x9B) and passes now.
  `IN AL` and `IN AX` also zeroed the rest of RAX; they now merge as hardware
  does.
- A command still running when its sandbox paused stayed `running` in the
  history for good, though the docs said it was recorded as ended. Pausing
  now records it as `lost` ("the sandbox paused while it ran"), with what an
  envd command had printed, and a later completion does not rewrite it.
  Checked on KVM with an envd and an exec command.
- `config.example.toml` no longer describes an `[observability]` section that
  nothing reads, and the disk module's header now says what a sandbox with a
  disk can do (pause, fork, reboot) and cannot (checkpoint, start from a
  snapshot), as the code does.
- A machine run that printed faster than it was polled lost output without
  saying so. The guest agent holds at most 1 MiB of a stream between polls
  and dropped the oldest beyond that uncounted, so a run of 9 MiB reported
  1 MiB written and nothing dropped. It also turned a character split across
  two polls into U+FFFD. The agent now reports what it dropped
  (`stdout_dropped` and `stderr_dropped` on a poll, 0 from an older agent),
  keeps a half-written character for the next poll, and cuts between
  characters. The node counts the drops and polls again at once while a
  program floods.
- A machine with Claude Code installed at first boot could lose it for a
  while. The first time `claude` ran, its updater reinstalled its own npm
  package, and a prompt or conversation started during that window failed
  with "claude: not found". The updater is now off in the machine's Claude
  Code settings and login environment, and in every Claude Code turn the
  node starts.
- A guest's hardware clock gave the wrong date, for two reasons. The
  emulated RTC had its data-mode bit the wrong way round, so a guest that
  left it clear, as every PC does, was handed binary numbers and read them as
  BCD: Linux took 2026 for 2020. And it worked the date out as days over 365
  with thirty-day months, which by October 2026 was seventeen days ahead. A
  guest running this project's agent has its clock set by the agent and
  showed neither; a guest booted from a disk image has only the RTC, and
  Ubuntu refused its package archive as signed in the future. The registers
  are now BCD unless the guest asks for binary, and the date is the
  Gregorian calendar's.
- `POST /machines` refuses a processor count it cannot give. More than 32
  was stored and failed at the machine's first boot, and a machine from a
  disk image was given one processor whatever it asked for, without being
  told. `hm sandbox vm machine create --cpus` takes 1 to 32.
- Two messages with a run of spaces in the middle of a sentence, left by a
  lost line continuation: the reason the machine model gives for its PCI
  configuration device, and a block device's attach log line.
- `reboot` hung MMIO guests. On the hardware-reduced ACPI platform, Linux
  reboots through EFI and, with no EFI, spins in a BIOS jump. Guests now boot
  with `reboot=k`, and the VM stops on the i8042 reset pulse. Sandbox guests
  also boot with `panic=1`.

### Added
- `hm sandbox vm run IMAGE [-e N=V] [--keep] [COMMAND...]` runs a container
  image in a VM of its own, like `docker run` with no daemon: the node pulls
  the image, builds a template once (named from the reference), and each run
  is a fresh sandbox that is deleted afterwards. The image's `ENTRYPOINT`,
  `CMD`, `ENV`, `WORKDIR` and `USER` are honoured, and the exit code is the
  command's. The node now reads `Entrypoint`, `Cmd`, `WorkingDir` and `User`
  from an image's config (it read only `Env`), and `POST /sandboxes/{id}/exec`
  and the guest agent's exec take an optional `user`. Checked on KVM against
  `alpine`, `curlimages/curl` and `golang`. See [RUN_IMAGES.md](docs/RUN_IMAGES.md).
- A `Tools image` workflow builds the tools-image template on a GitHub runner,
  checks what is in it, and keeps it with a SHA-256 as an artifact; a
  `tools-image-v*` tag attaches it to a release. It does not boot the image,
  but the one it built passed the KVM checks when downloaded and run.
  See [TOOLS_IMAGE.md](docs/TOOLS_IMAGE.md#building-it-in-ci).
- A node can clone a private Git remote for an environment. `--git-credential
  PREFIX=ENV` names an environment variable holding `user:token`, sent as
  Basic only to remotes under `PREFIX`. It goes to `git` in the process's
  environment, not its arguments or the clone's config, and never into the
  guest or the store; a failed clone's message has it removed. See
  [ENVIRONMENTS.md](docs/ENVIRONMENTS.md#private-git-remotes).
- A FIPS build (`--features …/fips`): every TLS endpoint and HTTPS client in
  the control plane, node daemon and `hm` runs on AWS-LC's FIPS 140-3 validated
  module, chosen in one place (the new `hv2-tls` crate). `--fips` / `HV2_FIPS=1`
  refuses to start a build that is not it. See `docs/FIPS.md` for what is and is
  not covered.
- Machines from a disk image: `POST /machines` with `image` copies a raw image
  from the node's `--image-dir` and boots it by `--firmware`, so a stock cloud
  image runs with its own bootloader and kernel. Such a machine has no guest
  agent; `GET /machines/{name}/console?tail=N` reads its serial console and
  `POST` types at it. `hm sandbox vm machine` gains `create --image`,
  `console --tail` and `type`.
- Firmware boot in the VMM, on KVM: `BootSource::Pvh` enters a firmware image by
  the PVH boot protocol, and `VM::attach_block_pci` puts a disk on the PCI bus
  where firmware and a stock kernel look for one. An unmodified CirrOS cloud
  image boots to its login prompt. Not yet available to machines. See
  `docs/FIRMWARE_BOOT.md`.
- `hm sandbox exec`: one versioned JSON request in, one JSON response out, for a
  caller that is a program (`hv2_sandbox::request`). The schema is
  `docs/schemas/sandbox-request-v1.schema.json`.
- Containment on macOS: a sandboxed program asked for no network, for
  confinement to its granted paths, or for denied paths runs under a sandbox
  profile applied by `sandbox-exec`. The backend reported resource limits
  only before. See `docs/SANDBOXES.md` for what that interface is.
- UI isolation for sandboxed programs on Windows: `SandboxSpec::isolate_ui`,
  `--isolate-ui` and `isolateUi` in a request keep a workload from the
  clipboard, other programs' windows, system and display settings, and logging
  off, through the job object's user-interface restrictions. A new control,
  `UI isolation`; Linux and macOS refuse it.
- A machine booted from a disk image has ACPI tables: the processors it was
  created with (`cpuCount`, to 32, where it had one whatever was asked),
  interrupt routing for its PCI devices through the I/O APIC, and power
  registers. `poweroff` in such a guest now stops the machine, and it is left
  stopped whatever its restart policy. `VM::powered_off` says a guest turned
  itself off, as distinct from restarting. Ubuntu 24.04's cloud image runs as
  such a machine: its own 6.8 kernel on four processors, systemd started in
  full.
- Telemetry a team sets for itself: `PUT`, `GET` and `DELETE /telemetry`
  give a team a collector, and the control plane pushes that team's own
  numbers to it over OTLP/HTTP (sandboxes running and paused, their vCPUs and
  memory, and the last 24 hours of usage). The operator lists the collectors
  teams may use with the control plane's `--team-otlp-endpoint`; with none, no
  team telemetry is sent. A destination is checked when stored and at every
  push, follows no redirect, and takes no credentials in its URL. New API key
  scope `telemetry`. See `docs/TELEMETRY.md`.
- A sandbox's command history masks secrets before it keeps a command line:
  `NAME=VALUE` for secret-looking names, `--password`/`--token` values,
  `Bearer`/`Basic` credentials and credentials in URLs. `"commandHistory":
  false` on a create, inherited by forks, or `--no-command-history` on a
  node, keeps none. Output is masked separately, when read.
- A reverse port on a guest whose agent is too old to listen now says so:
  the 502 tells the caller to rebuild the guest image with a current agent,
  instead of reporting only that the connection closed. The sandbox is
  unaffected.
- A sandbox's command history masks secrets in what a command printed, when
  it is read: PEM private key blocks, `NAME=VALUE` / `name: value` /
  `"name": "value"` for secret-looking names (`env`, `.env`, JSON, YAML),
  the credential after `Bearer`/`Basic` in a header, URL credentials, and
  well-known tokens by shape (AWS, GitHub, GitLab, Slack, Stripe, Google, npm,
  `sk-`, JWT). The stream is kept whole and its offsets are unchanged. It
  over-masks, and cannot know every secret. See `docs/COMMAND_HISTORY.md`.
- V8's Web Tooling Benchmark ran in a 4 vCPU, 8 GiB sandbox from the tools
  image on KVM (`tools/bench-node-tooling-kvm.py`): median 12.56 runs/s over 12
  runs, 9.33 to 15.26, on a host at 42 to 100% CPU. A rough placement against
  a public leaderboard, not a comparison; see
  `docs/benchmarks/2026-10-16/node-web-tooling-kvm/README.md`.
- A stopped machine now closes the reverse connections waiting on it and
  forgets them. They used to stay open and counted against its 64 until the
  node restarted, so a machine stopped and started with 64 waiting refused the
  next (429). Checked on KVM: 0 of 64 closed before, 64 of 64 after, three runs.
- The control plane forwards a machine's reverse port,
  `GET /machines/{name}/ports/{hostPort}/reverse`, which it answered with 404
  before: the machine is found as for its other routes (another team's is a
  404), the node is sent the machine's team and the cluster token and not the
  caller's team header, and the node's stream is carried through. Checked on
  KVM through a control plane, three runs in a row, and by a unit test against
  a fake node.
- The guest `init` raises the in-memory root's size cap from the kernel's
  default (about 44% of memory here) to 90% after boot. A guest image large
  enough to fill the default, such as the one below, could write nowhere but
  `/tmp` ("No space left on device"); small images are unaffected, and the
  sized-templates check still passes with the new `init`.
- A sandbox template with the development tools in it:
  `tools/guest-image/build-tools-image.sh` builds Ubuntu 24.04 with git,
  Python 3, Node.js, npm, gcc, make, curl and jq from the distribution's
  archive (debootstrap and apt in a chroot, no Docker), and it ran on KVM:
  a C build, a Python program, `node --test` and a git commit offline, and
  with the network `curl`, `git clone`, `npm install` and `apt install`; a
  fork kept the files. It needs 1536 MiB of guest memory: at 1024 MiB `npm`
  was missing from the unpacked image. Not shipped; see `docs/TOOLS_IMAGE.md`.
- The Python and TypeScript SDKs are packaged for PyPI and npm and tested as
  installed (`tools/check-sdk-packages.sh`): the licence texts are in each
  package, the Python licence is a PEP 639 expression (needing setuptools 77),
  and the npm package is public. `.github/workflows/sdk-packages.yml` builds and
  tests them on every change and, for an `sdk-vX.Y.Z` tag approved in the
  `sdk-release` environment, publishes to PyPI by trusted publishing and to npm
  with provenance. Nothing is published yet; see `docs/RELEASING_SDKS.md`.
- `--sized-template-disk-gb N` (default 16) bounds the disk a node's sized
  templates take together. Each is a snapshot as large as its guest's
  memory, and four large sizes could fill a node's temporary directory; a
  size that would go past the bound is not built, and its sandboxes boot.
- Usage kept for good: as each lifecycle event is published, the cluster
  store folds it into a usage ledger of running stretches, kept in Redis with
  no limit (a lone node: in memory, the last 100,000). `GET /usage` reads the
  ledger, and the event tail only for before the ledger began, so usage no
  longer stops at the last 10,000 events. See `docs/USAGE.md`.
- An environment's Git repositories: a repository with `"kind": "git"` is
  cloned by the node from an `http` or `https` Git remote the operator allows
  with `--git-remote`, with `git` on its `PATH`. The clone takes only the web
  protocols, follows no redirects, runs no hooks or submodules and reads no
  system or global Git configuration; it is packed and placed in the guest as
  a Lit clone is. A Git repository takes no credentials. See
  `docs/ENVIRONMENTS.md`.
- A port of the caller's reached from inside a machine or a sandbox, as
  `ssh -R` does: `hm sandbox vm reverse ID --port P --to HOST:PORT`, and
  `hm sandbox vm machine reverse NAME ...` for a machine, over
  `GET /sandboxes/{id}/ports/{port}/reverse` (or `/machines/{name}/ports/{port}/reverse`)
  upgraded to `hv2-reverse/1`.
  A program in the guest connects to its `127.0.0.1:P`, with no network
  card needed. The guest agent has a new `Listen` operation for it, so a
  guest needs this release's agent. See `docs/REVERSE_PORTS.md`.
- A sandbox's command history: every command run through `exec` or envd's
  `process.Process/Start` (E2B's `commands.run`) is kept with its command
  line, user, PID, how it ended and the newest 64 KiB of each stream, at
  `GET /sandboxes/{id}/commands` and `.../commands/{n}`
  (`hm sandbox vm history`). The newest 64 are kept, through a pause and,
  with a snapshot store, onto the node that resumes it. `hv2-api`'s
  `EnvdProcess` takes a `ProcessObserver` for this. See
  `docs/COMMAND_HISTORY.md`.
- A guest's processes listed from outside: `GET /sandboxes/{id}/processes`
  and `GET /machines/{name}/processes` (`?all=true` for kernel threads),
  `hm sandbox vm ps` and `hm sandbox vm machine ps`, and `processes()` in
  both SDKs. Every process the guest has, with its parent, user, state,
  command line, threads, memory, CPU time and age, read from its `/proc`
  through the guest agent. See `docs/PROCESSES.md`.
- A machine's runs, and their output, are kept across a node restart, in
  the machine's directory under `runs/`. A run that was going when the node
  stopped comes back as `lost`, saying so, with its output to the node's
  last poll. The output files are cut back to what is kept, 4 MiB a
  stream, once they are twice that.
- A sandbox's checkpoint read from outside, without touching the sandbox:
  `GET /sandboxes/{id}/checkpoints/{name}/files?path=` lists a directory in
  it and `.../file?path=` reads a file, up to 64 MiB
  (`hm sandbox vm checkpoint ls|cat`). Each request restores the checkpoint
  into a guest of its own, with no network or volumes, stops the
  checkpoint's programs, reads, and stops the guest. See
  `docs/CHECKPOINTS.md`.
- A sandbox's size changed after it was created:
  - **Resize:** `POST /sandboxes/{id}/resize` with `cpuCount` and
    `memoryMB` (`hm sandbox vm resize`). It is a reboot at the new size:
    the sandbox keeps its ID, token, network, volumes, disk and variables,
    and loses what was in its memory.
  - **Resume:** `resume` takes the same fields, to bring a paused sandbox
    back at another size, booted rather than restored
    (`hm sandbox vm resume --cpus --memory-mb`).
  - **Fork:** `fork` takes the same fields (`hm sandbox vm fork --cpus
    --memory-mb`). Forks of another size boot at it, with a copy of the
    source's disk and its volumes, network and variables, but not its
    memory. The source is paused only to copy a disk.
  - **Afterwards:** usage counts each size for the time spent at it, and a
    resize is reported as `sandbox-resized`.
  - **A fast start at any size:** the node builds a template again at each
    size a sandbox asks for, and restores later sandboxes at that size from
    it, whether created, resized, forked or resumed at it. Only the first
    boots. `--template-size CPUSxMB` builds one at start, and
    `--sized-templates N` (default 4) bounds how many are kept. See
    `docs/SANDBOX_SIZES.md`.
- A desktop for a machine, and computer use on it: `desktop` on
  `POST /machines`, for a machine from an image with `guestAgent`.
  - **What is installed:** at first boot, a virtual display with a window
    manager and a terminal, and noVNC on guest port 6080 to watch it in a
    browser.
  - **Through the API:** `/machines/{name}/desktop`, `.../screenshot` (PNG)
    and `.../actions`, which moves, clicks, drags, types, presses keys or
    scrolls. `hm sandbox vm machine desktop`, and `desktop` in both SDKs.
  - **For the agents:** each coding agent installed is given the same
    actions as an MCP server named `computer`.
- Conversations with a machine's coding agents:
  `/machines/{name}/conversations`, `hm sandbox vm machine conversation`,
  and `conversations` in both SDKs.
  - **Turns:** each message is a turn, which is a prompt, and the agent's
    session is carried from one turn to the next.
  - **Steering:** a message to Claude Code while its turn runs goes into
    that turn. The turn reads messages as stream-json on its standard input,
    and ends once each message has been answered. Codex takes one turn at a
    time, and a message while it runs is refused.
  - **Transcript:** what was said, in order, read from the agent's events.
  - **Moving to another agent:** `from` starts a new conversation, with
    either agent, from what was said in another.
- Prompts: `resume` works for `codex`, as `codex exec resume`. It was
  refused.
- Coding agents installed in a machine: `agents: ["claude", "codex"]` on
  `POST /machines` with `image` and `guestAgent` (`hm sandbox vm machine
  create --agent claude --agent codex`, `agents` in both SDKs). The node adds
  their install to the cloud-init vendor data that installs its guest agent:
  Node and npm from the distribution's packages if the image has no `npm`,
  then Claude Code and Codex from npm, once, at first boot. A failure is
  logged to `/var/log/hv2-agents.log` and leaves the machine reachable;
  `/var/lib/hv2/agents-ready` says when they are there. An agent not
  offered, or agents without the guest agent, are refused.
- A sandbox's own size: `cpuCount` and `memoryMB` on a create (`hm sandbox vm
  create --cpus --memory-mb`). One its template is not is booted at that
  size rather than restored, kept through pause and resume, inherited by a
  fork, and counted in usage at that size. Such a sandbox is written whole
  when paused or forked, and refused, as one with a disk is, for
  checkpoints and named snapshots. Refused, with nothing made, for a size
  the host cannot give.
- A login in front of a machine's port: the control plane's proxy routes
  `{port}-{machineID}` to the node that has the machine, asking nodes only
  for an ID of a machine's shape, so a port published with `proxy` is
  reached through it behind the web access login, granted by `machineID`.
- Lit repositories in environments: an environment's `repositories`
  (`remote`, `path`, `branch`, `username`, `password`) are cloned by the
  node with the `lit` binary `--lit` names, only from remotes allowed with
  `--lit-remote`, and unpacked into the guest, `.lit/` and all, owned by the
  template's user, before the create answers. Passwords are never returned.
  See docs/ENVIRONMENTS.md.
- A TypeScript client, `sdk/typescript` (`@nervosys/hypermachine`), with no
  dependencies and types in `index.d.ts`: what the Python client has, in
  camelCase. Its tests and a strict `tsc` of its declarations run in CI;
  checked against a node on KVM.
- A Python client, `sdk/python` (`hypermachine`), with no dependencies:
  machines, runs, prompts, files, ports, snapshots, usage and environments,
  refusals raised as `ApiError`. Tested against an HTTP fixture on every CI
  run, and against a node on KVM.
- A machine snapshot's files, read without booting it:
  `GET /machines/{name}/snapshots/{id}/files?path=` lists a directory and
  `.../file?path=` reads one file, from an ext filesystem on the whole disk
  or in a partition (`partition=N`, else the largest ext one). Paths are
  walked by inode, so no name is ever part of a `debugfs` request.
  `hm sandbox vm machine snapshot ls|cat`.
- A machine's published port can be routed through the node's sandbox
  proxy too: `"proxy": true` on `POST /machines/{name}/ports` (`hm ...
  publish --proxy`) makes it reachable at `{guestPort}-{machineID}.{domain}`
  and by E2B's routing headers, over the proxy's TLS. Off unless asked.
- Environments: `PUT /environments/{name}` keeps a team's named set of
  variables and files; a sandbox created with `"environment": NAME` starts
  with them, its own `envVars` over the environment's and the files written
  into its guest before the create answers. They are put back after a
  reboot and carried into a fork. Listing returns names and sizes only.
  Served by a node and a control plane from the cluster store. See
  docs/ENVIRONMENTS.md.
- Snapshots of a machine's disk: `POST /machines/{name}/snapshots` copies a
  stopped machine's disk (sparse, and sharing blocks where the filesystem
  can); `.../snapshots/{id}/restore` puts it back with its disk size,
  replacing the disk in one rename; `.../snapshots/{id}/disk` downloads it
  raw; list, get and delete. `hm sandbox vm machine snapshot take|list|
  restore|download|delete`; the control plane forwards them.
- Usage: `GET /usage?from=&to=&by=sandbox|team|template|owner` adds up how
  long the caller's sandboxes ran, with vCPU-seconds and memory
  GiB-seconds, from the lifecycle events: time paused is not counted, a
  sandbox still running counts to the moment asked, and the answer says how
  far back the events go. Each start and stop event carries a ledger entry
  (`hm_usage`) for it, kept out of what E2B clients and webhooks receive.
  Served by a node and by the control plane; `hm sandbox vm usage`. See
  docs/USAGE.md.
- OTLP export from a node: `hv2-sandboxd --otlp-endpoint URL` (or
  OpenTelemetry's `OTEL_EXPORTER_OTLP_*` variables) pushes the metrics it
  serves at `/metrics` to an OpenTelemetry collector over OTLP/HTTP with
  JSON, every `--otlp-interval` seconds, with `--otlp-header` for a token.
  Pushes are counted in `hv2_node_otlp_pushes_total`. Any other OTLP
  protocol is refused at start. See docs/TELEMETRY.md.
- Published ports for machines: `POST /machines/{name}/ports` gives a port
  of the guest one of the node's, and connections to it are carried in
  through the guest agent, with no NIC needed. The node gives out ports from
  `--machine-ports` (20000-29999) on `--machine-port-address` (loopback
  unless said). Kept with the machine across stops and node restarts;
  `GET` lists them and `DELETE .../ports/{hostPort}` takes one back.
  `hm sandbox vm machine publish`, `ports` and `unpublish`.
- Resizing a machine: `PATCH /machines/{name}` with any of `cpuCount`,
  `memoryMB` and `diskGiB` changes a stopped machine's size, which it has at
  its next start. A disk only grows; a template machine's filesystem is
  checked and grown with it, and an image's partitions are left to the
  guest. `hm sandbox vm machine resize`, and the control plane forwards it.
- Files for machines: `PUT /machines/{name}/files?path=` writes the request's
  body to a path in the guest, making the directories above it, for a guest
  `user` when one is given; `GET` answers with a file's bytes. Up to 64 MiB
  each way. The control plane forwards both, and `hm sandbox vm machine
  upload` / `download` use them.
- Prompts for machines: `POST /machines/{name}/prompts` runs a coding agent
  that is in the machine (`claude`, `codex`, or any by its own `command`) on
  a prompt, as a run. Its events are read from any offset
  (`GET .../prompts/{id}?after=N`), it is interrupted
  (`.../interrupt`), and `GET .../prompts` lists them. The prompt reaches the
  agent in its environment and is never part of a shell line; `env`, where
  its key goes, is not kept. `hm sandbox vm machine prompt` follows one to
  its end, and `machine run` / `machine runs` start and read runs.
- The guest agent starts programs with SIGINT, SIGQUIT, SIGTERM and SIGHUP
  at their defaults. The sandbox guest's init starts the agent with `&`,
  which leaves SIGINT and SIGQUIT ignored in it and in everything it
  starts: an interrupt sent to a program was accepted and did nothing, and
  a shell could not trap it. A guest image has the fix once it is rebuilt
  with this agent.
- Runs for machines: `POST /machines/{name}/runs` starts a command and
  answers at once; its output is kept on the node and read from any offset
  (`GET .../runs/{id}?stdout=N&stderr=N`), it can be written to
  (`.../stdin`) and signalled (`.../signal`), and what it printed is still
  there after it ends. `GET .../runs` lists them. The control plane forwards
  all five. A run's environment is not kept.
- A guest agent in a machine from a disk image: `guestAgent` on
  `POST /machines` (`hm sandbox vm machine create --guest-agent`), on a node
  started with `--guest-agent FILE`, installs the agent through the image's
  cloud-init and gives the machine a vsock channel, so `exec` works in a
  distribution's image as it does in a template's. Nothing in the image is
  changed beforehand.
- cloud-init for a machine from a disk image: `userData` on `POST /machines`
  and `hm sandbox vm machine create --user-data FILE` reach the image's
  cloud-init on a seed disk the node writes itself, with the machine's name
  as its hostname. A distribution's cloud image needs no editing to be
  logged in to. The data is not returned with the machine's record.
- Automatic checkpoints: a sandbox created with `autoCheckpoint` (seconds;
  `hm sandbox vm create --auto-checkpoint`), or any sandbox on a node run
  with `--auto-checkpoint-every`, is checkpointed on that interval without
  being asked, memory included. One is kept, named `auto`, each replacing
  the last only once it is whole, and it is rolled back to like any other.
  None is taken when nothing has happened in the sandbox since the last.
- A network between none and the host's for a sandboxed process:
  `NetworkPolicy::Proxy { port }` and `hm sandbox run --net proxy:PORT` give a
  program one port on the host's loopback, where the caller's proxy listens,
  and nothing else, so the proxy decides which hosts are reached. Linux relays
  the port out of the program's empty network namespace; macOS allows it in
  the sandbox profile. A new control, `network through a proxy`; Windows and
  the microVM backend refuse it.
- Allowed hosts for a sandboxed process: `hm sandbox run --allow-host HOST`
  and `network.allow` in a request list the only hosts a program may reach,
  by name, `*.` wildcard, address or range. `hm` runs a proxy for the run
  (`hv2_net::forward_proxy`) that asks the egress policy the microVM gateway
  uses, keeps the program to that proxy's port, and sets the proxy variables.
  Reserved addresses stay closed whatever is listed. Linux and macOS.
- Denied paths on Windows: a denied path stops inheriting the entries that let
  an AppContainer in for the length of the run, and inherits again afterwards.
  Path denial was Linux-only.
- A Node client for the process sandbox, in `sdk/node`: `run(request)` sends
  one request to `hm sandbox exec` and resolves with the result, or rejects
  with why the run did not happen. No dependencies; not on npm.
- Denied paths for sandboxed programs on Linux: `PathGrants::denied`, `--deny
  PATH` on `hm sandbox run` and `filesystem.denied` in a request close a path
  and everything under it, on the host's filesystem or under a grant. A new
  control, `path denial`, reports where it holds; Windows and macOS refuse it.
- "Only these paths" for sandboxed programs: `SandboxSpec::confine_paths`,
  `--confine-paths` on `hm sandbox run` and `filesystem.confine` in a request
  make the granted paths all of the caller's filesystem a workload reaches,
  with no root to build. Linux roots it in an empty directory holding the
  grants; Windows uses an AppContainer that keeps the network when asked. A new
  control, `path confinement`, reports where it holds. A read-write grant
  inside an isolated root is now a writable mount on Linux.
- Path grants for sandboxed programs: `SandboxSpec::grants`, and `--ro PATH` /
  `--rw PATH` on `hm sandbox run`, open a path to a workload whose containment
  would hide it. On Windows that is an access-control entry for the run's
  container, removed when it ends.
- The Windows process sandbox enforces "no network": a workload asked for none
  is started in an AppContainer with no capabilities, and cannot open a socket,
  loopback included. Such a workload also sees less of the filesystem, so
  `hm sandbox run`, which denies the network by default, is stricter on Windows
  than it was; `--net host` is the old behaviour. See `docs/SANDBOXES.md`.
- A machine made from a disk image can have a network: a NIC on the PCI bus
  behind the egress gateway, which now answers DHCP so a stock guest configures
  itself. The gateway no longer answers ARP for the guest's own address, which
  a DHCP client reads as a conflict.
- `--disk-slot`: template guests boot with a placeholder disk, so a sandbox that
  asks for a disk is restored from the template (or taken from the warm pool)
  and given the real one, where it used to cold-boot. Its pause and fork then
  write only what changed. See `docs/DISKS.md`.
- A sandbox holding a block disk can be forked: each fork gets a copy of the
  disk made while the source is paused, so it matches the memory the fork is
  restored from. Up to 8 forks a request. See `docs/DISKS.md`.
- A sandbox holding a block disk can be paused and resumed, by request, by
  `autoPause` or when idle. The disk stays claimed while it is paused, and only
  the node holding the disk resumes it. See `docs/DISKS.md`.
- A warm pool: `--warm-pool N` keeps N sandboxes of the base template restored
  and in standby, and a plain create takes one. `GET /pool` reports it. See
  `docs/WARM_POOL.md`.
- Standby for sandboxes: `POST /sandboxes/{id}/standby` (and `hm sandbox vm
  standby`) stops a sandbox's vCPUs and keeps its memory; the next command,
  file or port request resumes it without being asked. `--idle-standby-after`
  does it to idle sandboxes. See `docs/STANDBY.md`.
- `hm sandbox vm machine`: create, list, inspect, start, stop, restart, delete,
  exec (with the guest command's exit code), console and network decisions,
  against a node or the control plane.
- Machines through the control plane: it serves `/machines`, places a new
  machine on the node with the most room (or the one `nodeID` names) and finds
  an existing one by asking the nodes. A new `machines` API key scope gates
  them, and a machine belongs to its creating key's team, as a volume does.
- Machine networking: a machine created with `network` has one NIC behind the
  node's egress gateway, with a sandbox's `allowOut`/`denyOut` rules, kept with
  the machine and applied at every boot. `GET /machines/{name}/network/decisions`
  shows what was allowed and refused. Egress only; nothing can connect in.
- Machines: long-lived VMs that boot from their own persistent ext4 root disk
  (made from any template), with no lifetime cap. They keep what they write
  across stop and start, guest reboots and daemon restarts (`autostart`), and
  restart by policy when the guest stops by itself. `/machines` on the node,
  `--machine-dir`. See `docs/MACHINES.md`.
- Single sign-on through any OpenID Connect provider (`--sso-*`). Members
  listed by verified email sign in at `/auth/login` with code + PKCE. They get
  a `__Host-` session cookie, or send the token as a bearer token, and act
  with their scopes, role, principal and team. ID tokens are checked with
  RS256 or ES256 through IronCrypto. Cookie-authenticated changes must come
  from the control plane's own origin, and nobody is anonymous once SSO is on.
  `hm sandbox vm login` signs the CLI in through a loopback listener and keeps
  the session per endpoint. With `--sso-guest-urls`, private guest URLs need a
  signed-in member who may view the sandbox. The guest receives their verified
  email in `X-HyperMachine-User` and never the credential. See `docs/SSO.md`.
- Teams. An API key policy may name a `team_id`. Each sandbox is then recorded
  in its creator's team, and a key reaches every sandbox in its team by role,
  and none outside it, on every sandbox route, the inventory, metrics and
  per-sandbox events. Resources still shared by every team (image
  template builds and cluster events) are refused to team keys until they are
  partitioned. Administrators stay global. See `docs/TEAMS.md`.
- Snapshots per team. A snapshot belongs to its sandbox's team, which alone
  lists it, starts from it and deletes it. Operator templates stay usable by
  every team. Image builds remain administrator-only.
- Volumes per team. A volume belongs to its creator's team, its ID is derived
  from team and name, the volume API shows a team only its own, and
  `volumeMounts` resolves names within the sandbox's team.
- Events and webhooks per team. Each event carries its sandbox's team, and a
  team reads only its own. A team's webhook receives only its team's events,
  and another team's webhook is not found.
- Sandboxes reboot in place. A guest that runs `reboot`, panics or triple-faults
  comes back within about a second, with the same ID, token, URL, network policy,
  volumes, disk and `envVars`. There is also `POST /sandboxes/{id}/reboot`. A
  sandbox rebooted five times in 60 s is ended as lost. See `docs/REBOOT.md`.
- Movable block disks: a file-backed virtio-blk device (`VM::attach_block`), and
  node-level `POST/GET/DELETE /disks` with `"diskMount"` on sandbox create. Each
  disk is ext4-formatted and held by one sandbox at a time, then released when
  that sandbox ends. Also `hm vm disk …` and `hm vm create --disk NAME:/path`.
  Verified on real KVM, where data written in one sandbox was read in the next;
  see `docs/DISKS.md` for the limits.

### Benchmark evidence
- Sample failed-boot architectural state on the vCPU execution owner after a
  kick, with a bounded response wait. Add a real-KVM halted/spinning regression
  and a smaller cold-boot diagnostic probe; this does not fix startup stalls.
- Add a checksum-pinned Firecracker installer and alternating same-host cold
  sandbox comparison with exact guest workload verification, failure retention,
  cleanup checks and source provenance. Record two cohorts exposing HyperMachine
  startup failures and slower median readiness; no performance win is claimed.
- Gate local engine benchmark failure accounting in CI.
- Add opt-in KVM boot exit tracing on the vCPU owner thread and retain node
  log tails at each failed benchmark sample. Mark tracing reports as diagnostics
  because register sampling and log output perturb performance.

### Security
- Reject control-plane credentials configured as both a legacy admin key and
  a scoped key. Embedded instances enforce the scoped key's permissions and
  expiry, preventing legacy admin access from overriding those restrictions.
- Restored guests receive host time sampled after their agent connection is
  established, avoiding stale timestamps captured before worker scheduling
  and connection waits. Host clock conversion failures are reported rather
  than sending zero or truncating the timestamp; RNG reseeding still must
  succeed.
- **The API's `/agentic` auth exemption no longer covers writes**
  (`hv2-api`). With API keys on, the default exempted every path under
  `/agentic`, and `POST /agentic/plans/execute` starts and stops the
  server's real VMs, so anyone who could reach the port could drive them.
  Excluded paths now apply to GET, HEAD and OPTIONS only. Behaviour change:
  `POST /agentic/plans/validate` and `POST /agentic/templates` need a key.
- **A tenant's `allowOut` no longer reaches the host's or the cluster's
  network** (`hv2-net`, `hv2-sandboxd`, Helm chart). `allowOut` CIDRs were
  checked before reserved addresses, so a sandbox created with
  `allowOut: ["0.0.0.0/0"]` could reach private and link-local ranges. In a
  cluster that included the unauthenticated Valkey store holding every
  sandbox's envd access token, and the cloud metadata address. Reproduced on
  real KVM guests. Now:
  - a reserved range opens only where the operator grants it, with
    `--tenant-reserved-cidr` or `node.tenantReservedCidrs`;
  - the chart's store has a generated password;
  - node pods get an egress NetworkPolicy.

  Behaviour changes: `allowOut` rules that relied on reaching private ranges
  need an operator grant, and an `auth.existingSecret` needs a
  `store-password` key. `tools/e2e-egress.sh` checks all of it on real guests.

### Added
- `hm sandbox vm mcp` serves 12 real remote sandbox lifecycle, execution and
  checkpoint tools over MCP 2025-11-25 stdio. It validates arguments before
  HTTP requests, bounds input frames, omits structured sandbox access tokens,
  reports guest and partial-fork failures, and keeps tracing on stderr.
- Protected control-plane API access tracing with request correlation,
  credential categories, configured-key fingerprints, route templates and
  response status/timing. Logs omit raw credentials and request contents;
  durable audit storage and bearer/proxy-route coverage are not provided.
- Sandbox Helm chart policy-Secret mounting and optional policy-only API
  authentication, with configuration validation and rotation instructions.
  Disabling legacy admin authentication requires a scoped-key policy Secret.
- Control-plane `--api-keys-file` provisions hashed, expiring credentials with
  admin, inventory, sandbox, template, volume and event capability scopes.
  Inventory access excludes credential-bearing detail responses. Expiration
  is enforced per API request; policies load at startup and apply to the single
  configured team. Existing admin and independently issued bearer credentials
  keep their existing lifetimes.
- Cluster template listings report node-advertised snapshot availability and
  guest resources, with unknown metadata for legacy nodes and per-node details
  for heterogeneous fleets. Checkpoint operations now forward through the
  authenticated control plane. VM CLI files can route through shared proxies
  with `--envd-host`.
- `hm sandbox vm files` uploads and downloads binary files through authenticated
  envd, with a separate sandbox access token, a 512 MiB limit, atomic downloads
  and no overwrite of existing local files. Requires a reachable envd endpoint.
- `hv2-sandboxd --require-template` refuses startup when any configured snapshot
  template cannot be prepared, before listening or joining the cluster. It
  conflicts with `--no-template`; the default cold-boot fallback is unchanged.
- **`hm sandbox vm`** (`hm-cli`): a client for sandboxd lifecycle, guest
  commands and checkpoints. `benchmark` measures creation through checked
  guest output, with concurrency, raw samples, tail latencies, failure
  accounting and an optional P99 gate. Commands retain guest exit codes;
  benchmark failures and cleanup errors fail the run.
- **`hm jobs`, a durable job queue** (`hv2-jobs`, `hm-cli`): programs
  queued in a shared directory and run by workers under the process sandbox,
  with labels (e.g. `gpu`), leases that requeue a lost worker's job,
  graceful stops, `HM_JOB_ID`, kept logs and exit codes, and a REST mirror
  (`hm jobs serve`, `/api/v1/jobs`). No VM, daemon or database. Claims are
  exclusive file creations, because `rename` is not exclusive on Windows.
  See `docs/JOBS.md`; checked by `tools/e2e-jobs.sh` on Windows and Linux.
- **`hm sandbox run`** (`hm-cli`): run a host program under the process
  sandbox from the command line, with limits, network and filesystem policy,
  an enforcement report, live output and the program's exit code. No VM.
- **Streaming and cancellation in `hv2-sandbox`**: `Sandbox::run_with` takes
  a `RunIo` with an output sink, called as each chunk arrives, and a cancel
  flag that kills the whole workload. `run` is unchanged, and the trait's
  default `run_with` keeps other backends working.
- **Checkpoints** (`hv2-sandboxd`): save a running sandbox and roll it
  back in place -- memory and filesystem, under the same ID, token and URL
  (`/sandboxes/{id}/checkpoints`, `.../{name}/restore`, list, delete; ten
  per sandbox). A restore boots the checkpoint before stopping the current
  guest, so one that fails changes nothing. Checked on KVM guests by
  `tools/e2e-checkpoints.sh`.
- **Idle pause** (`hv2-sandboxd`): `idleTimeout` on create, or
  `--idle-pause-after` for a node, pauses a sandbox to disk once it is
  unused; with `autoResume` the next request wakes it. Unused means no proxy
  traffic, no `/exec`, and a guest CPU under 5% for the whole window, so
  unwatched work is never frozen. `/exec` now counts as activity, which
  also keeps node-full eviction from pausing a sandbox mid-command. Checked
  on KVM guests by `tools/e2e-idle-pause.sh`.
- **Sandbox `envVars`** (`hv2-sandboxd`), as E2B's `NewSandbox` has them:
  variables every command in the sandbox sees, over its template's `ENV`.
  Kept in the guest, so a pause, a resume on another node, a fork and a
  snapshot carry them; never returned by the API. Checked on real KVM
  guests by `tools/e2e-sandbox-env.sh`. `docs/PLATFORM_PARITY.md` tracks
  HyperMachine against boxd and exe.dev.
- **vTPM command dispatcher** (`hv2-core`). `VirtualTpm::execute` takes a
  TPM 2.0 command buffer and returns the response: Startup, Shutdown,
  SelfTest, GetRandom, GetCapability, PCR_Read and PCR_Extend, password
  sessions only, everything else `TPM_RC_COMMAND_CODE`. It is the interface a
  device model will forward to; there is no device model yet, so no guest
  reaches it. Along the way:
  - `GetRandom` was a counter from a fixed seed, the same bytes in every
    vTPM. It is IronCrypto's HMAC_DRBG, seeded from the OS.
  - `Startup(Clear)` now resets the PCRs, and a second `Startup` is refused,
    so a rebooted guest does not measure on top of its last boot.
  - `TpmResponseCode::BadPcr` and `NvDefined` had the wrong values (they
    decoded as `TPM_RC_BINDING` and `TPM_RC_NV_AUTHORIZATION`).
- **Tamper-evident audit logs** (`hv2-core`, `hv2-agent`, `hv2-api`).
  `hv2_core::security::AuditChain` writes one JSON object per line, each
  carrying an HMAC-SHA256 over its sequence number, timestamp, source, event
  and the previous record's MAC. Editing, deleting, reordering or splicing a
  record breaks the chain at that line. The MCP tool-call log and the HTTP
  audit middleware both append to it when configured (`audit_chain` /
  `chain`); `AuditChain::from_env()` opens one from `HV2_AUDIT_CHAIN` and
  `HV2_AUDIT_KEY_FILE`; and `cargo run -p hv2-core --example verify_audit_log`
  checks a file. Truncation at the tail needs a copy held elsewhere: point a
  SIEM collector at the file. Off by default.
- **`hv2 serve` writes the audit chain** (`hv2-cli`). Setting
  `HV2_AUDIT_CHAIN` and `HV2_AUDIT_KEY_FILE` opens it, turns HTTP audit
  logging on, and makes a chain that cannot be opened, or no longer
  verifies, stop the server from starting.
- **A command runs inside a guest through the published API** (`hv2-agent`).
  Not the boot probe, which drives the vsock device by hand because it was
  written alongside it, but `AgentVM::ping_guest` and `exec_in_guest` -- the
  surface an embedder actually has:

      ping          : agent 1.1.0
      exec status   : exit=Some(0) signal=None timed_out=false
      exec stdout   : Linux (none) 6.6.52 ... x86_64 GNU/Linux

  `examples/guest_exec_probe.rs` is that run, and exits non-zero when the guest
  does not answer, so it is a check rather than only a thing to read.
- **`LoadedBoot::append_cmdline` and `LoadedBoot::cmdline`** (`hv2-core`): add
  an argument to a kernel command line that was written before the device
  existed, and report what a guest will actually be booted with rather than
  what the caller typed.
- **`VsockDevice::connect_ephemeral`** (`hv2-core`): a connection from a host
  port nothing else is using.
- **A command crosses the guest channel and is answered** (`hv2-core`,
  `hv2-guest-agent`). The host publishes a framed request into the guest's
  receive queue, `hv2-guest-agentd` inside a Linux guest reads it, and its reply
  comes back over the transmit queue:

      vsock reply : 73 bytes -- {"id":1,"version":1,"result":
                    {"kind":"pong","agent_version":"1.1.0"}}

  This is the experiment the guest channel existed for. The two halves of the
  feature -- a device proven against hand-built virtqueues, and an agent proven
  against the host kernel's own `AF_VSOCK` -- have now been proven against each
  other.
- **The host and the guest agent complete a request and a reply over vsock**
  (`hv2-core`, `hv2-guest-agent`). With the operation numbers corrected, a run
  against a Linux guest shows the whole exchange: the host publishes a 45-byte
  framed request, the guest answers with a credit update -- which is a guest
  saying it consumed the data -- and then a 73-byte reply from
  `hv2-guest-agentd`. The two halves of this feature have now spoken.
- **`hv2-guest-agentd` says when it accepts and how much it reads.** Silence
  was ambiguous in the way that cost the most time here: a host that gets no
  answer could not tell an agent that never accepted from one that accepted and
  is waiting on a request that never arrived, and those are failures in
  different halves of the transport.
- **A VM with a kernel to boot now gets the devices it needs to reach
  userspace** (`hv2-core`). `VM::provision` attaches `Machine::legacy_pc()`
  when a boot source is configured. Until now the only caller of that model was
  the boot probe, registering by hand -- so a VM created through a host had no
  console, no CMOS and no keyboard controller. That is not a degraded guest but
  one that cannot reach userspace at all: its output goes nowhere and it spins
  on the first absent port it polls. No agent can run in a guest that never
  gets that far, whatever the guest channel does.

  `Machine::attach_absent` is what provisioning uses: it registers only what
  the manager does not already have, so a caller who installed their own
  machine model keeps it rather than being refused for having done the thing
  this is a default for. A device occupying the same ports under a different
  name is still a conflict, and still reported -- silently declining to map a
  port range is how a guest ends up talking to something other than what the
  caller thinks it is.
- **A vsock connection is established between host and guest** (`hv2-core`).
  The host opens a connection, the packet reaches the guest through the receive
  queue, Linux's vsock stack answers over the transmit queue, and the
  connection reports `Established`. Data moves in both directions across the
  virtqueues for the first time.
- **A guest channel can be asked for through the tool surface** (`hv2-agent`).
  `vm.create` takes an optional `guest_cid`; `LocalVmHost` attaches the channel
  before launching and merges `virtio_mmio.device=` into the guest's command
  line first, because virtio-mmio has no enumeration and the address has to be
  on the command line before `VM::new` freezes it. After attaching it checks
  the rendered argument against what the device reports and fails the start on
  a disagreement -- a guest that probes the wrong address finds nothing and
  says nothing, so a warning would be useless.
- **A host can publish to the guest and signal it** (`hv2-core`).
  `VM::notify_vsock` moves packets the host queued into the receive buffers a
  driver posted and then raises the used-queue interrupt -- two steps that have
  to happen together: publishing without signalling leaves data in a ring the
  guest has no reason to read, and signalling without publishing wakes it to
  find nothing. `VsockDevice::deliver_pending` exposes the first half, which
  previously ran only when the *guest* kicked a queue -- the wrong trigger for
  a host-initiated message, since the guest kicks when it posts buffers and
  then waits.
  `VirtioMmioTransport` also routes its interrupt through the VM's
  `InterruptSink` now. It raised only on the userspace `Pic8259`, which a guest
  with an in-kernel irqchip never reads, so every virtio interrupt this device
  raised went nowhere.
- **A Linux guest driver binds to the vsock device** (`hv2-core`). The two
  halves of this feature had never spoken: the device was proven against tests
  that lay out virtqueues by hand, the guest agent over the host kernel's own
  socket. A guest now enumerates it and completes the handshake:

      /sys/bus/virtio/devices/virtio0/device  ->  0x0013   (VIRTIO_ID_VSOCK)
      /sys/bus/virtio/devices/virtio0/status  ->  0x0000000f
      /sys/bus/virtio/devices/virtio0/driver  ->  vmw_vsock_virtio_transport

  `0x0f` is ACKNOWLEDGE | DRIVER | DRIVER_OK | FEATURES_OK -- full feature
  negotiation, by Linux's real driver, against this device. Reaching it needed
  a kernel built with `CONFIG_VIRTIO_MMIO_CMDLINE_DEVICES=y`, which the WSL
  kernel does not set, so `virtio_mmio.device=` enumerated nothing before.
- **`Machine::legacy_pc()`** (`hv2-core`): the legacy PC device set in one
  call, replacing three hand-registrations a caller had to get right in order.
  Each entry records what breaks without it, because each was found the same
  way -- a guest hung, and the port it was spinning on named the device.
- **A boot regression test** (`hv2-core`). It asserts the e820 bounds
  *computed from the VM's configured memory*, so a table describing memory the
  guest does not have fails, and it skips -- naming what is missing -- where
  there is no `/dev/kvm` or no kernel image, rather than passing vacuously on a
  host that cannot execute a guest.
- **Userspace output reaches the console** (`hv2-core`). A program running as
  PID 1 inside the guest writes to `/dev/console` and the bytes come back out
  of `VM::console_output`. That completes the path: kernel boots, initramfs
  unpacks, init runs, writes through the tty layer, the 8250 driver takes a
  transmit interrupt, and the device hands the byte to the host.
- **egui, eframe and egui_extras moved 0.31 → 0.36** (`hm-gui`), which is what
  dependabot PRs #65, #67 and #69 each needed and none could do alone -- the
  three move as one ecosystem and CI failed on every one of them separately.
- **Device interrupts have a path to the guest** (`hv2-core`).
  `HypervisorBackend::set_irq_line` asserts and releases a line through the
  interrupt controller, which for KVM means `KVM_IRQ_LINE` on a
  `KvmVm::irq_line` that had been written and never called. It is deliberately
  not `inject_interrupt`: that hands a vector straight to the vCPU, bypassing
  the controller's masking and priority, and is wrong whenever an in-kernel
  irqchip exists. `Device::pending_interrupt` lets a device report the line it
  is asserting, polled after every access because that is when the condition
  changes, and `SerialDevice` implements the 16550's two sources. A backend
  that cannot drive a line says so rather than accepting the call and dropping
  it.
- **A guest reaches userspace** (`hv2-core`). The kernel boots, unpacks an
  initramfs, and executes a statically linked binary as PID 1 inside the guest.
  The proof is the kernel's own: an init that returns 42 produces
  `Attempted to kill init! exitcode=0x00002a00`, which only happens if that
  binary ran. Before it, the full boot -- RCU, the scheduler, SLUB, ftrace, the
  8250 driver finding COM1 at `0x3f8 (irq = 4) is a 16550A`, every filesystem
  registered, `Freeing unused kernel image (initmem) memory`. Userspace
  *output* does not come back yet; see below.
- **A Linux kernel boots** (`hv2-core`). It decompresses itself, enters the
  kernel proper, reads the `e820` map this loader writes, sets up its zones and
  prints ~20 lines of kernel log through `SerialDevice` to `VM::console_output`
  -- the memory ranges it reports back (`0x1000-0x9efff` and
  `0x100000-0x7fffffff`) are exactly the two entries handed to it. It does not
  reach userspace: it currently stops polling the DMA controller, which is the
  next legacy device to bring up. `examples/linux_boot_probe.rs` runs it and
  says how far it got.
- **Single-step tracing** (`hv2-core`). `VM::single_step_trace` steps a guest
  one instruction at a time and reports where it went, which is the only way to
  see either of the two ways a guest goes quiet: a triple fault arrives as
  `VmExit::Shutdown` and KVM resets the vCPU on AMD before returning it, so the
  registers afterwards describe the reset vector and not the fault; and a guest
  spinning in a tight loop never exits at all. Addresses are recorded *before*
  each step for that reason, and only a bounded tail is kept, because a guest
  can execute millions of instructions before it fails and the interesting part
  is always the end. It found the setup-header truncation below in one run,
  after an afternoon of reasoning had not.
- **Context as an environment** (`hv2-context`, `hv2-agent`). An agent's history
  is normally kept by putting it back in the prompt, which forces the decision
  about what matters to be made at *write* time: when a tool returns 40 MB,
  something has to choose what to keep before anyone knows what the next
  question will be, and whatever it discards is gone. The new crate implements
  the alternative from Scroll (arXiv:2608.21690) -- keep the history outside the
  context, as something the agent queries -- built on one invariant: **eviction
  changes the view and never the record**. `EventLog` is append-only and offers
  no operation that edits or removes an event, not as discipline but as absent
  API; every event has a `Seq` that never changes and never repeats. Payloads
  over 8 KiB move to a `PayloadStore` behind a handle, and are still indexed and
  searchable by their whole content rather than by the preview the log keeps.
  `SearchIndex` ranks with BM25 and returns addresses and previews, never
  content. `WorkingView::evict` persists before it selects -- so nothing can
  leave before it is addressable -- then protects the active turn and the recent
  tail, folds unprotected tool payloads down to their addresses, and only then
  evicts, leaving a `Headline` in a tiered `EvictionIndex` that keeps recent
  history detailed, coarsens distant history, and carries the exact span at
  every tier. `ContextRuntime` is somewhere to compute over what was retrieved
  under `hv2-sandbox`, so the answer comes back instead of the data. Exposed as
  seven MCP tools -- `context.search`, `expand`, `record`, `exec`, `compact`,
  `view`, `status` -- dispatched against a `ContextHost` the way `sandbox.*`
  dispatches against a `SandboxHost`; with none installed they refuse, because a
  record that accepts every write and loses it is worse than none. `context.exec`
  needs `HostExec` as well as the new `ContextMemory` capability: being able to
  read the record is not a reason to run code on the machine holding it. The
  runtime is a confined process with a durable workspace and not a resident
  namespace -- files persist between calls, variables do not -- and
  `docs/CONTEXT_AS_ENVIRONMENT.md` says so alongside the rest of what is not
  built.
- **A guest executed** (`hv2-core`). The boot path had only ever been
  type-checked: `VM::provision`, `load_boot` and `launch` were described as
  creating a hypervisor VM, writing an image into guest physical memory and
  running it, and no kernel had ever been asked to do any of it. Two new
  examples do. `kvm_probe` reports the platform, `VM::new` and `provision`
  separately, because a host can pass one and fail the next -- Windows does,
  when Hyper-V owns VT-x. `boot_probe` runs the whole path against a 512-byte
  real-mode image and prints what came back: a KVM VM and its vCPUs exist, the
  image is in guest memory, the guest runs, and `Hello, World!` arrives through
  `SerialDevice` and `DeviceManager` into `VM::console_output` -- which
  independently confirms the console plumbing as well. The gate on this was an
  inherited assumption rather than hardware: WSL2 here has nested
  virtualisation, `kvm_amd` loaded and an accessible `/dev/kvm`.
- **A guest can be reached, and a command can be run inside it** (`hv2-core`,
  `hv2-guest-agent`, `hv2-agent`, `hv2-api`). `execute_script` was described in
  four places as running inside the guest and always evaluated a Rhai script on
  the host; the engine was never the problem, because nothing in the repo could
  reach a guest at all. Every virtio device kept its descriptor table in host
  `Vec`s a test filled in, and no virtio register file was ever mapped into
  guest physical address space. Three pieces close that: `GuestQueue` reads the
  descriptor, available and used rings out of guest memory, bounding every
  guest-written field (a chain that cycles is refused, an index past the table
  errors, indirect tables may not nest, a chain may not claim more than 64 MiB);
  `VirtioMmioTransport` is a virtio-mmio v2 register file implementing `Device`,
  so `register_mmio_region` puts it on the MMIO exit path `VM::run` already
  takes; and `VsockDevice` carries the connection state machine and credit
  accounting, both bounded. The new `hv2-guest-agent` crate holds the wire
  protocol and the in-guest binary that answers it, `GuestAgent` is the host
  client, and `AgentVM::exec_in_guest` is the operation an agent calls —
  surfaced as the `vm.exec` MCP tool and `POST /api/v1/vms/{id}/exec`. Four
  ways of having no guest to run in each fail as themselves rather than as a
  timeout, because an agent that receives a timeout when the real problem is a
  missing device retries forever. Gated on `Capability::GuestExec`, which
  existed and had never been consulted.
- **Confinement the operating system enforces** (`hv2-sandbox`, `hv2-agent`).
  Two things here were named like sandboxes and confined nothing: `hv2-agent`'s
  `Sandbox` says so in its own docs, and `hv2-core::container` was 3,866 lines
  of namespace, cgroup and seccomp types whose `start` fabricated a PID. A
  repo-wide search for `seccomp|setrlimit|unshare|prctl|CreateJobObject` found
  prose and struct fields, and not one confinement syscall. The new crate is
  built on one rule: silently dropping a control is worse than no sandbox,
  because a caller who asked for no network and got one believes the opposite
  of the truth. `Sandbox::controls()` reports what *this host* enforces, probed
  by attempting each control rather than assumed; a spec asking for something
  the backend lacks is refused, naming the control and why it is unavailable;
  and `best_effort()` is an explicit opt-in whose result reports what was
  dropped. Two backends behind one trait — `ProcessSandbox` (cgroup v2,
  namespaces, `RLIMIT_*` and `no_new_privs` on Linux; job objects on Windows;
  resource limits and an honest refusal elsewhere) and `MicroVmSandbox`, which
  gets the controls no host kernel gives an unprivileged process by having a
  different kernel. Exposed to agents as `sandbox.run` and
  `sandbox.capabilities`, dispatched against a `SandboxHost` the way `vm.*`
  dispatches against a `VmHost`; with no host installed the tools refuse,
  because the alternative to confinement is not running the program unconfined.
  See `docs/SANDBOXES.md` and `docs/GUEST_AGENT.md`.
- **Boot sources — a VM can now be told what to boot** (`hv2-core`): the new
  `BootSource` (`boot::source`) describes a Linux bzImage (with optional initrd
  and command line), a Multiboot kernel, or a raw image, and resolves to a
  validated `LoadedBoot` with every image read off disk. `VMConfig` gained a
  `boot` field, so a boot source is part of a VM's configuration and survives
  serialization.
- **`VM::provision` and `VM::launch`** (`hv2-core`): `provision()` creates the
  backend VM — the WHPX partition or KVM VM fd, which nothing previously did —
  loads the boot images into guest physical memory, and leaves vCPU 0 at the
  entry point. `launch()` provisions, starts, and runs the guest on a background
  task; `stop()` reaps that task and reports any error from it. Together these
  close the gap between "a VM exists" and "a guest is executing".
- **`HypervisorBackend::load_boot`** (`hv2-core`): backends load a boot source
  into their own guest memory and set up the architectural state the protocol
  needs. Implemented for WHPX (delegating to the existing `WhpxVcpu::boot_linux`
  / `boot_multiboot` sequences, previously unreachable from `VM`), for KVM
  (flat 32-bit protected mode with a boot GDT for Linux, real mode for raw
  images), and for TCG. The default reports `NotSupported`, so a backend that
  cannot boot a guest says so instead of starting a VM that will never execute.
- **`KvmVm::write_guest_memory`** (`hv2-core`, Linux): bounds-checked host-side
  writes into the KVM slot-0 guest allocation.
- **Boot flags on `hm t2 create`** (`hm-cli`): `--kernel`, `--initrd`,
  `--cmdline`, and `--image`. The boot source is validated at create time — a
  bad path fails immediately rather than registering a VM that cannot start —
  persisted in the VM registry, and used by `hm t2 start`, which now launches
  the guest instead of only flipping state. A VM created without a boot image
  says so, at create time and in the logs at start time.
- **`boot` on the REST and MCP VM-creation payloads** (`hv2-api`, `hm-cli`):
  `POST /api/v1/vms` accepts a boot source (rejecting a malformed one with 400
  rather than 500) and `POST /api/v1/vms/{id}/start` launches a VM that has one.
- **`VmHost`: the MCP `vm.*` tools now drive real VMs** (`hv2-agent`): a new
  `vm_host` module defines the `VmHost` trait and an in-process `LocalVmHost`
  backed by `AgentVM`. `McpServer::set_vm_host` installs one; without it the
  server keeps its previous session-state behaviour, so tool schemas and agent
  logic stay testable with no hypervisor present. The server enforces session
  ownership before dispatching, and a non-owner's probe is indistinguishable
  from a VM that does not exist.
- **Multiboot boot on the KVM backend** (`hv2-core`): previously
  `NotSupported`. Enters 32-bit protected mode with `EAX` holding the
  bootloader magic and `EBX` the `multiboot_info` address.
- **`load_boot` on the HVF backend** (`hv2-core`, macOS): previously the
  `NotSupported` default. HVF's `create_vm` now also allocates and maps guest
  RAM at GPA 0 — it never had any — and `HvfBackend::write_guest_memory` writes
  into it. Linux, Multiboot, and raw images are all supported, entered through
  VMCS guest-state fields.
- **`MultibootProtocol::prepare_guest_memory` and `MultibootLayout`**
  (`hv2-core`): one shared Multiboot memory layout that every backend writes,
  so their guest images cannot drift apart.
- **`PlanExecutor`, `SimulatingExecutor`, and `VmHostExecutor`** (`hv2-api`):
  ontology plans now execute for real. `HyperMachineOntology::execute_plan_with`
  dispatches each step through an executor and, on failure, runs a genuine
  compensating action — a rolled-back plan destroys the VM it created. A step
  whose compensation fails is reported as *not* rolled back, with the reason, so
  a leaked resource is visible rather than hidden.
- **`GpuHost`, `InMemoryGpuHost` (`hv2-agent`) and `AgentGpuHost`
  (`hv2-runtime`)**: the `gpu.*` agent tools now reach the real
  `GpuTopologyMap`. Attaching a GPU removes it from the placement pool
  fleet-wide, so the scheduler stops offering a device an agent already took —
  something per-session bookkeeping could not model. Same trait-in-the-caller
  inversion as `VmHost`, which is what avoids the `hv2-runtime` → `hv2-agent`
  dependency cycle.
- **`GpuTopologyMap::devices` / `device` / `contains_device`** (`hv2-runtime`):
  enumerate the full inventory, including allocated devices.
- **Image admission control on the provisioning path** (`hv2-core`):
  `VM::set_image_registry` installs an `ImageRegistry` that `VM::provision`
  consults before loading a boot image, so denying or revoking an image now
  stops a VM booting it rather than only being reportable through
  `POST /api/v1/images/check-admission`. Admission is by SHA-256 of the bytes
  about to be loaded — `LoadedBoot::primary_image_digest`, matched by the new
  `ImageRegistry::check_admission_by_digest` — so renaming or moving a kernel
  cannot change the answer. Initrds and Multiboot modules are excluded from the
  digest; they are separate artifacts with their own registry entries. Opt-in:
  with no registry installed, any readable image boots exactly as before. A
  digest that cannot be computed (the `ring` feature is off) is a denial, never
  a pass.
- **`enforce_image_admission` on the API server** (`hv2-api`): the
  `/api/v1/images` routes and the VMs the API creates now share **one**
  `ImageRegistry`, so approving, denying, or revoking an image there decides
  whether a VM can boot it. `AppState::with_image_registry` installs it, and
  `ApiVmHost` carries the same registry so a plan-created VM is gated
  identically. Off by default and settable from TOML: `RegistryConfig::default`
  enforces, so enabling this against an empty catalogue refuses every boot image
  until images are registered and approved.
- **Policy governance over the MCP tool surface** (`hv2-agent`):
  `McpServer::set_policy_set` installs a `PolicySet` that is evaluated before
  every tool call — the questions capabilities cannot express, such as denying a
  destructive action on one named VM, or outside a maintenance window. A denial
  is refused *and* written to the audit log, since an unrecorded denial is the
  one an incident review most needs. Opt-in: with no set installed, the gate
  stays capabilities plus VM ownership, exactly as before. `PolicySet::new`
  denies by default, so an installed set must name everything agents may do,
  including tools added after it was written.
- **`VmMetrics` and `VmHost::metrics`** (`hv2-agent`): telemetry reaches the
  host. The `get_metrics` plan step and the `vm.metrics` agent tool now report
  a VM's real status, vCPU count, allocated memory, and uptime. Quantities the
  host cannot observe — `cpu_usage_percent`, `memory_used_bytes` — are `null`,
  never a placeholder number, so an agent can distinguish an idle guest from an
  uninstrumented one. `ApiVmHost` serves the same figures as
  `GET /api/v1/vms/{id}/metrics`, so a plan step and a direct request cannot
  disagree about a VM.

### Changed
- CI crypto/API measurements use a fresh Criterion directory outside the Cargo
  cache. Benchmark execution failures and missing, incomplete or invalid
  measurement data fail the workflow; raw artifacts are retained on failure.
- Successful SDK stdin, EOF and signal requests wake the affected process's
  output poller rather than waiting for its next 50 ms tick. Unsolicited output
  retains periodic polling. The guest agent publishes process exit only after
  its stdout/stderr readers finish, and polls observe completion before draining
  final bytes, preventing a faster poll from losing final command output.
- **ML-KEM and ML-DSA come from IronCrypto** (`hv2-core`). All six
  parameter sets now use `ic-mlkem` and `ic-mldsa` 0.2.3, checked against
  NIST's ACVP vectors and self-tested by `ic-fips`, so `FipsMode::Strict`
  admits them. Stored keys carry over: both use the same FIPS seeds as
  RustCrypto's crates did, and tests prove each side's keys, ciphertexts and
  signatures work with the other. ML-DSA signing is now hedged (FIPS 204's
  default) rather than deterministic. SLH-DSA stays on RustCrypto.
- **IronCrypto 0.2.2** (`hv2-core`, `hv2-api`), from 0.1.x: all 13 `ic-*`
  crates. It brings the RSA-4096 fix reported from here, faster
  SHA-256/HMAC/HKDF on SHA-NI and faster AES-GCM, constant-time fixes in the
  NIST field code, and the vector-checked `ic-mldsa`. None of 0.2.0's
  breaking changes reach HyperMachine's usage. RSA-4096 key generation and
  signing work again, and the refusal below is gone.
- **macOS no longer claims a process-count limit** (`hv2-sandbox`). Breaking
  for a caller that asked for one: a spec with `max_processes` set and not
  `best_effort` was accepted by 1.1.0 and is now refused with
  `SandboxError::Unsupported`. On macOS the only mechanism was
  `RLIMIT_NPROC`, which caps every process the *user* owns rather than the
  workload's. A desktop user already over the limit had every spawn refused,
  and a user under it got a workload that could fork until the user's total
  reached the limit. Neither is "at most N processes". `Controls::reason`
  says so. A caller that set no process limit, such as Lit, is unaffected.
- **Refusal reasons on Linux say what to do** (`hv2-sandbox`). On a host
  where AppArmor restricts unprivileged user namespaces (the default since
  Ubuntu 23.10), the three namespace-based reasons name
  `kernel.apparmor_restrict_unprivileged_userns`. The cgroup reason names a
  delegated cgroup (`systemd-run --user --scope -p Delegate=yes`). Both end
  with the microVM sandbox as the way out.
- **Six tools that reported an effect nothing performed now refuse**
  (`hv2-agent`). Each returned a plausible success and did nothing, which is
  the defect `execute_plan` had and which the `vm.exec` fallback in the same
  file already refuses by name:

  - `snapshot.create` minted an id, a name and a timestamp and captured no
    memory, disk or device state; `snapshot.restore` checked that the id
    existed and reported `"restored"` without touching the VM. Together they
    turned an agent's recovery plan -- snapshot, try the risky thing, restore
    on failure -- into a no-op that reported success at every step. There is no
    snapshot host in this project for any installation to supply, so the
    refusal is unconditional.
  - `network.attach` returned an `interface_id` for an interface it did not
    create, writing nowhere and discarding the `mac_address` it accepts;
    `network.detach` performed no lookup at all, so any invented id on any VM
    came back `"detached"`.
  - `agent.broadcast` reported a `recipients` count that was the number of
    sessions that exist, presented as the number that received something;
    `agent.send` reported `"delivered"` after finding a session and writing
    nothing to it. `AgentSession` has no inbox, so two agents told to
    coordinate this way would each be told delivery succeeded and would wait
    for a reply that cannot come.

  Two tests had to be corrected to land this, and both are the point: an
  end-to-end "full workload lifecycle" test asserted the snapshot round trip
  succeeded -- it did, and it did nothing -- and an integration test asserted
  `snapshot.create` "falls through to the session mirror". A green test over a
  no-op is how a fabricated feature survives.
- **One producer of the guest-channel kernel argument** (`hv2-agent`).
  `LocalVmHost` rendered `virtio_mmio.device=` itself, merged it into the boot
  source, and then cross-checked its own string against the device's once the
  device existed. That check was there to catch the two drifting apart -- which
  is a thing worth checking only while two things build one string. Now that
  the VM applies the argument itself when it loads the image, the merge and the
  check are both gone and `guest_channel_kernel_arg` delegates to
  `VM::vsock_kernel_args_for`. Sixteen lines removed and one class of drift with
  them.

  The tests that covered it were asserting on the *configured* boot source,
  which is no longer where the argument lands -- so they would have passed while
  a guest booted without it. They now assert on what the guest will actually be
  booted with, via the new `VM::extra_kernel_args`.
- **`Admin` no longer implies `HostExec`** (`hv2-agent`). Every other capability
  is implied by the `Admin` wildcard, and every other tool acts on VMs the
  server manages; `sandbox.run` acts on the machine the server runs on. Leaving
  it in the wildcard would have granted host execution to every session already
  holding `Admin` the moment the tool shipped — a privilege expansion nobody
  would have written down. `AgentCapabilities::full()` now names it explicitly,
  so "full" still means full. `PolicyAction::HostExec` and
  `ToolCategory::GuestExecution` are likewise separate from their guest-side
  counterparts: a program in a guest cannot reach the host, and one on the host
  can, however well confined.
- **Documented the agent enforcement boundary** (`hv2-agent`, `hv2-api`). An
  audit of the security-shaped types found several that decide but never
  intercept, described as though they were active. `limits` claimed "real-time
  enforcement to prevent runaway agents"; `policies` claimed to control "what AI
  agents can and cannot do". Both are toolkits that take effect only where a
  caller consults them, and neither had a caller. `policies` has since been
  given an opt-in enforcement point on the MCP tool surface (see Added);
  `limits` remains consult-only, and its `RateLimiter` is *not* the limiter the
  MCP server uses — that is `McpConfig::rate_limit`, which was always enforced.
  `permissions` is wired into a request path by `hv2-api`'s permission
  middleware. `Operation.rate_limit`, published to agents through
  `GET /agentic/ontology`, is advisory: nothing reads it back to reject a
  request.
- The `vm.create` MCP schema advertises a structured `boot` object in place of
  the `boot_image` string, which no handler read.
- `/agentic/plans/execute`, as served by `create_router_with_state`, executes
  plans against the server's own VM inventory instead of simulating. Simulation
  remains available through `execute_plan` and is still tagged
  `"simulated": true`, so the two can never be confused.

### Known gaps
- **A device interrupt is delivered, but only as a side effect of a guest
  access.** `pending_interrupt` is polled after each I/O access, so a device
  whose condition becomes true while the guest is *not* touching it -- input
  arriving on a serial port, a timer expiring -- has no way to say so until
  the guest happens to ask. That is enough for a UART the guest is actively
  driving and is not enough in general.

### Known gaps
- **No vsock data has moved yet.** The driver is bound and the guest agent is
  listening on port 1024 inside, but a host-initiated connection stays in
  `Connecting`: the guest never answers, so the host-to-guest packet is not
  completing through the receive queue. Enumeration and negotiation are done;
  the data path is not, and `vm.exec` remains an API with nothing behind it.
- **A device interrupt still needs a guest access to be noticed in one case.**
  `pending_interrupt` is polled after an access; self-raised interrupts go
  through `InterruptSink` instead. Devices that use neither -- currently the
  virtio transport -- cannot signal the guest at all.

### Known gaps
- **vsock still moves no data, and the reason is now specific.** With the
  publish-and-signal path in place, a host-initiated connection still stays in
  `Connecting`, and the device can see why: the guest's driver has programmed
  all three ring addresses for the receive queue (`desc`, `avail`, `used`, and
  `QUEUE_READY` set, size 256) but `avail_idx` reads 0 and the descriptor table
  and available ring are both **all zeros** in guest memory at the addresses
  the driver itself supplied. So the device is not failing to find posted
  buffers -- there are none to find. Whether Linux's `virtio_vsock` driver
  never filled the queue, or filled it somewhere this VM's view of guest memory
  does not reach, is the next thing to establish. Writes in the other direction
  are known good: this is how the kernel image gets into the guest.
- **`vm.exec` cannot reach a guest through the tool surface at all**, for a
  reason upstream of the above: nothing on the MCP path ever attaches a vsock
  device. `LocalVmHost::start` never calls `attach_guest_channel`, `VmSpec` has
  no field for a guest CID, and nothing merges `vsock_kernel_args()` into the
  guest's command line -- only the boot probe does that, by hand. The host-side
  chain from `vm.exec` down to `VsockDevice` is otherwise unbroken and drives
  the emulated device directly rather than the host's own `AF_VSOCK` stack.
### Known gaps
### Known gaps
### Known gaps
### Known gaps
- **The PIT models the interface, not the interrupt** (`hv2-core`).
  `TimerDevice` raises IRQ 0 on the userspace PIC only, and unlike the keyboard
  and the serial port it was left that way deliberately: KVM is asked for an
  in-kernel PIT, the guest's clock comes from there, and delivering this
  device's tick as well would give the guest two per period and a clock that
  runs fast. Said in the type's documentation, because "raises IRQ 0" is
  otherwise a reasonable thing to assume from the code.

### Known gaps
- **`AgentPolicy` quotas and rate limits are recorded, not enforced**
  (`hv2-agent`). `allows` consults `enabled` and `permissions` and nothing
  else, so a `max_vms` of five does not stop a sixth, and
  `PolicyError::QuotaExceeded` is never constructed. Both fields now say so, in
  the style the sibling module already uses -- the module documentation
  explains that `PolicySet` *is* wired up, which made silence about these read
  as endorsement. Enforcing them needs usage counters that do not exist:
  `PolicyContext` carries an agent id and a clock, not a tally, and where such
  a tally should live is a design decision rather than an oversight.

### Fixed
- **Secure boot verifies signatures** (`hv2-core`). It had admitted any
  component whose claimed signer's subject string matched a trusted entry
  (to 2026-09-22), then refused every signed component. Now each signature is
  checked against the trusted database entry's public key, a DER
  SubjectPublicKeyInfo, never the certificate travelling with it. It covers
  `BootComponent::signed_message()`: a domain separator, the component type
  and the image digest. RSA PKCS#1 v1.5 and ECDSA P-256/P-384 are supported,
  and validity windows, status and dbx-listed keys are honoured. This is
  HyperMachine's own format, not UEFI Authenticode.
- **`FipsMode::Strict` refused nothing** (`hv2-core`). Documented as "fail if
  non-FIPS operation attempted", it was never read: `AlgorithmNotApproved`
  was defined and never returned, and `Strict` behaved exactly like
  `Enabled`. Now every operation is checked against IronCrypto's `ic-fips`
  before it runs. The post-quantum algorithms, which come from RustCrypto
  and outside the boundary `ic-fips` self-tests, are refused with a reason.
- **FIPS modes drew keys from ChaCha12** (`hv2-core`). `Enabled` and `Strict`
  now construct only after `ic-fips` runs IronCrypto's pre-operational
  self-tests, and they take random bytes from an SP 800-90A HMAC_DRBG
  (`ic-drbg`). `Disabled` is unchanged. None of this is CMVP validation.
- **RSA-4096 key generation and signing panicked** (`hv2-core`, in IronCrypto's
  `ic-rsa` 0.1.3), which under `panic = "abort"` ends the process. They were
  refused with `UnsupportedAlgorithm` until IronCrypto 0.2.2 fixed the cause;
  now RSA-4096 has an end-to-end test like every other size. Every offered
  RSA signature algorithm is now tested, where two were.
- **AES-128-GCM did not work** (`hv2-core`). It was listed among the approved
  algorithms, `AesKeySize::Aes128` generated 16-byte keys, and
  `aes_gcm_encrypt`/`aes_gcm_decrypt` accepted them, but the implementation
  built IronCrypto's `Aes256Gcm` for every key, so every AES-128 call failed.
  It had been broken since the move to IronCrypto. The cipher now follows the
  key length, and AES-128 is checked against GCM-spec Test Case 2.
- **A process limit that counted the user, not the workload** (`hv2-sandbox`,
  Linux). `Control::ProcessCount` set `RLIMIT_NPROC` beside the cgroup's
  `pids.max`. `RLIMIT_NPROC` counts every task the user owns, host-wide and
  threads included, so `SandboxSpec::untrusted`'s default of 64 had every
  spawn that forked refused with `EAGAIN` whenever the user already ran more
  than 64 threads. Linux now relies on `pids.max`, which counts only the
  workload's cgroup.
- **A new root plus a PID namespace could not start on Ubuntu**
  (`hv2-sandbox`, Linux). The fresh `/proc` was mounted after the pivot, when
  the kernel no longer lets a user namespace mount one (`EPERM`). It is now
  mounted inside the new root before the pivot. WSL2's kernel allowed the old
  order, which is why it went unseen.
- **hv2-sandbox's containment tests had never run in CI.** On
  `ubuntu-latest` every one skipped itself, because AppArmor blocks user
  namespaces there and no cgroup is writable. The new *Sandbox Containment*
  job grants both, and fails if the probe reports fewer than all eight
  controls or if any test skips. Both bugs above were found by it.
- **Four more parameters that were accepted and ignored** (`hv2-agent`).
  - A **disabled tool was hidden, not refused**. `McpTool::enabled` was
    filtered in `list_tools` and never checked on the call path, so a tool
    disabled in future would still run for anyone who knew its name. Nothing
    can disable one today, which is why it was worth closing before something
    can.
  - **`agent.send` could not be called as documented.** Its schema names the
    parameter `target_agent`; the handler read `target_agent_id`, so a
    schema-conforming call failed on a missing parameter it had supplied under
    the documented name. Both are accepted now, since the undocumented one has
    been the only one that worked.
  - **`guest.file.write` ignored `encoding`.** The schema offers `text` and
    `base64`; a base64 payload was forwarded as literal base64 text, writing
    the characters of the encoding rather than the bytes they stand for, with
    the caller told it succeeded. There is no decoder here, so the encoding is
    refused rather than mis-delivered.
  - **`guest.file.read` ignored `max_size_kb`**, so the request reaching the
    guest agent carried no bound at all. It is carried through now.
- **`vm.create` over the MCP tool path dropped the kernel** (`hm-cli`). It
  deserialised a `CreateVmRequest` carrying `boot` and then called the
  five-argument `create_vm`, which hardcodes `boot: None`. An agent that
  supplied a kernel got a success record back and a VM with no guest code in
  it. The REST handler on the same request type already called
  `create_bootable_vm`; only the tool path dropped the field.
- **Three of four system prompts told agents that scripts run inside the guest**
  (`hm-cli`). `vm.execute_script` evaluates a Rhai expression on the *host*
  against a read-only view of a VM -- four scope variables and no I/O -- and
  `SystemPrompts::generic` had been corrected to say so, while the OpenAI,
  Anthropic and Gemini prompts still said "Execute scripts within VMs". A wrong
  prompt is worse than a wrong schema: it shapes the agent's plan before any
  schema is read.
- **The ontology taught that same tool as a shell** (`hm-cli`). Its only
  example was `echo 'Hello, World!'` returning `{"success": true, "output":
  "Hello, World!
", "exit_code": 0, "execution_time_ms": 15}` -- an input the
  engine cannot run and an output shape it never produces -- and the declared
  `ScriptResult` type promised the same four fields. Both are served verbatim
  to agents through `/agentic/schema` and the vendor tool exports, so the wrong
  shape was taught everywhere. The example is now a Rhai expression over the
  VM's scope, and `ScriptResult` says what the engine actually returns: the
  final expression's value, as JSON.
- **No tool call was bounded in time** (`hv2-agent`).
  `McpConfig::default_timeout` documented itself as the default tool timeout
  and `ToolCallRequest::timeout` as a per-call override; neither was ever read,
  and `call_tool` awaited without limit. A hung `vm.exec` or `sandbox.run` held
  the request forever and held its concurrency permit with it, so one stuck
  guest could take the surface down while every field that promised otherwise
  sat unused. Both are honoured now.
- **`agent.claim` handed out the access it advertised as a restriction**
  (`hv2-agent`). Its description promises exclusive access and that it
  "prevents other agents from modifying" a VM. What it did was append the id to
  the calling session's `owned_vms` with no checks at all -- and `owned_vms` is
  the authorisation gate (`session_owns`) for `vm.delete`, `vm.exec` and the
  rest. So claiming another agent's VM did not protect it, it granted full
  access to it. A claim held by another session is now refused, and the reply
  says plainly that this server keeps no timed leases rather than implying the
  `duration_seconds` it accepts means something.
- **The microVM sandbox claimed a confinement it discarded** (`hv2-agent`).
  `MicroVmSandbox::controls` reported `Control::ProcessCount` as enforced while
  `max_processes` never left the host -- the name appears nowhere in the crate.
  Because `unenforced` came back empty, and this crate defines that as "every
  requested control was applied", a caller asking for one process was told the
  limit held while the guest could fork freely. It is now refused with a reason,
  which is the pattern the sandbox crate already prescribes.

  The test covering it asserted that *every* control was enforced, which is what
  kept the claim alive: it agreed with the advertisement rather than checking
  the behaviour.
- **The looser of two deadlines won** (`hv2-agent`). `wall_clock.or(cpu_time)`
  returned the wall clock whenever one was set, so one second of CPU inside a
  ten-minute wall clock bounded at ten minutes, with both controls still
  reported as enforced. It takes the minimum now, as `AgentVM` already did for
  the same choice.
- **Two tool parameters were accepted and dropped** (`hv2-agent`). `guest.exec`
  read `timeout`, while its schema and the sibling `vm.exec` path both say
  `timeout_seconds`, so a caller's deadline was silently replaced by the
  default. `vm.create` never read `gpu_enabled` or `network_enabled` -- `VmSpec`
  has both fields and the host forwards them, the dispatcher just never looked
  -- so every VM built through that surface had networking off while the
  schema documented a default of `true`.
- **An injected keystroke never reached the guest** (`hv2-core`).
  `KeyboardDevice::inject_scancode` is a public API for "give the guest a
  keystroke", and it raised IRQ 1 only on the userspace `Pic8259` -- which a
  guest whose interrupt controller lives inside the hypervisor never reads. The
  byte went into the output buffer and the guest was never told. It also had an
  inherent `has_pending_interrupt` that the dispatch layer could not see,
  because the `Device` trait method did not exist: exactly the defect the RTC
  carried and its own comment describes, left in the device beside it. Both
  paths are wired now.

  Found by the sweep this session's failures argued for -- looking deliberately
  for an API that describes an effect nothing performs, rather than waiting for
  each one to surface as a hang.
- **Three defects between the guest channel and the API in front of it**
  (`hv2-core`, `hv2-agent`), each of which made a working transport look like a
  dead guest, and none of which the boot probe could have found -- it drove the
  device by hand, so it never used the API the way an embedder must.

  **Queued was not delivered.** A host-side packet sits in the device until
  something moves it into a receive buffer the driver posted and signals the
  used queue. The probe did that after every step; nothing else did. So
  `exec_in_guest` queued a connection request no guest ever saw and then timed
  out reporting that the guest might not be running. Delivery is now driven by
  the device itself, through `PendingWake`: queueing a packet says so, and the
  VM delivers it on a dedicated thread. A rule the caller has to remember is
  not a design, and this one had exactly one caller who remembered.

  **The kernel argument was reported, not applied.** `attach_guest_channel`
  returned the `virtio_mmio.device=` argument a guest needs and left putting it
  on the command line to the caller -- who cannot have written it down, because
  the device did not exist when the boot source was described. A caller who
  misses it gets a guest that boots perfectly and enumerates nothing, which
  reads as a broken device. The VM now records the argument at attach and
  applies it when the image is loaded.

  **The host port was a constant.** `VsockChannel` always connected from port
  2048, and a closed connection keeps its port pair until it is forgotten, so
  the *second* call on a VM was refused for colliding with the first -- worse
  than the concurrency limit it was recorded as. Ports are now allocated from
  an ephemeral range that rotates: freeing a port does not hand it straight
  back out, because the guest may still hold the other end and a reused pair
  goes unanswered. The client also forgets a connection when it drops, and
  treats a refusal as retryable within the caller's timeout -- an agent serving
  one caller at a time is briefly busy rather than absent.
- **A guest could wait on an interrupt that only its own idleness prevented**
  (`hv2-core`). Interrupts raised by device code were delivered by a task on the
  same tokio runtime as the vCPU loop -- and the vCPU loop calls `KVM_RUN`,
  which is a blocking ioctl. While the guest runs it does not return, and while
  the guest is *idle* it does not return for a long time, because KVM halts the
  vCPU in the kernel and waits there for an interrupt. Either way it occupies a
  runtime worker.

  So the two could meet in the middle: a halted guest waiting for an interrupt,
  and the interrupt that would wake it queued behind a worker the guest itself
  was occupying. Nothing deadlocked outright -- the guest woke on the next timer
  tick or console byte and found data that had been there all along -- so it
  presented as seconds of latency, intermittently, which is far harder to see
  than a hang. A trace makes it plain: the delivery thread logs its last line,
  then two interrupts are queued with `sent=true` and neither is ever acted on.

  Delivery now runs on a dedicated OS thread. Measured on the configuration that
  showed it worst -- an idle guest with a quiet console -- the agent round trip
  went from 0 of 1 runs answering to 4 of 4.

  This is also why the vsock round trip had been intermittent, and why neither
  an edge pulse nor a held level line changed anything: the trigger mode never
  mattered, because the line was not being driven at all.
- **The vsock operation numbers were each one below the specification's**
  (`hv2-core`). This is why no data ever moved over a channel whose handshake
  worked perfectly. `REQUEST` (1) and `RESPONSE` (2) happened to be correct;
  everything else was wrong. What the host sent as `RW` arrived at a Linux
  guest as `SHUTDOWN` with flags of zero -- which that stack handles by doing
  nothing at all: no data delivered, no reply, no reset, and not one line in
  the guest's log. In the other direction the guest's real `RW` (5) was read as
  `CREDIT_UPDATE` and its `CREDIT_UPDATE` (6) as `CREDIT_REQUEST`, so a reply
  that did arrive was discarded as a bookkeeping packet.

  Twenty tests covered this device and all twenty passed against the wrong
  table, because each compared the device with itself: a test that asserts
  `op::RW == op::RW` passes against any numbering. The replacement test writes
  the eight values out from section 5.10.6.1 of the specification instead.

  Found by having the guest agent write before reading, which made the guest
  send a packet of its own -- the first packet in the whole project whose
  operation number came from Linux rather than from this codebase, and it did
  not match.
- **A virtio interrupt was pulsed rather than held** (`hv2-core`). A virtio
  interrupt is level-triggered: the driver clears it by writing `InterruptACK`,
  and a line asserted and released before that acknowledgement can be dropped
  between one delivery and the next. `InterruptSink` gained `assert_line` and
  `deassert_line` for it, defaulting to the old pulse so a sink that predates
  them is no worse than it was; the transport holds the line while any status
  bit is outstanding and releases it when the driver has acknowledged them all.
- **The device model and the guest were reading different memory**
  (`hv2-core`). This is the root cause of everything below it. `VM::new`
  created a `GuestMemory` and the backend separately allocated the pages it
  registered with the hypervisor -- two buffers. The guest ran in the
  backend's; every emulated device read and wrote the other one. So a virtio
  driver published descriptors into memory the device could not see, and the
  device wrote replies where the guest would never look.

  Nothing caught it, and the reason is worth recording: the boot path writes
  the kernel image through the *backend*, so guests booted perfectly, printed,
  ran userspace and took an interactive shell. Only a device that reads guest
  memory could notice, and until virtio-vsock was driven by a real Linux driver
  there was none. The symptom was a receive queue whose descriptor table and
  available ring read as all zeros at the addresses the driver had just
  programmed -- which reads like a driver that posted no buffers, and was
  really a device looking at the wrong pages.

  `GuestMemory::adopt_backend_pages` points the regions at the backend's
  allocation and releases its own, called from `VM::provision` as soon as the
  backend VM exists. `HypervisorBackend::guest_memory_host_addr` is how a
  backend reports pages it owns; the default is `None`, meaning the caller's
  allocation was already the right one.
- **A timer test measured the host's scheduler rather than the timer**
  (`hv2-core`). It counted PIT ticks across a real wall-clock second and
  allowed 15 to 21. The interval uses `MissedTickBehavior::Skip`, which is
  right for a timer and means a loaded machine genuinely loses ticks, so the
  test failed under parallel builds for a reason unrelated to the code -- it
  had done so repeatedly. It runs on paused time now, where the count is exact
  (19) and the assertion fails only if the configured period changes.
- **The transmit interrupt was never delivered, for three separate reasons**
  (`hv2-core`). Each one hid the next.
  1. `IIR` gated the transmit interrupt on a `thr_empty` flag that was set
     false on every write to the transmit register and only set true again
     when the *host* drained the buffer. So after the first byte, the register
     that a driver's handler reads to find out why it was interrupted said
     "nothing to do" -- forever. This device transmits the instant the guest
     writes, so the holding register is empty again before the write returns.
  2. The interrupt pulse was wired into `handle_exit_static` only, and a
     single-vCPU guest takes the instance path. The plumbing was correct and
     ran zero times; a trace counting pulses reported exactly none.
  3. A FIFO reset erased the transcript, fixed earlier in this release, which
     is why the first two were invisible: the boot log looked empty for a
     reason that had nothing to do with interrupts.
- **A correction to an earlier diagnosis in this changelog.** An entry here
  previously said the guest "writes `IER = 0` every time and never sets the
  `OUT2` bit in `MCR`", concluding it ran the port without interrupts. That
  was wrong, and wrong in an avoidable way: it was measured from a capture
  that never reached the tty driver's startup, because the logging needed to
  see the registers slowed the guest enough that it never got there. Traced
  properly -- narrow filter, full boot -- the driver writes `IER = 0x07`
  sixty-seven times and `MCR = 0x0b`, `OUT2` included. It was asking for
  interrupts all along and not getting them.
- **The initrd was placed where the kernel unpacks itself** (`hv2-core`). It
  went to a fixed 32 MB. A compressed kernel unpacks into `init_size` bytes
  starting from where it will run -- 62 MB from 16 MB for the kernel tested
  here -- so 32 MB is *inside* that region for any kernel of ordinary size, and
  decompression wrote straight over the initrd. The kernel then reported
  `invalid magic at start of compressed archive` about bytes it had destroyed
  itself, fell back to treating it as a block device, and panicked with
  `Unable to mount root fs`. The initrd is now placed as high as it will go,
  under the header's `initrd_addr_max`, clamped to the guest's memory, page
  aligned, and refused with "give the guest more memory" if it cannot be
  placed clear of the unpack region. Two tests that asserted the fixed address
  now assert the property instead, since the constant is what hid the
  collision.
- **A FIFO reset erased the console transcript** (`hv2-core`). Linux resets
  both FIFOs when its 8250 driver takes the port over from earlyprintk, and
  `SerialDevice` responded by clearing the transmit buffer -- so every guest
  that got far enough to initialise its serial driver properly wiped its own
  boot log on the way past, and the VM looked as though it had never printed at
  all. On real hardware a transmit-FIFO reset discards bytes that have not gone
  out yet; here a THR write *is* the transmission, so there is nothing unsent
  to discard and the buffer is the transcript. The receive direction still
  discards, because unread input is exactly what that reset is for.
- **Every device access was four bytes wide, whatever the guest asked for**
  (`hv2-core`). `IoDeviceHandle`/`MmioDeviceHandle` built a `[u8; 4]` and
  handed the whole thing to the device, discarding the access size the exit
  had reported. Register files are byte-wide and their reads have side
  effects, so a one-byte `inb` of a UART made the device pop its receive
  buffer *and* clear its interrupt-identification register; a one-byte `outb`
  of a character wrote the three registers after the target with the padding
  bytes, clearing interrupt-enable, FIFO-control and line-control on every
  character printed. It looked like it worked, which is why it survived a
  kernel boot. The width now travels with the access and a device is handed
  exactly the bytes the guest asked for.
- **An unhandled guest exception livelocked the VM** (`hv2-core`). Only a
  double fault stopped the VM; every other exception was logged at warn level
  and the vCPU resumed, which re-executed the faulting instruction and took the
  same exception again, forever. A guest that hit one stopped making progress
  while the VM stayed `Running` and nothing said why -- observed as roughly
  60,000 exits a second, all identical. An exception reaches userspace only
  because the backend could neither handle nor emulate it, and this VMM does
  neither and cannot yet inject one back into the guest, so it stops and
  reports the vector. `KVM_SET_VCPU_EVENTS` would make injection possible and
  turn this into the fallback rather than the whole answer.
- **The PIT refused wide reads and dropped wide writes** (`hv2-core`, found by
  an audit prompted by the three device defects a kernel boot turned up).
  `TimerDevice::read` returned `Err` for any access that was not exactly one
  byte -- and an error there stops the VM -- while `write` consumed `data[0]`
  and silently ignored the rest. Both now walk consecutive registers a byte at
  a time, which is also what the channel latch semantics require. The same
  audit found the same shape in `IdeController` and `VgaDevice`; neither is
  registered with the device manager, and both now say so in their module
  docs, along with what wiring them up would require.
- **The setup header was truncated at the length it had in 2009** (`hv2-core`).
  `create_boot_params` copied a fixed `0x1f1..0x250` out of the bzImage, which
  was the whole header under boot protocol 2.09 and has not been since. The
  header does not have a fixed length -- the image says where it ends, at
  `0x202 + the byte at 0x201` -- so everything past 0x250 reached the guest as
  zero. `init_size` at 0x260 is the field that bites: the kernel computes its
  stack pointer from it, so zero put `%rsp` somewhere unmapped and the guest
  triple-faulted on the first `push`, with no console, no exception, and a
  vCPU that KVM had already reset. The header extent is read from the image now
  and clamped at both ends, since it is a guest-supplied number deciding how
  much gets copied.
- **Three devices that could not work behind the device manager** (`hv2-core`).
  All three shared a shape: correct when a unit test called them directly, and
  broken the moment a guest did. `SerialDevice::read` refused anything but a
  single byte, and the refusal reached `handle_exit` as a device error that
  stopped the VM -- so a kernel probing the port with a word read killed its own
  guest, where hardware would simply have answered; its `write` silently dropped
  every byte after the first. `RtcDevice` and `KeyboardDevice` decoded the
  absolute ports 0x70/0x71 and 0x60/0x64, but `DeviceManager` passes
  `port - base_port`, so every real access arrived as a small offset, fell
  through to an error arm, and stopped the VM. A 16550 and an i8042 are
  byte-wide register files: a wide access now walks consecutive registers, and
  a port the device does not implement reads as absent rather than as a
  failure. Found by booting a kernel against them, one after the next.
- **A search hit returned the whole payload when it happened to be small**
  (`hv2-context`, found by its own integration test). Previews were bounded in
  the payload store and nowhere else, so an inline payload -- anything under the
  8 KiB externalization threshold -- came back from `search` in full, once per
  hit. A search over a long session was then as expensive as re-reading it,
  which is the exact cost the crate exists to avoid. The index bounds previews
  itself now, whatever the storage decided.
- **A Linux kernel was handed no memory map and no CPU** (`hv2-core`).
  `BootSource::Linux` has always described itself as implementing the Linux
  boot protocol. Running one found two pieces of it missing. `boot_params`
  carried no `e820` map: the byte at `0x1e8` was zero and the table at `0x2d0`
  was empty, and a guest booted this way runs no BIOS, so there is no
  `INT 15h` for the kernel to fall back on -- it finds no RAM at all and stops
  before it has a console to say so on. The map is built now from the guest's
  memory size, which `LoadedBoot::set_memory_size` threads in from the VM
  (separate from `load`, because callers validate images before a VM exists),
  and asking for the memory regions without one is refused rather than
  answered with an empty map. Separately, no KVM vCPU was ever given a CPUID
  configuration: `set_cpuid` and `get_supported_cpuid` were both written and
  neither was ever called, so the guest's `CPUID` reported no vendor, no
  features and a maximum leaf of zero. A Linux kernel asks within its first
  few dozen instructions. `KvmVm::create_vcpu` now applies the host's
  supported set. The visible effect is a guest that executes instead of
  spinning: it now runs and triple-faults, which is a failure that can be
  worked on. `examples/linux_boot_probe.rs` is the program that reports it.
  The 32-bit protected-mode entry state itself was verified separately and is
  correct -- a hand-assembled 32-bit image entered at 1 MB executes and drives
  COM1 -- so what remains is specific to the Linux path. The kernel still does
  not boot; nothing here claims otherwise.
- **`HypervisorPlatform::detect` reported KVM on hosts that could not use it**
  (`hv2-core`). It tested `Path::new("/dev/kvm").exists()`, which is true
  wherever the module is loaded -- including the very common case of a user not
  in the `kvm` group. `detect` then returned `Kvm` and every call after it
  failed with a permission error naming none of this. It opens the device now,
  which is the question it was always asking. Verified both ways on one
  machine: as root `Kvm`, unprivileged `Tcg`. Same shape as
  `SetInformationJobObject` succeeding not meaning memory is capped.
- **A container runtime that reported success for things that never happened**
  (`hv2-core`). `ContainerRuntime::start` invented a PID — `1000 + n` — and
  marked the container `Running`, so a caller could not tell it from a working
  runtime: the state was right, the PID was plausible, and nothing was confined
  or even executing. Writing the test for that turned up the same defect beside
  it: `kill()` returned `Ok(())` for a container in any state other than
  `Running`, reporting a signal delivered to a process that did not exist. Both
  refuse now, and the module says plainly that it models the OCI spec without
  implementing it. `Container::start` is unchanged and stays honest — it takes a
  PID from its caller, so whoever supplies one is the party that knows it is
  real.
- **The Linux sandbox claimed isolation the workload could see through**
  (`hv2-sandbox`). Found by running it on a real kernel rather than
  cross-compiling for one. `/proc` and `/sys` are not ordinary directories —
  each is a view of the namespace it was *mounted in* — so an inherited pair
  left a workload correctly PID 1 in its own namespace while it enumerated 48
  host processes, and showed only loopback on netlink while `/sys/class/net`
  listed the host's interfaces. "Cannot signal" was true and "cannot see" was
  not. Both namespaces now carry `CLONE_NEWNS` and remount the filesystem that
  describes them, and both probes rehearse the remount rather than only the
  `unshare`.
- **`best_effort` attempted controls the probe had already refused**
  (`hv2-sandbox`). On a host without cgroup delegation it promised to run with
  whatever was available and then failed trying to create a cgroup its own
  probe had reported unavailable. `Sandbox::run` now filters the spec through
  `SandboxSpec::without_controls` before handing it to a backend, so no backend
  can attempt a control its probe rejected.
- **Boot admission was decided after the backend had already been asked for a
  partition** (`hv2-core`). `VM::provision` called `backend.create_vm` first, so
  a refused image had still cost hypervisor resources — and on a host where
  `create_vm` fails the refusal was masked by the backend's error entirely.
  Resolution, admission, and the memory-fit check now all happen before the
  backend is touched.
- **A flaky PIT timer test** (`hv2-core`) asserted a background task's
  wall-clock throughput. The timer uses `MissedTickBehavior::Skip`, so under a
  loaded machine ticks are dropped rather than queued and the count falls short.
  It now drives `tokio::time::pause`/`advance` against virtual time, bounded so
  a timer that never ticks still fails. Adds `tokio`'s `test-util` feature as a
  dev-dependency.
- **The image allowlist was never consulted before booting an image**
  (`hv2-core`). `ImageRegistry`'s own doc comment claimed admission checks that
  "the scheduler and VM provisioning path call before launching workloads";
  neither did. `check_admission` was reachable only from an advisory REST
  endpoint and tests, so an image could be denied or revoked in the registry and
  still boot. There is now a real enforcement point (see Added), and the doc
  states what is and is not on it.
- **`AgentVMBuilder` had no setter for `capabilities` or `sandbox_config`**
  (`hv2-agent`). Both fields existed, were passed to `ScriptEngine` and
  `Sandbox`, and were unreachable from any caller — so every `AgentVM` ran with
  the defaults and neither control could be tightened. Added
  `AgentVMBuilder::capabilities` and `AgentVMBuilder::sandbox`.
- **`SandboxConfig::max_cpu_time` bounded nothing** (`hv2-agent`). Script
  execution was bounded only by the builder's `script_timeout`, so a caller who
  tightened the sandbox limit got no effect. `AgentVM::effective_script_timeout`
  now takes the stricter of the two.
- **A flaky `hv2-runtime` health test** raced a 1 ms `check_interval`: it
  recorded a probe and immediately asserted no check was due, which fails if the
  thread is descheduled for a millisecond. It now uses a long interval, which a
  never-checked VM is due under regardless.
- **Two rustdoc warnings** (`hv2-agent`, `hv2-core`) — a redundant explicit link
  target and an unresolved link to `LoadedBoot::entry_point` — restoring the
  0-warning rustdoc build.
- **`ScriptEngine` never enforced its capability set** (`hv2-agent`). The engine
  was constructed with a `CapabilitySet` and then never consulted it, so an
  engine deliberately built with no capabilities handed scripts the same VM view
  as a fully privileged one. `execute` now requires `Capability::VmRead`.
- **`execute_script` was described to agents as running inside the guest**
  (`hv2-api`, `hm-cli`). It evaluates a Rhai script *on the host* against a
  read-only view of the VM — there is no in-guest agent — and the scope holds
  four scalars, not the "VM control operations" the ontology advertised. Four
  descriptions across the REST ontology, the CLI ontology, the CLI MCP server,
  and the LLM adapter prompt were corrected, and the documented example was
  changed from `echo 'Hello'` (a shell command Rhai cannot parse) to Rhai.
- **`vm.metrics` returned hard-coded zeros for every counter** (`hv2-agent`).
  Zero is a measurement; an agent reading 0% CPU on a busy VM would draw the
  wrong conclusion. Unmeasured fields are now `null`.
- **Multiboot `mods_addr` pointed at the module data rather than the module
  descriptor array** (`hv2-core`, WHPX). A Multiboot kernel walking that pointer
  read its module's contents as if they were addresses, so it would silently
  fail to find its initrd. Module command-line strings were never written at
  all.
- **Ontology plan steps with no dependencies executed in nondeterministic
  order** (`hv2-api`): `topological_sort` seeded its queue from a `HashMap`, so
  independent steps ran in hash order and a plan that happened to work was a
  coin flip. Ties now break toward declaration order.
- **A `stop()` racing a `launch()`** reported the resulting `InvalidState` as a
  VM failure (`hv2-core`).
- `GpuTopologyMap::devices_on_host` excludes allocated devices; its doc comment
  said otherwise.
- Clippy lints introduced by a newer toolchain (`float_literal_f32_fallback` in
  `hm-gui`, `for_kv_map` and an unused macOS import in `hv2-core`), restoring a
  `-D warnings` clean build on every supported target.

### CI
- **The release workflow never ran because of a billing block, not a defect.**
  All four build jobs at tag `v1.1.0` reported `steps: []` and no runner, and
  the check annotation reads "The job was not started because recent account
  payments have failed or your spending limit needs to be increased." No
  amount of workflow repair fixes that. Real defects behind it were fixed
  anyway, so the first run after billing is resolved has a chance: `protoc` was
  never installed although `hv2-cli` pulls in `hv2-api`, whose build script
  needs it; the aarch64 Linux target was built through `cross` in a container
  the host's `protoc` could not reach, and is now cross-compiled directly with
  `gcc-aarch64-linux-gnu` and an explicit linker.
- **Three workflow steps that had never run once** were repaired. `Miri` asked
  for the `miri` component on the *stable* toolchain: the job installs nightly,
  but `rust-toolchain.toml` pins `channel = "stable"` and overrides whatever the
  action installed, so bare `cargo miri` ran on a toolchain that never ships it
  — the same fix the HV1 jobs already carry. `Coverage` and `Benchmarks` both
  died before doing any work because `hv2-api`'s build script runs `prost-build`
  and neither workflow installed `protoc`, which every building job in `ci.yml`
  does. The `CLA` check pinned `contributor-assistant/github-action@v2`, a tag
  that does not exist — the action publishes only `vX.Y.Z` — so it failed to
  resolve on every pull request; note that repairing it makes an inert check
  enforce again. `Benchmarks` remains red for a separate reason: the action is
  configured with `tool: 'cargo'`, which parses libtest format, and the repo's
  benches are criterion, which does not emit it — `--output-format bencher` is
  not the fix, as it prints no `test <name>` prefix.


Master had been red since June, for reasons predating this work. Six
failures were stacked behind one another, each hidden by the one in front:

- **Tests `include_bytes!`d gitignored build artifacts.**
  `examples/guest_code/*.img` are `build.sh` outputs excluded by
  `.gitignore`, so a clean checkout failed to *compile*, which took down
  `cargo check` for `hv2-core` and cascaded into most jobs.
  `guest_code_integration.rs` and `guest_execution.rs` now skip when an
  image is absent, the way `exit_handling.rs` already skips without a
  hypervisor.
- **The HVF backend could never link on Apple Silicon.** It is built on
  Hypervisor.framework’s VMX API, which exists only on Intel Macs, but was
  gated on `target_os` alone. `cargo check` does not link, so this passed
  every cross-target check for months. Now gated
  `all(target_os = "macos", target_arch = "x86_64")`; Apple Silicon falls
  through to TCG.
- **`hv2-net` used `libc` on macOS without depending on it** — declared
  only under `cfg(target_os = "linux")`.
- **The ARM64 job asked an x86-only crate to build for ARM.** `hv1-core`’s
  own manifest says ARM belongs to `hv1-arm`; the step was removed rather
  than papered over. If `hv1-core` gains an ARM mode, it should return.
- **`coverage.yml` passed `--codecov` and `--html` to one `cargo llvm-cov`
  invocation**, which rejects the combination outright. Now one
  instrumented run plus two reports.
- **Four tests assumed the host had a working hypervisor** and failed on
  runners where `/dev/kvm` exists but is not accessible. The skip lives in
  the shared helper so later tests inherit it.

The HV1 jobs now pin an exact nightly (`nightly-2026-08-17`, the toolchain
that produced the first all-green run). Unpinned, they broke four times in
a day for reasons unrelated to any commit here: a new required method on
`core::iter::Step`, a renamed `rustc-abi` value, `unused_must_use` becoming
an error, and a yanked `spin` release. Note that `rust-toolchain.toml` pins
`channel = "stable"` and overrides the installed default, so those steps
name the toolchain explicitly; keep the date in the `with:` blocks and the
commands in step. `coverage.yml` and `security.yml` remain unpinned — they
did not break and use nightly for different tooling.

### Dependencies

- `x86_64` 0.15.4 → 0.15.5 — a recent nightly added required methods to
  `core::iter::Step`. The two are mutually exclusive by toolchain vintage.
- `bootloader` 0.11.15 → 0.11.17 — 0.11.15’s vendored target specs carry
  `"rustc-abi": "x86-softfloat"`, which current nightly rejects; 0.11.17
  ships `"softfloat"`. Its build script still fails to build its UEFI
  stage (`lock_api` 0.4.10, `can’t find crate for std`), reproducible on
  other nightlies and for the host target, so that step is
  `continue-on-error` pending an upstream fix.
- `spin` 0.9.8 → 0.9.9 — 0.9.8 is yanked.

## [1.1.0] - 2026-06-04

### Added
- **Complete agentic tool ontology** (`hv2-agent` / `hv2-api`): a 30-tool MCP
  registry (vm / gpu / guest / snapshot / network / agent / system — including
  `vm.pause` / `vm.resume` and the `gpu.*` fabric tools) is the single source of
  truth, projected identically to the native MCP manifest and the OpenAI /
  Anthropic / Gemini tool-use formats. All four agent transports are verified in
  lockstep by drift-guard tests.
- **GPU acceleration fast paths** (`hv2-gpu` / `hv2-core`): WGPU compute
  pipelines are cached across dispatches (no per-call recompile), and
  `TRANSFER_TO_HOST_2D` / framebuffer scroll collapse contiguous regions to a
  single `memcpy`.
- **VFIO passthrough mmap fast path** (`hv2-gpu`, Linux): MMIO maps the BAR
  regions (parsing the sparse-mmap capability chain) for lock-free volatile
  access, falling back to positioned `pread` / `pwrite` only for non-mappable
  ranges.
- **Real post-quantum cryptography** (`hv2-core`): ML-KEM (FIPS 203), ML-DSA
  (FIPS 204), and SLH-DSA (FIPS 205) now delegate to the audited pure-Rust
  RustCrypto crates (`ml-kem`, `ml-dsa`, `slh-dsa`) with real
  keygen/encapsulation/sign/verify and canonical byte serialization, replacing
  the previous SHA-256/HMAC API placeholders. Gated behind the default `pqc`
  feature.
- **Real RSA** (`hv2-core`): RSA key generation and PKCS#1 v1.5 / PSS signing
  via the pure-Rust `rsa` crate (the `ring` backend cannot generate RSA keys).
- **Agent-driven VM workflow example** (`hm-cli`): `agent_vm_workflow` shows an
  AI agent discovering tools (OpenAI/Anthropic/Gemini schemas) and driving a
  full VM lifecycle (`vm.create` → `start` → `execute_script` → `delete`)
  through the typed `ToolExecutor`.
- **MCP workload example** (`hv2-agent`): `agent_mcp_workflow` drives a complete
  VM lifecycle over the `McpServer` tool surface — capability-scoped session,
  tool discovery, provision → boot → `guest.exec` → snapshot → resize → restore
  → teardown — and prints the resulting audit log.
- **LLM tool-schema example** (`hv2-agent`): `llm_tool_schemas` projects the MCP
  tool registry into the OpenAI, Anthropic, and Gemini tool-use formats.
- **Multi-agent orchestration example** (`hv2-agent`): `multi_agent_orchestration`
  shows role-scoped agents, exclusive VM claims (conflict-free coordination), and
  inter-agent messaging via `AgentOrchestrator`.
- **GPU-fabric reservation example** (`hv2-runtime`): `gpu_fabric_reservation`
  publishes a GPU VM class, reserves capacity with SLA tiers, consumes/releases
  slots, and cancels — exercising `CapacityManager`.
- **MCP workflow regression tests** (`hv2-agent`): `tests/mcp_workflow.rs` locks
  in the schema↔handler parameter contract for the common-workload tools.
- **Guest-command round-trip** (`hv2-agent`): new `guest.exec.status` MCP tool
  and `AgentSession::deliver_guest_response` API complete the `guest.exec` /
  `guest.file.*` loop — an agent submits a command, the guest-agent channel
  delivers the result, and the agent polls it to completion. Covered by a
  regression test and shown in `agent_mcp_workflow`.
- **Recursive planner** (`hv2-agent`): the GOAP planner now performs real
  recursive backward chaining with backtracking to satisfy action
  preconditions, replacing the previous single-level stub.

### Changed
- **Crypto enabled by default** (`hv2-core`): `default = ["ring", "pqc"]`, so
  AES-256-GCM/SHA use the validated `ring` backend out of the box. The insecure
  software AES-GCM fallback is removed — without `ring` the operations return
  `NotImplemented` instead of weak crypto.
- **README/docs**: reconciled crypto claims — "FIPS-approved algorithm
  implementations, not a FIPS 140-3 validated module"; AES-256-GCM only; added
  an ECDSA P-521 caveat; PQC described as real and RustCrypto-backed.

### Fixed
- **KVM/HVF FFI doc-comment corruption** (`hv2-core`): repaired control bytes
  (VT/FF/ESC/BEL) and a split `///` comment in the Linux (`kvm_ffi.rs`) and
  macOS (`hvf.rs`) backends that produced module-scope syntax errors — invisible
  on Windows (cfg-gated) but breaking Linux/macOS compilation and `cargo fmt`.
- **Clippy**: resolved lints surfaced by enabling `ring`/`pqc` and by the
  toolchain bump (`needless_return`, `collapsible_match`, `unnecessary_sort_by`,
  `manual_checked_ops`); workspace is `clippy -D warnings` and `cargo fmt`
  clean. Aligned `clippy.toml` MSRV to 1.95.
- **MCP tool schema/handler mismatch** (`hv2-agent`): the published tool schemas
  disagreed with the dispatcher, so agents following the advertised contract got
  wrong results — `vm.create` ignored `cpu_cores`/`memory_gb` (silently creating
  a 1-CPU/512 MB VM), and VM/snapshot/network tools advertised `vm_name`/
  `snapshot_name`/`network_name`/`interface_name` while the handler read
  `vm_id`/`snapshot_id`/`network`/`interface_id`. Schemas and handlers are now
  consistent and covered by regression tests.
- **Cross-platform build & test** (workspace): the `cfg(target_os = "linux")`
  paths — VFIO passthrough, the TAP network device, and the KVM FFI — now build
  and lint clean on Linux (previously: undeclared `libc` deps, an escaping
  borrow in `enumerate_gpus`, unconditional WHPX imports, and `derive(Default)`
  on >32-element arrays, all invisible to the Windows dev host). Backend-
  dependent tests skip gracefully where `/dev/kvm` is unavailable, so the full
  suite is green on Windows, Linux, and macOS.

### Performance
- Measured with Criterion on an AMD Ryzen 9 9900X (`cargo bench`): **O(1) agent
  spawn** — a copy-on-write clone is ~9 ns regardless of fleet size (constant at
  1/16/64 baseline units) versus a full copy at 206 µs–9.3 ms; CoW first-write
  fault 73 ns; guest-memory read/write 27–96 ns / 9–19 ns; MCP tool dispatch
  547 ns (47 µs for 64 concurrent); snapshot 18–21 ns; AES-256-GCM ~9–10 GiB/s
  (AES-NI). See the README Benchmarks table.

### Security
- Triaged RUSTSEC-2023-0071 (the `rsa` crate's Marvin-attack timing
  side-channel) in `deny.toml` with justification; no fixed upstream release
  exists and HyperMachine does not expose RSA as an online decryption oracle.

## [1.0.0] - 2026-03-25

### Added
- **TLS/HTTPS support** (`hv2-api`): `TlsConfig`, `build_rustls_config()`, and
  `serve_tls()` for encrypted API transport using rustls.
- **Permission middleware**: Graph-based permission middleware wired into the API
  server with resource scope hierarchy and role-based access control.
- **Fuzz testing targets**: 7 `cargo-fuzz` targets covering API parsing, VM config,
  agent messages, CPU instruction decoding, memory operations, PCI config, and
  interrupt controller state.
- **Integration tests**: 15 tests for `hv2-agent`, 31 for `hv2-cpu`, 15 headless
  CI tests for `hm-gui`, and 15 end-to-end stack tests for `hv2-api`.
- **End-to-end stack tests** (`hv2-api`): Full-router tests exercising health checks,
  VM CRUD lifecycle, runtime sessions, workload scheduling, Prometheus metrics,
  agentic ontology (JSON-LD), AI tool formats, feature toggling, and snapshots.
- **Feature-gated GPU** (`hv2-gpu`): `wgpu-backend` and `vulkan-backend` features
  with optional dependencies so the crate compiles with `--no-default-features`.

### Changed
- **Axum 0.7 → 0.8 upgrade**: Bumped `axum` workspace dependency from 0.7 to 0.8,
  migrated WebSocket `Message::Text` to `Utf8Bytes`, updated all route path parameters
  from `:param` syntax to `{param}` syntax across 7 source files.
- **Version bump**: Workspace version `0.1.0` → `1.0.0` across all 13 crates.
- **Documentation link**: Updated `documentation` field in `Cargo.toml` from invalid
  `docs.rs/hypermachine` to GitHub docs directory.

### Fixed
- **Axum route parameter syntax**: All VM CRUD routes in `rest.rs` and ontology routes
  in `ontology.rs` were using `{id}` (Axum 0.8 syntax) while depending on Axum 0.7,
  causing all parameterized routes to return 404. Fixed by upgrading to Axum 0.8.
- **Unsafe audit**: Added `SAFETY` comments to 33 unsafe blocks across 7 files
  (`kvm.rs`, `interrupt.rs`, `memory.rs`, `serial.rs`, `svm.rs`, `vmx.rs`, `vm.rs`).

## [0.3.0] - 2026-03-24

### Added
- **Graph-based hierarchical permissions**: DAG-structured permission system for
  agentic AI systems with resource scope hierarchy (Root → Org → Tenant → Project → VM),
  role inheritance with cycle detection, controlled delegation with attenuation and
  depth limits, permission resolution engine, and append-only audit trail.
  23 unit tests covering the full permission lifecycle.
- **Unikernel lifecycle integration tests**: 19 tests covering boot protocols, guest
  memory management, and pool operations.
- **Expanded test coverage**: +32 tests across hm-cli, hv2-cpu, hv2-net, and hv2-api.

### Changed
- Removed internal business strategy and session planning documents from public
  repository (moved to .gitignore).
- Removed duplicate docs/GETTING_STARTED.md (root copy is canonical).
- Bumped Containerfile Rust version to 1.87.
- Replaced invalid crates.io category `"os"` with `"emulators"`.

### Fixed
- Resolved all remaining clippy warnings across the workspace.

## [0.2.0] - 2025-07-13

### Fixed
- **PIC 8259 cascade deadlock**: `acknowledge_interrupt()` and `send_eoi()` held master
  lock while re-acquiring it in slave path, deadlocking on `parking_lot::Mutex`. Added
  `drop(master)` before slave branch in both methods.
- **E1000 DMA undefined behavior**: `process_rx_ring_dma()` and `process_tx_ring_dma()`
  took `&[u8]` but wrote through immutable references via raw pointer casts (UB at
  opt-level=1). Changed to `&mut [u8]` with safe `copy_from_slice`.
- **E1000 RX queue drain**: `process_rx_queue()` consumed packets without DMA writeback
  when ring was configured, starving `process_rx_ring_dma()`.
- **IOAPIC EOI re-delivery**: `end_of_interrupt()` now checks `irq_state` bitmap after
  clearing `remote_irr` to re-assert level-triggered interrupts still active.

### Added
- **MCP guest agent operations**: `execute_command`, `read_file`, `write_file`,
  `list_processes` on the MCP guest agent interface.
- **E1000 DMA**: Full RX/TX DMA with guest memory read/write for the Intel 82540EM NIC.
- **VirtIO GPU**: Capset dispatch (Virgl, Virgl2, Venus, Cross-Domain) and
  `transfer_to_host_2d` with guest memory DMA.
- **xHCI USB**: Transfer ring processing (Normal, Setup, Data, Status TRBs).
- **Intel HDA**: CORB verb dispatch (get/set parameters, power, pin config, stream format,
  AMP gain, connections).
- **RSA crypto**: Software modular exponentiation for encrypt/decrypt.
- **Post-quantum crypto**: ML-DSA (Dilithium) and SLH-DSA (SPHINCS+) signature
  verification with hash-based schemes.
- **FIPS AES-GCM fallback**: Hand-rolled GHASH + CTR mode when hardware AES-NI unavailable.
- **TAP loopback mode**: Memory buffer mode for testing without OS TAP devices.
- **DurableStore External backend**: HTTP-based storage with retry and circuit breaker.
- **Linux boot helper**: `boot_with_mapper()` loads kernel, initrd, and cmdline via
  address-space mapper.
- **ACPI DSDT enhancements**: `_CRS` resource blocks, `CPU0` device scope, `\_S5_` sleep
  state object in AML bytecode.
- **PIC cascade tests**: `test_slave_pic_cascade` (fixed, formerly ignored) and
  `test_slave_pic_multiple_irqs` for IRQs 8/10/12/15 through cascade.

## [0.1.0] - 2025-01-01

### Added

- **Type-2 hosted hypervisor** (`hv2-core`) with vCPU, memory, and device management
  - KVM (Linux), WHPX (Windows), and HVF (macOS) backend support
  - Zero-copy memory mapping with `memmap2`
  - Full device model: serial console, block storage, RTC, PCI bus, interrupt controller
  - FIPS 140-3 compliant cryptography (AES-256-GCM, SHA-256/512, ECDSA, RSA)
  - JIT compilation engine for dynamic code
  - Snapshot and restore for VM state
- **Type-1 bare-metal hypervisor** (`hv1-core`, `hv1-boot`) with UEFI bootloader
- **CPU virtualization** (`hv2-cpu`) with x86_64, ARM64, and RISC-V instruction decoding
- **GPU virtualization** (`hv2-gpu`) with Vulkan/WebGPU, passthrough, and virtual GPU
- **Networking** (`hv2-net`) with full TCP/IP stack, TAP/TUN, virtio-net, and DHCP
- **AI agent interface** (`hv2-agent`) with MCP server, WASM plugin runtime, and scripting API
  - OpenAI/Claude/Gemini tool format support
  - Agent lifecycle management and learning framework
- **REST/gRPC API server** (`hv2-api`) with WebSocket streaming
- **CLI tool** (`hm-cli`) with integrated MCP server and VM management commands
- **Desktop GUI** (`hm-gui`) with virt-manager style interface and AI automation API
- **Deployment infrastructure**: Helm chart, Kubernetes manifests, Terraform configs
- **CI/CD**: Build, test, security audit, coverage, benchmarks, release, and deploy workflows
- **Security**: `cargo-deny` configuration, Dependabot, seccomp filtering, capability-based access

[Unreleased]: https://github.com/nervosys/IronHypervisor/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/nervosys/IronHypervisor/compare/v0.3.0...v1.0.0
[0.3.0]: https://github.com/nervosys/IronHypervisor/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/nervosys/IronHypervisor/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/nervosys/IronHypervisor/releases/tag/v0.1.0
