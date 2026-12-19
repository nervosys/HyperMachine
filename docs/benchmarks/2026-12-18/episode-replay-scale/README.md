# Episode record, replay, and scale measurements (rootless process backend)

Recorded on **2026-12-18** using `hv2-replay` (`crates/hv2-replay`, release
build with `opt-level=3`, `client_debug_assertions=false`) against two rootless
`hv2-sandboxd --backend process` daemons (running as unprivileged `tester`, no
KVM, no root), Redis `8.0.2`, and two `hv2-control-plane` replicas on a single
workstation under WSL2.

## Host and software

- **Host:** 24 logical CPUs, 46 GiB RAM (`MemTotal: 48112564 kB`), `Linux 6.18.58.1-microsoft-standard-WSL2 #1 SMP PREEMPT_DYNAMIC x86_64`, `user.max_user_namespaces = 187901`.
- **Binaries:** `hv2-sandboxd`, `hv2-guest-agentd`, `hv2-control-plane`, `hv2-replay` (release builds, `debug_assertions = false`).
- **Store:** Redis `8.0.2` (in-memory, `--save "" --appendonly no`).
- **Rootfs:** Minimal POSIX `busybox` rootfs plus dynamic libraries for `hv2-guest-agentd` (`--process-disk-fuse off`, `--process-scope off`, `--process-ids off`, `--memory-mb 128`, `--process-disk-mb 64`).
- **Workload:** 6-step POSIX terminal-agent RL episodes (4 shell commands + 1 file upload + 1 file download per episode, generated deterministically with `hv2-replay record generate --episodes 64 --steps-per-episode 6 --seed 42 --profile terminal-rl` and also captured live through `hv2-replay record proxy`).

## Summary of measured cohorts

### 1. Live protocol & recording verification (2 nodes × 140 slots, 2 control planes)

| Cohort | Dialect | Passed / Attempted | Commands | `create_to_ready` p50 / p95 | `command_rtt` p50 / p95 / p99 | Exit mismatches | Report |
| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |
| Live proxy record (`C=2`) | `daytona-v0` | `4 / 4` | `16` | `294.82 ms` / `302.96 ms` | `4.76 ms` / `7.68 ms` / `8.23 ms` | `0` | [report-record-drive.json](report-record-drive.json) |
| Daytona 2.x replay (`C=4`) | `daytona-v2` | `8 / 8` | `32` | `794.54 ms` / `797.58 ms` | `4.43 ms` / `6.97 ms` / `7.42 ms` | `0` | [report-daytona-v2-c4.json](report-daytona-v2-c4.json) |
| E2B REST replay (`C=4`) | `e2b` | `8 / 8` | `32` | `793.70 ms` / `801.47 ms` | `4.27 ms` / `6.19 ms` / `19.67 ms` | `0` | [report-e2b-c4.json](report-e2b-c4.json) |

Additionally verified live `daytona.rs` -> `history.rs` -> `hv2-replay record from-sandbox` export on a live Daytona 0.x sandbox (`echo daytona-history-ok` captured and exported cleanly).

### 2. Simultaneously live sandboxes (`hv2-control-plane` without single-head FIFO serialization, 2 nodes × 150 slots, scaled dwell)

Running without `--admission-wait` allows parallel creates across both nodes while `--timing-mode scaled` keeps sandboxes alive across steps so `peak_cluster_sandboxes` (verified via Prometheus `/metrics`) genuinely reaches hundreds of simultaneously active sandboxes:

| Cohort | Passed / Attempted | Peak live sandboxes (`/metrics`) | Elapsed | `create_to_ready` p50 / p95 / p99 | `command_rtt` p50 / p95 / p99 (`n`) | Throughput | Errors / Exit mismatches | Report |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `simultaneous-c128` (`time_scale=20`) | `128 / 128` | `119` | `18.56 s` | `6.82 s` / `8.58 s` / `8.74 s` | `17.20 ms` / `306.01 ms` / `462.56 ms` (`512`) | `6.89 ep/s`, `27.58 cmd/s` | `0` / `0` | [report-simultaneous-c128.json](report-simultaneous-c128.json) |
| `simultaneous-c256` (`time_scale=30`) | `256 / 256` | `204` | `29.14 s` | `9.70 s` / `14.86 s` / `14.87 s` | `13.82 ms` / `229.67 ms` / `329.36 ms` (`1,024`) | `8.79 ep/s`, `35.14 cmd/s` | `0` / `0` | [report-simultaneous-c256.json](report-simultaneous-c256.json) |

Side-by-side comparison generated with `hv2-replay compare --max-error-rate-pct 0 --max-exit-mismatch-rate-pct 0`: [compare-simultaneous-c128-vs-c256.md](compare-simultaneous-c128-vs-c256.md) (`PASS`).

### 3. Full 1,536-episode workload through shared Redis FIFO admission (`--admission-wait 30 --admission-queue-max 4096`)

Two `hv2-control-plane` replicas against Redis `8.0.2` and two rootless nodes (`2 × 64 = 128` pool slots), driving **1,536 recorded episodes** (`6,144` shell commands + `3,072` file operations) at `concurrency = 192` (`timing_mode = fast`):

| Cohort | Passed / Attempted | Commands (`n`) | Elapsed | `create_to_ready` p50 / p95 / p99 | `command_rtt` p50 / p95 / p99 | Admission queue (`/metrics` + client) | Final leaked sandboxes / cores | Report |
| --- | ---: | ---: | ---: | ---: | ---: | --- | ---: | --- |
| `queued-1536-c192` | `1,536 / 1,536` | `6,144` | `295.35 s` | `35.01 s` / `40.93 s` / `41.27 s` | `7.88 ms` / `23.67 ms` / `50.43 ms` | `1,400` FIFO tickets issued & retried, `0` queue-full `503`s, `0` TTL expirations, peak waiting `192` | `0` / `0` | [report-1536-fifo-c192.json](report-1536-fifo-c192.json) |

Comparison with `live-c128` (strict `0%` error and `0%` exit-code mismatch gates): [compare-c128-vs-1536.md](compare-c128-vs-1536.md) (`PASS`).

## Architectural observation from metrics

In Cohort 3 (`queued-1536-c192`), Prometheus `/metrics` recorded `peak_waiting = 192`, `peak_reserved_cores = 1`, and `peak_cluster_sandboxes = 2`. Because `crates/hv2-cluster/src/admission/shared.lua` enforces strict single-head FIFO dispatch (only the queue head holds `dispatch = true` while `create_inner` completes), rapid `timing_mode = fast` episodes (~45 ms runtime per episode vs. ~190 ms per serialized `create_inner`) finish and delete before many sandboxes accumulate concurrently. That is why Cohort 2 was run separately with parallel creates and scaled dwell time to measure command round-trip latency with **119** and **204** sandboxes genuinely live at the same time.

## What these numbers are, and are not

- **What they are:** Real, unmocked, release-build (`debug_assertions = false`) measurements of `hv2-replay`, `hv2-control-plane`, Redis `8.0.2`, and rootless `hv2-sandboxd --backend process` running as an unprivileged user on one 24-thread WSL2 host, with `0` failed episodes, `0` exit-code mismatches, and `0` leaked sandboxes or reserved cores across more than `1,940` created sandboxes.
- **What they are not:** They are **not** a multi-node bare-metal 48–96 core HPC Slurm cluster measurement, and they are **not** a direct apples-to-apples comparison against open-daytona's published 1,536-simultaneous-sandbox HPC figures. They used a minimal busybox rootfs with `--process-disk-fuse off` and `--process-scope off` rather than heavy container images or FUSE `hv2-quotafs` / delegated cgroup enforcement. For reproducing 1,536 simultaneous sandboxes on multi-node HPC Slurm allocations, see [replay/README.md](../../../../replay/README.md#5-scaling-to-1536-concurrent-sandboxes-on-4896-core-hpc-slurm-nodes).

## Artifact SHA-256 checksums

| File | SHA-256 |
| --- | --- |
| [report-record-drive.json](report-record-drive.json) | `eb23512c74f5445e5ddc51cbd3d05d02b83f8fb849ba5ec18425c595d7173ea5` |
| [report-daytona-v2-c4.json](report-daytona-v2-c4.json) | `d2cc9886eacc3178fc4c7646ccce8d4e1237874e5f9d71503cec35ef31f65820` |
| [report-e2b-c4.json](report-e2b-c4.json) | `fff14faf924cb3218d342d2cb51dd226ff86f652c3d29f962e0bb9a14c7f8952` |
| [report-simultaneous-c128.json](report-simultaneous-c128.json) | `d8de4b1acef92c0d0b0689b2909685e00e318564f9d41afdf6182669366a5d5f` |
| [report-simultaneous-c256.json](report-simultaneous-c256.json) | `36d4c51924b1e829d6b33b57c4521cf9f206eba3dad68d87ffb43d72d18b363e` |
| [report-1536-fifo-c192.json](report-1536-fifo-c192.json) | `96deb9a18680a05ba1a1f2b23bb8a90ed02d8e8fec0f50e7de82d4be9bd8b918` |
