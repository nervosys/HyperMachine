# Open-Daytona completion plan

Baseline recorded on 2026-12-16 (updated 2026-12-17 at working tree on
`process-quotafs-wire`, base `67cf81c1`). This plan covers gaps 1–4 in the
[parity tracker](OPEN_DAYTONA_PARITY.md#where-open-daytona-is-ahead).
The 1,536-sandbox benchmark and repository skills are separate goals.

**Next step** — Run the live two-node Slurm acceptance job once Slurm
allocation access is available, and verify the final merged revision on
CI.

| Gap | Current evidence | Completion test |
| --- | --- | --- |
| 1. Daytona SDK and builds | Committed (`a9f88a3d`) and verified from a clean checkout: **96/96** sync + **10/10** async upstream `v0.190.0` Python SDK checks (0 skips) on rootless process node; 0.x/2.x contexts, multi-stage builds & two-team control-plane WS verified (`6/6`); real KVM node (`10/10`) and cluster (`8/8`) checks passed including multi-stage `COPY --from` | Complete (verified from clean checkout `a9f88a3d`) |
| 2. Rootless process backend | Verified as unprivileged `tester` after all build/cache/admission edits: 8 passed (7 exercised, 1 cgroup-scope skip in WSL2), both `hv2-quotafs` ENOSPC and measured-pause fallback exercised | Keep isolation and resource tests passing on hosts with delegated cgroups as well |
| 3. Slurm pilots | Hardened digest-only shared cache (completion markers, cross-process locks, stale recovery) verified locally; simulated pilot drain + replacement verified across two replicas | Real two-node Slurm job on shared storage with allocation expiry, requeue and drain logs |
| 4. Pool-wide admission | Atomic Redis core reservations, impossible-request rejection (`400`/`404`/`422`), replica `SIGKILL` recovery, pilot-drain FIFO replacement, and all 5 `/metrics` series verified locally | Verify on a real multi-node Slurm allocation under load |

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
  pulls (`hv2-sandboxd process_backend::tests`: 8/8 passed). *(Multi-host
  shared-filesystem verification remains part of the live Slurm check
  below.)*
- [x] Withdraw placement capacity and unregister on SIGTERM with a guest
  active in the simulated allocation.
- [ ] Test allocation expiry, reload, requeue and abrupt node loss during
  a real job, including the site's grace period and cleanup.
- [x] Run a local simulated allocation with Redis and two control planes
  ([check-shared-admission.sh](../tools/check-shared-admission.sh) and
  [check-shared-admission-recovery.sh](../tools/check-shared-admission-recovery.sh)
  both passed as unprivileged `tester`).
- [ ] Run a real two-node Slurm job.
  Keep the job ID, allocation limits, placement trace, cache reuse evidence
  and shutdown logs. Verify no new placements on a draining node and no
  stale capacity after exit.

**Live test dependency** — A Slurm allocation with two nodes, shared
storage and a route to the control plane. Record site-specific constraints
in the pilot runbook.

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

- [ ] Run mixed E2B and Daytona creates through two control planes on
  Slurm. Drain a pilot under load, retry through the other replica and
  confirm that replacements respect FIFO and the allocation's CPU budget.
  *(Local simulated Slurm pilot drain and replacement passed in
  [check-shared-admission-recovery.sh](../tools/check-shared-admission-recovery.sh)
  checks `[2/5]` and `[4/5]`; real Slurm cluster run remains open.)*
- [x] Link each milestone's reports and verification scripts from the
  [parity tracker](OPEN_DAYTONA_PARITY.md). Record exact SDK versions,
  backends and platforms tested (including `test_async_e2e.py` 10/10 pass
  and KVM node/cluster reruns). Keep real Slurm runs explicit.
- [ ] Review each change independently, run the relevant CI checks and
  verify the merged revision. Update the tracker only for claims backed
  by those results.
