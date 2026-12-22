# IronHypervisor Episode Record, Replay, and Compare (`ih2-replay`)

`crates/ih2-replay` (`ih2-replay`) records real agent sandbox episodes, replays
them at arbitrary concurrency **without an LLM**, and compares runs across
backends, revisions, or cluster topologies with honest failure accounting and
regression gates.

Supported dialects:
- **Daytona 0.x** (`--api daytona-v0`)
- **Daytona 2.x** (`--api daytona-v2`)
- **E2B / IronHypervisor REST** (`--api e2b`)

## Build

```sh
cargo build --release -p ih2-replay --bin ih2-replay
```

The binary uses only existing workspace crates (pure Rust `tokio` + `reqwest`
on `rustls`), so a single static binary drives hundreds to thousands of
concurrent sandboxes without Python GIL overhead.

## 1. Record Episodes

### A. Transparent Recording Proxy (Recommended)

Place `ih2-replay record proxy` between any unmodified Daytona 0.x/2.x or E2B
harness and your `ih2-control-plane` or `ih2-sandboxd`:

```sh
ih2-replay record proxy \
  --listen 127.0.0.1:4900 \
  --upstream http://127.0.0.1:5980 \
  --out episodes.jsonl
```

Point the harness at the proxy (`DAYTONA_API_URL=http://127.0.0.1:4900/api`,
`DAYTONA_V2_API_URL=http://127.0.0.1:4900/api/v2`, or
`E2B_API_URL=http://127.0.0.1:4900`). Every completed sandbox writes one
redacted JSONL episode (secrets in commands, env vars, and auth headers are
masked before writing). Press `Ctrl-C` to flush any open episodes.

### B. Export from a Live Sandbox's Command History

```sh
IH2_API_KEY="$IH2_API_KEY" \
ih2-replay record from-sandbox \
  --endpoint http://127.0.0.1:5980 \
  --sandbox-id sbx-12345 \
  --api e2b \
  --out episodes.jsonl
```

Works for commands executed through E2B `/sandboxes/{id}/exec`, envd, and
Daytona 0.x/2.x toolbox routes.

### C. Deterministic Synthetic Terminal-Agent RL Corpus

Generate a reproducible POSIX-compatible corpus (checked-in sample at
[episodes/terminal-agent-sample.jsonl](episodes/terminal-agent-sample.jsonl)):

```sh
ih2-replay record generate \
  --episodes 1536 \
  --steps-per-episode 8 \
  --seed 42 \
  --profile terminal-rl \
  --template base \
  --out /tmp/terminal-rl-1536.jsonl
```

## 2. Replay Without a Model

```sh
IH2_API_KEY="$IH2_API_KEY" \
ih2-replay replay \
  --episodes replay/episodes/terminal-agent-sample.jsonl \
  --endpoint http://127.0.0.1:5980 \
  --api daytona-v0 \
  --episodes-count 64 \
  --concurrency 16 \
  --start-mode burst \
  --timing-mode fast \
  --admission-retry-timeout-secs 600 \
  --metrics-url http://127.0.0.1:5980/metrics \
  --environment "local-process-pool" \
  --out report.json
```

Key replay behaviors:
- **Shared FIFO admission queue:** Automatically preserves `x-ih-queue-ticket`
  and respects `Retry-After` across round-robin `--endpoint` replicas on `503`.
- **Prometheus scraping:** When `--metrics-url` is passed, records peak
  `ih2_control_admission_waiting`, `_tickets`, `_oldest_seconds`,
  `_reserved_cores`, final `reserved_cores` (leak detection), and cluster
  capacity/sandbox counts.
- **Honest failure accounting:** Every failed episode is retained with its
  phase, HTTP/transport status, and redacted message; cleanup `DELETE` always
  runs on mid-episode errors; exits non-zero if any episode fails unless
  `--allow-failures` is explicitly passed.

## 3. Compare Two Runs

```sh
ih2-replay compare baseline.json candidate.json \
  --format markdown \
  --max-create-p50-regression-pct 15 \
  --max-cmd-p50-regression-pct 15 \
  --max-error-rate-pct 0 \
  --max-exit-mismatch-rate-pct 0
```

Outputs a Markdown or JSON delta table (`create_to_ready`, `create_http`,
`command_rtt`, `admission_wait`, throughput, error rate, and exit-code fidelity)
plus provenance mismatch warnings whenever corpus SHA-256, API dialect,
concurrency, or environment differ.

## 4. Episode JSONL Schema (`schema_version: 1`)

One self-contained JSON object per line:

```json
{
  "schema_version": 1,
  "episode_id": "ep-0001",
  "source_api": "daytona-v0",
  "sandbox": {
    "template": "base",
    "cpus": 1,
    "memory_mb": 512,
    "timeout_secs": 300,
    "labels": { "suite": "terminal-rl" }
  },
  "steps": [
    { "seq": 1, "delay_ms": 0, "kind": "exec", "command": "mkdir -p /tmp/work && uname -s", "recorded_exit_code": 0 },
    { "seq": 2, "delay_ms": 40, "kind": "file_upload", "path": "/tmp/work/run.sh", "content_utf8": "#!/bin/sh\necho ok\n" },
    { "seq": 3, "delay_ms": 20, "kind": "exec", "command": "sh /tmp/work/run.sh", "recorded_exit_code": 0 },
    { "seq": 4, "delay_ms": 15, "kind": "file_download", "path": "/tmp/work/run.sh" }
  ]
}
```

Supported `kind` values: `exec`, `session_create`, `session_delete`,
`file_upload`, `file_download`, `stop`, `start`.

## 5. Scaling to 1,536 Concurrent Sandboxes on 48–96 Core HPC Slurm Nodes

1. **Control-plane tier (`ih2-control-plane`):**
   - Run 2–4 stateless replicas against Redis/Valkey with per-role ACLs
     (`tools/redis-acl.py`).
   - Raise `--admission-queue-max` above the default `1024` (e.g.
     `--admission-queue-max 4096 --admission-wait 30 --admission-ticket-ttl 120`)
     so a 1,536-sandbox burst queues cleanly without `503` queue-full rejections.
2. **Slurm pilot pool (`deploy/slurm/pilot.sbatch`):**
   - Example 8-node × 96-core allocation (768 cores) or 16-node × 96-core
     allocation (1,536 cores):
     ```sh
     sbatch --nodes=16 --ntasks-per-node=1 --cpus-per-task=96 --mem=192G \
       deploy/slurm/pilot.sbatch
     ```
   - Pre-warm `IH2_SLURM_IMAGE_CACHE` with pinned `@sha256:` image digests on
     shared cluster storage before launching the burst.
3. **Compute-node & driver kernel limits:**
   - `ulimit -n 1048576` on both `ih2-sandboxd` pilots and the `ih2-replay` host.
   - `sysctl net.ipv4.ip_local_port_range="10000 65000"`
   - `sysctl user.max_user_namespaces=32768`
   - `sysctl fs.inotify.max_user_instances=8192`
4. **Run the 1,536-episode burst and single-node 150-create burst:**
   ```sh
   # 1,536 simultaneous creates from recorded episodes
   IH2_API_KEY="$IH2_API_KEY" \
   ih2-replay replay \
     --episodes /srv/ironhypervisor/episodes-1536.jsonl \
     --endpoint https://cp-1.internal:5980 \
     --endpoint https://cp-2.internal:5980 \
     --api daytona-v0 \
     --episodes-count 1536 \
     --concurrency 1536 \
     --start-mode burst \
     --timing-mode recorded \
     --omit-step-details \
     --metrics-url https://cp-1.internal:5980/metrics \
     --environment "slurm-16x96c-process" \
     --out report-1536.json

   # 150 simultaneous creates on one 48-core node
   IH2_API_KEY="$IH2_API_KEY" \
   ih2-replay replay \
     --episodes /srv/ironhypervisor/episodes-1536.jsonl \
     --endpoint https://cp-1.internal:5980 \
     --api daytona-v0 \
     --episodes-count 150 \
     --concurrency 150 \
     --start-mode burst \
     --timing-mode fast \
     --out report-150-single-node.json
   ```

For a turnkey local Linux run on rootless `--backend process` + Redis +
`ih2-control-plane`, see [run-scale-bench.sh](run-scale-bench.sh).
