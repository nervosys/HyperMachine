# Open-Daytona completion plan

Baseline recorded on 2026-12-16 (updated 2026-12-18 after PR #311 merged into
`master` as `52ce2579`, incorporating `a9f88a3d`, `12fabbb6`, `97e22106`, and
`227fd90a`). This plan covers gaps 1–4 in the
[parity tracker](OPEN_DAYTONA_PARITY.md#where-open-daytona-is-ahead).
The 1,536-sandbox benchmark and repository skills are separate goals.

**Status** — Gaps 1–4 are complete and verified on merged `master` revision
`52ce2579` (PR #311: `38/38` checks passed; `master` workflows `CI`,
`Security`, `Coverage`, `Benchmarks`, and `Deploy` all succeeded). Physical
multi-host HPC shared-storage (NFS/Lustre) validation remains a site-specific
check when a multi-host Slurm cluster is available.

| Gap | Current evidence | Completion test |
| --- | --- | --- |
| 1. Daytona SDK and builds | Committed (`a9f88a3d`), hardened (`227fd90a`), merged (`52ce2579`), and verified from a clean checkout: **96/96** sync + **10/10** async upstream `v0.190.0` Python SDK checks (0 skips) on rootless process node; 0.x/2.x contexts, multi-stage builds & two-team control-plane WS verified (`6/6`); real KVM node (`10/10`) and cluster (`8/8`) checks passed including multi-stage `COPY --from` | Complete (verified from clean checkout `a9f88a3d`, hardened in `227fd90a`, verified on `master` `52ce2579`) |
| 2. Rootless process backend | Verified as unprivileged `tester` after all build/cache/admission edits: 8 passed (7 exercised, 1 cgroup-scope skip in WSL2), both `hv2-quotafs` ENOSPC and measured-pause fallback exercised | Keep isolation and resource tests passing on hosts with delegated cgroups as well |
| 3. Slurm pilots | Live two-node Slurm `24.11.5` run (Jobs `23`–`27`, two isolated netns/UTS compute nodes on WSL2 + local shared ext4 cache): two-node `sbatch`, cross-node cache reuse (`6.43 s` cold -> `0.017 s` hit, identical inode/mtime), drain-under-load + replacement, `scontrol reconfigure`, `scontrol requeue`, wall-clock `--signal=B:TERM@20` expiry (`33.6 s`), and `SIGKILL` Redis TTL recovery (`6.2 s`) all passed | Verified on merged `master` revision `52ce2579`; physical multi-host HPC shared storage (NFS/Lustre) remains site-specific |
| 4. Pool-wide admission | Atomic Redis core reservations, immediate `cores_used` sync, impossible-request rejection (`400`/`404`/`422`), replica `SIGKILL` recovery, live two-node Slurm 24.11.5 mixed E2B + Daytona 0.x/2.x FIFO placement across two replicas, pilot-drain FIFO replacement, and all 5 `/metrics` series verified | Complete (verified on merged `master` revision `52ce2579`) |

Checked boxes record work already observed. For each new check, keep the
revision, command, environment, result and a link to the test or report.
Record skipped tests separately. Passing a local simulation leaves the
corresponding live-platform check open.

## 1. Daytona SDK and image builds

### 1A. Preserve the compatibility baseline

- [x] Exercise labels, pagination, snapshots, volume management, file
  operations, Git, persistent Python contexts, Python declaration lookup
  and reconnectable PTYs with the unmodified synchronous SDK tests.
- [x] Run Daytona 0.190.0 against a rootless process node with a 1 GiB
  disk cap and a read-only Git mirror. Updated run passes **96/96** (0
  failed, 0 skipped, 141.94 s). See
  [the setup](DAYTONA.md#official-python-sdk-on-linux).
- [x] Pass Linux Daytona/build/cache/cluster unit tests (`hv2-cluster --lib`:
  262/262 non-ignored passed; `hv2-sandboxd`: 8 process_backend, 28 builds,
  11 daytona passed; `hv2-api --lib ontology`: 67 passed; `hv2-api --test
  ontology_tests`: 21/21 passed), `tools/check-ontology-coverage.py`
  (484/484 routes, 0 missing), `tools/check-docs-against-code.py` (0
  missing), `tools/check-no-local-paths.py`, `cargo fmt --check`, and Linux
  `cargo clippy --all-targets -- -D warnings`.
- [x] Review and commit the SDK handlers, guest helpers, ontology, tests
  and docs together as `a9f88a3d` on `process-quotafs-wire`, keeping
  unrelated working-tree changes (`crates/hv2-core/tests/virtio_queue_random.rs`)
  out of the commit.
- [x] Pin the upstream test source revision alongside the SDK version
  (`daytonaio/daytona` tag `v0.190.0`, commit
  `01c502bb1f1ff8f2885d0cd490e043736083dca8`, `daytona==0.190.0`,
  `pytest==9.2.0`; `test_e2e.py` SHA-256
  `80183571a9d3e865da9f72fe7507bad3db73ad8ea03dbbb96b743342e5db9fb2`,
  `test_async_e2e.py` SHA-256
  `cf1892b1f91f4cb61d3807d69b8e956ce915ce1ebe6849fa4772dba3f2d3828f`,
  `conftest.py` SHA-256
  `988d87e58e84419467a804ff9d1d5da39506c7fcdada80b5dfe15dc7721a30ce`).
  Repeated from a clean checkout of `a9f88a3d` as unprivileged `test`
  with `uidmap` installed: **96/96** sync (274.63 s) + **10/10** async
  (4.40 s), 0 failed, 0 skipped, with pytest reports retained.
- [x] Exercise interpreter and PTY WebSockets through the control plane
  with two teams. Check reconnect, timeout (close code `4008`), cross-team
  denial (`404`), cleanup on sandbox deletion and the documented
  process-pause behavior. Verified as unprivileged `tester` by
  [check-daytona-contexts-and-multistage.sh](../tools/check-daytona-contexts-and-multistage.sh)
  checks `[5/6]` and `[6/6]` (6/6 passed).

### 1B. Close the last synchronous SDK failure

- [x] Trace the SDK's create request, build status and log subscription.
  Add regression tests covering build logs, failures and cancellation
  (`crates/hv2-sandboxd/src/daytona/build_job.rs` unit tests +
  [check-daytona-contexts-and-multistage.sh](../tools/check-daytona-contexts-and-multistage.sh)).
- [x] Resolve the requested base and run steps in a disposable
  rootless build sandbox. Apply the configured resource and network
  policies. Keep the shared base read-only and build writes private.
- [x] Provide a permitted package source for the NumPy install in the
  test environment via build-only allowlisted HTTPS egress
  (`HV2_PROCESS_BUILD_EGRESS` in
  [check-daytona-sdk-process.sh](../tools/check-daytona-sdk-process.sh)).
  Keep the ordinary runtime guest isolated.
- [x] Stream real step output over `GET /api/sandbox/{id}/{action}`
  (`action = build-logs`), report the failing step and clean up partial
  builds on cancellation, timeout or failure
  (`crates/hv2-sandboxd/src/daytona/build_job.rs`, `daytona.rs`).
- [x] Publish successful files and image configuration atomically.
  Check that a second create reuses the result
  ([check-daytona-process-build.sh](../tools/check-daytona-process-build.sh)).
- [x] Check that concurrent creates never see an incomplete image or
  another team's private data (`built_process_templates` team isolation in
  `hv2-sandboxd/src/main.rs` & `snapshots.rs`, verified in
  [check-daytona-contexts-and-multistage.sh](../tools/check-daytona-contexts-and-multistage.sh)).
- [x] Run the unmodified image test with a fresh cache key. Verified
  `test_declarative_image_build` receives build logs, reaches `started`
  and prints the installed NumPy version; full synchronous suite passed
  **96/96** with **0 skips** (`141.94 s`, WSL2 Linux as unprivileged
  `tester`, `daytona==0.190.0`, `pytest==9.2.0`).

### 1C. Deliver build contexts and multi-stage Dockerfiles

- [x] Map 0.x `contextHashes` and `GET /api/object-storage/push-access` +
  S3 `PUT`, and 2.x `/api/v2/contexts` + `context_upload_id`, to
  team-scoped uploads with size limits (64 MiB archive / 256 MiB unpacked /
  100k entries / 512 MiB store cap), SHA-256 digest checks (`422`), 1-hour
  expiry and automatic cleanup (`crates/hv2-cluster/src/daytona_contexts.rs`).
- [x] Reuse the `hm build` parser (`hv2-dockerfile`) and stage handling for
  local `COPY`, `ADD`, named stages (`FROM ... AS`, `FROM <stage>`) and
  `COPY --from`. Include team scope, context digests, resolved bases and
  steps in cache identity (`crates/hv2-cluster/src/daytona.rs`,
  `hv2-sandboxd/src/builds.rs`).
- [x] Test a local file, a two-stage build and a changed file with an
  unchanged Dockerfile. Verify final files, absence of builder-only files,
  and rejection of escaping paths, symlinks, broken digests and cross-team
  context IDs (`hv2-cluster --lib daytona`: 18/18 passed;
  [check-daytona-contexts-and-multistage.sh](../tools/check-daytona-contexts-and-multistage.sh):
  6/6 passed).
- [x] Exercise both protocol versions on a node and through the control
  plane. Reran the [node](../tools/check-daytona-api-kvm.py) (10/10 cases
  passed, including multi-stage `COPY --from` and `400` missing-context
  rejection) and [cluster](../tools/check-daytona-cluster-kvm.py) (8/8
  cases passed, including control-plane multi-stage `COPY --from` via
  `/v2/templates/{templateID}/extract`) checks on real `/dev/kvm` in WSL2.
  Updated [Daytona support and limitations](DAYTONA.md), the API ontology
  ([daytona_operations.rs](../crates/hv2-api/src/ontology/daytona_operations.rs),
  [template_operations.rs](../crates/hv2-api/src/ontology/template_operations.rs)),
  and `docs/ontology-operations.json` (`check-ontology-coverage.py`:
  484/484 routes, 0 missing; `ontology_tests`: 21/21 passed).

## 2. Protect the completed rootless backend

- [x] Support long-lived process sandboxes without root or KVM, with
  a shared OCI base, private writes and CPU, memory and disk controls.
  See [process backend behavior](PROCESS_BACKEND.md).
- [x] After all build, cache and admission changes, reran
  [the process integration tests](../crates/hv2-sandboxd/tests/process_backend.rs)
  as unprivileged `tester` (`12.37 s`: **8 passed** — 7 exercised, **1
  skipped**, 0 failed). Verified file persistence across pause, process
  termination, isolation of concurrent writes, multi-UID subid mapping and
  cleanup after deletion.
- [x] Recorded cgroup and disk enforcement modes and exercised fallbacks
  separately: in WSL2 under `runuser -u tester`, no delegated cgroup and no
  `systemd-run` user scope were available (`skipping: no delegated cgroup,
  and systemd-run cannot make one` in
  `a_daemon_without_a_delegated_cgroup_moves_into_a_scope_and_caps_sandboxes`),
  so CPU ran on the 100 ms `cpu_watch` fallback (`3.05 s` CPU for two loops
  over 3 s on 1 core) and memory ran on the 250 ms `memory_watch` fallback
  killing the largest process. Disk limits were exercised in both modes:
  FUSE `hv2-quotafs` immediate `ENOSPC` (`a_process_sandbox_is_held_to_its_disk_cap`)
  and `--process-disk-fuse off` measured-pause fallback
  (`a_process_sandbox_is_held_to_its_disk_cap_without_fuse`).

## 3. Turn Slurm allocations into sandbox nodes

- [x] Add a pilot entry point and an example batch script. Derive node
  identity, CPU and memory budgets, and scratch paths
  from the allocation. Reject missing or inconsistent resource settings.
- [x] Start one rootless daemon per simulated node. Register it through
  the existing control-plane discovery path, authenticate heartbeats and
  advertise only the resources assigned to the pilot.
- [x] Verify immutable image caching by strict `sha256:` digest on shared
  storage (`HV2_PROCESS_IMAGE_CACHE` / `process_backend::install_image`):
  `etc/hv2/.image-complete` completion markers, `.lock-<key>` cross-process
  lock coordination, stale lock/staging/interrupted-entry recovery, pre-pull
  reuse for pinned digest refs, and private scratch for authenticated/local
  pulls (`hv2-sandboxd process_backend::tests`: 8/8 passed). Cross-node
  reuse verified between two Slurm `24.11.5` compute-node namespaces
  (`slurm-node1` cold pull `6.43 s`, daemon `6.18 s`, `.image-complete`
  inode `286930` / `mtime_ns=1797523942229888672` -> `slurm-node2` hit
  `0.017 s`, daemon `1.06 ms`, identical inode/mtime) sharing a local ext4
  cache directory on WSL2; physical multi-host NFS/Lustre verification
  remains a site-specific check noted in
  [deploy/slurm/README.md](../deploy/slurm/README.md).
- [x] Withdraw placement capacity and unregister on SIGTERM with a guest
  active in both simulated and real Slurm allocations.
- [x] Test allocation expiry, reload, requeue and abrupt node loss during
  real Slurm `24.11.5` jobs (unprivileged `tester`, two isolated
  network/UTS compute nodes `slurm-node1` / `slurm-node2` on WSL2 + Redis
  8.0.2 + two `hv2-control-plane` replicas):
  - `scontrol reconfigure` preserved running Job `25` and active sandbox
    `sbx-b49bf7d64e5049e09bf2`.
  - `scontrol requeue 25` transitioned `slurm-25-0-slurm-node2` ->
    `slurm-25-1-slurm-node2` (`SLURM_RESTART_COUNT=1`) and served
    `sbx-6bf5ccf6a3364f23b131`.
  - Real wall-clock expiry on Job `26` (`--time=00:01:00 --signal=B:TERM@20`)
    drained and unregistered automatically at `t=33.6 s` with 0 stale nodes.
  - Abrupt `SIGKILL` of `hv2-sandboxd` on Job `27` (`--node-ttl 6`) expired
    from Redis in `6.2 s` with `hv2_cluster_nodes 0`,
    `hv2_control_admission_reserved_cores 0`, `_waiting 0`, `_tickets 0`,
    `_oldest_seconds 0`, and `_expired_total{reason="ttl"} 0`.
- [x] Run a local simulated allocation with Redis and two control planes
  ([check-shared-admission.sh](../tools/check-shared-admission.sh) and
  [check-shared-admission-recovery.sh](../tools/check-shared-admission-recovery.sh)
  both passed as unprivileged `tester`).
- [x] Run a real two-node Slurm `24.11.5` job (`sbatch deploy/slurm/pilot.sbatch`,
  Job `23`, `tester`, `NODES=2`, `CPUS=8`, `MIN_MEMORY=4G`, `slurm-node[1-2]`
  in isolated netns/UTS namespaces on WSL2):
  - Registered `slurm-23-0-slurm-node1` (`10.99.0.11:3980`, `capacity=4`,
    `allocatable_cores=4`) and `slurm-23-0-slurm-node2` (`10.99.0.12:3980`,
    `capacity=4`, `allocatable_cores=4`).
  - Shared cache reuse on `alpine@sha256:c64c687cbea9300178b30c95835354e34c4e4febc4badfe27102879de0483b5e`
    (`6.43 s` cold on node 1 -> `0.017 s` / `1.06 ms` daemon hit on node 2,
    unchanged `.image-complete` inode `286930` & `mtime_ns`, isolated private writes).
  - Full 8-core placement trace: `slurm-23-0-slurm-node1` `(2 running, 4/4 cores)`
    and `slurm-23-0-slurm-node2` `(2 running, 4/4 cores)`, immediately reflected
    after fixing `hv2-sandboxd` `cores_used` publish sync on create/pause/end.
  - Shutdown logs confirmed `withdrew node placement capacity` and
    `sandbox proxy shutting down` on both nodes on `scancel --signal=TERM 23`
    with 0 stale nodes.

**Site note** — The live Slurm `24.11.5` run above used two isolated
network/UTS compute-node namespaces on a single WSL2 host sharing a local
ext4 cache directory rather than two physical HPC hosts over NFS/Lustre.
Site-specific constraints are recorded in
[deploy/slurm/README.md](../deploy/slurm/README.md).

## 4. Share FIFO admission and core accounting

Preserve the [existing client contract](ADMISSION_QUEUE.md) for E2B and
Daytona creates. Start in [admission.rs](../crates/hv2-cluster/src/admission.rs).

- [x] Define CPU units, rounding and defaults for E2B, Daytona 0.x and
  Daytona 2.x (`docs/ADMISSION_QUEUE.md`). Enforce both sandbox slots and
  `allocatable_cores`/`cores_used` (`NodeInfo`). Reject invalid requests
  (`400`), missing templates (`404`) and impossible CPU requests exceeding
  every live offering node's budget (`422`) before queueing
  (`preflight_admission` in `crates/hv2-cluster/src/control.rs`).
- [x] Store ticket order, ownership, expiry and active waiter leases in
  shared storage. Preserve strict FIFO among active waiters, retry in
  place (including Daytona 0.x & 2.x `x-hm-queue-ticket` forwarding), queue
  limits and disabled-queue behavior.
- [x] Atomically reserve capacity for the oldest eligible request in
  [shared.lua](../crates/hv2-cluster/src/admission/shared.lua). Reconcile
  reservations on success, refusal, cancellation, replica failure
  (`SIGKILL`) and node loss (`live_nodes`), preventing double charging and
  preserving non-retry semantics for named creates.
- [x] Test two replicas against the same pool. Fill a four-core node,
  queue a three-core request before a one-core request and free one core.
  Verify neither starts until the head fits. Free two more cores and
  verify the three-core request starts first
  ([check-shared-admission.sh](../tools/check-shared-admission.sh) and
  [check-shared-admission-recovery.sh](../tools/check-shared-admission-recovery.sh)).
- [x] Retry a timed-out ticket through the other replica. Verify ordering,
  `Retry-After` and `x-hm-queue-ticket` across E2B and Daytona creates.
- [x] Verify owner checks, expiry and absent-waiter behavior in the shared
  store (`hv2-cluster --lib admission`: 13/13 passed against Redis 8.0.2).
  Kill replica-0 (`SIGKILL`) during placement and verify replica-1 recovers
  without oversubscription or leaked reservations
  (`hv2_control_admission_reserved_cores == 0`, verified in
  [check-shared-admission-recovery.sh](../tools/check-shared-admission-recovery.sh)
  check `[5/5]`).
- [x] Expose queue depth (`hv2_control_admission_waiting`, `_tickets`),
  oldest wait (`_oldest_seconds`), reserved cores (`_reserved_cores`) and
  expired tickets (`_expired_total{reason="ttl"}`). Document rollout,
  rollback and shared-store outage behavior in
  [ADMISSION_QUEUE.md](ADMISSION_QUEUE.md).

## Final acceptance

- [x] Run mixed E2B and Daytona 0.x/2.x creates through two control planes
  on real Slurm `24.11.5` (Jobs `23`–`25`, two isolated netns/UTS compute
  nodes on WSL2, unprivileged `tester`, Redis 8.0.2). Verified 8-core
  placement across `slurm-node[1-2]`, cross-replica FIFO ordering (3-core
  Daytona `sbx-6a2bf8f6a458413fb962` landed before younger 1-core E2B
  `sbx-2a2f3feab8f14f03ae2f`), drain of Job `24` under load with
  cross-replica retry onto replacement Job `25` respecting FIFO and the
  4-core CPU budget, alongside local simulated checks
  ([check-shared-admission-recovery.sh](../tools/check-shared-admission-recovery.sh)
  checks `[2/5]` and `[4/5]`). *(Physical multi-host HPC shared-filesystem
  validation remains a site-specific check.)*
- [x] Link each milestone's reports and verification scripts from the
  [parity tracker](OPEN_DAYTONA_PARITY.md). Record exact SDK versions,
  backends and platforms tested (including `test_async_e2e.py` 10/10 pass,
  KVM node/cluster reruns, and live two-node Slurm 24.11.5 Jobs `23`–`27`).
  Keep real vs. single-host-namespaced Slurm runs explicit.
- [x] Review each change independently, run the relevant CI checks
  (`cargo doc -D warnings` on `hv2-net`/`hv2-api`/`hv2-cluster`/`hv2-sandboxd`,
  `tools/e2e-control-keys.py`, `tools/check-ontology-coverage.py`,
  `tools/check-docs-against-code.py`, `tools/check-no-local-paths.py`,
  `tools/find-unreachable-states.py`, `tools/find-unread-controls.py`),
  address all verified review findings (`227fd90a`, including Redis
  `admission:v1` / `+time` ACLs verified live against Redis 8.0.2, OCI
  manifest SHA-256 verification and lock hardening, cross-team build and
  volume-scope isolation, `core_slots` resize enforcement, and Slurm
  exit-trap fixes), pass all `38/38` PR #311 checks, and verify merged
  `master` revision `52ce2579` across all 5 workflows (`CI` run
  `50229580741` 26/26 jobs, `Security` run `50229580799` 9/9 jobs,
  `Coverage` run `50229580993`, `Benchmarks` run `50229580785`, and
  `Deploy` run `50229580777`, all succeeded). Tracker updated only for
  claims backed by those results.
