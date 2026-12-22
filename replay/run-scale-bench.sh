#!/usr/bin/env bash
# Reproducible local Linux episode record/replay/compare + scale benchmark
# against rootless ih2-sandboxd (--backend process) + Redis + ih2-control-plane.
#
# Usage:
#   ROOTFS=/path/to/rootfs OUT_DIR=/tmp/ih2-replay-bench bash replay/run-scale-bench.sh
#
# Environment overrides:
#   BIN_DIR          Directory containing ih2-sandboxd, ih2-guest-agentd,
#                    ih2-control-plane, ih2-replay (defaults to target/release)
#   ROOTFS           Unpacked POSIX rootfs (busybox/alpine/debian)
#   OUT_DIR          Output directory for reports and logs
#   NODE_COUNT       Number of rootless ih2-sandboxd nodes (default: 2)
#   NODE_CAPACITY    Sandbox slot capacity per node (default: 64)
#   NODE_CPUS        Advertised IH2_NODE_CPU_BUDGET per node (default: 64)
#   FULL_EPISODES    Episode count for queued scale run (default: 1536)
#   FULL_CONCURRENCY Concurrent in-flight clients for full run (default: 192)
#   LIVE_CONCURRENCY High live-concurrency cohort (default: 128)
#   PROCESS_DISK_FUSE auto or off (default: off for max process-count ceiling)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BIN_DIR="${BIN_DIR:-$REPO_ROOT/target/release}"
OUT_DIR="${OUT_DIR:-/tmp/ih2-replay-bench}"
NODE_COUNT="${NODE_COUNT:-2}"
NODE_CAPACITY="${NODE_CAPACITY:-64}"
NODE_CPUS="${NODE_CPUS:-64}"
FULL_EPISODES="${FULL_EPISODES:-1536}"
FULL_CONCURRENCY="${FULL_CONCURRENCY:-192}"
LIVE_CONCURRENCY="${LIVE_CONCURRENCY:-128}"
PROCESS_DISK_FUSE="${PROCESS_DISK_FUSE:-off}"

for bin in ih2-sandboxd ih2-guest-agentd ih2-control-plane ih2-replay; do
    if [[ ! -x "$BIN_DIR/$bin" ]]; then
        echo "missing executable: $BIN_DIR/$bin" >&2
        exit 1
    fi
done
if [[ -z "${ROOTFS:-}" || ! -d "$ROOTFS" ]]; then
    echo "set ROOTFS to an unpacked POSIX rootfs directory" >&2
    exit 1
fi
command -v redis-server >/dev/null || { echo "redis-server not found" >&2; exit 1; }

mkdir -p "$OUT_DIR"
WORKDIR="$(mktemp -d /tmp/ih2-replay-work.XXXXXX)"
PIDS=()

cleanup() {
    for pid in "${PIDS[@]:-}"; do
        kill "$pid" 2>/dev/null || true
    done
    wait 2>/dev/null || true
    rm -rf "$WORKDIR"
}
trap cleanup EXIT

REDIS_PORT=16399
CP1_API=15980
CP1_PROXY=15981
CP2_API=15982
CP2_PROXY=15983
PROXY_REC_PORT=14900
NS="replaybench"
CLUSTER_TOK="bench-cluster-token"
API_KEY="bench-api-key"

redis-server --port "$REDIS_PORT" --save "" --appendonly no --dir "$WORKDIR" \
    >"$OUT_DIR/redis.log" 2>&1 &
PIDS+=($!)
sleep 1

REDIS_URL="redis://127.0.0.1:${REDIS_PORT}"

for i in $(seq 1 "$NODE_COUNT"); do
    api_port=$((13980 + (i - 1) * 2))
    proxy_port=$((13981 + (i - 1) * 2))
    pdir="$WORKDIR/node-$i"
    mkdir -p "$pdir"
    IH2_CLUSTER_TOKEN="$CLUSTER_TOK" \
    IH2_NODE_CPU_BUDGET="$NODE_CPUS" \
    "$BIN_DIR/ih2-sandboxd" \
        --backend process \
        --bind 127.0.0.1 \
        --port "$api_port" \
        --proxy-port "$proxy_port" \
        --capacity "$NODE_CAPACITY" \
        --cpu-cores 1 \
        --memory-mb 256 \
        --process-dir "$pdir" \
        --process-disk-mb 256 \
        --process-disk-fuse "$PROCESS_DISK_FUSE" \
        --process-scope off \
        --process-ids off \
        --guest-agent "$BIN_DIR/ih2-guest-agentd" \
        --rootfs "$ROOTFS" \
        --cluster-store "$REDIS_URL" \
        --cluster-namespace "$NS" \
        --node-id "bench-node-$i" \
        --advertise-api "http://127.0.0.1:${api_port}" \
        --advertise-proxy "127.0.0.1:${proxy_port}" \
        >"$OUT_DIR/node-$i.log" 2>&1 &
    PIDS+=($!)
done

for idx in 1 2; do
    if [[ "$idx" -eq 1 ]]; then
        ap="$CP1_API"; pp="$CP1_PROXY"
    else
        ap="$CP2_API"; pp="$CP2_PROXY"
    fi
    IH2_API_KEY="$API_KEY" \
    IH2_CLUSTER_TOKEN="$CLUSTER_TOK" \
    "$BIN_DIR/ih2-control-plane" \
        --store "$REDIS_URL" \
        --namespace "$NS" \
        --port "$ap" \
        --proxy-port "$pp" \
        --admission-wait 30 \
        --admission-queue-max 4096 \
        --admission-ticket-ttl 120 \
        >"$OUT_DIR/cp-$idx.log" 2>&1 &
    PIDS+=($!)
done

for _ in $(seq 1 60); do
    nodes="$(curl -fsS "http://127.0.0.1:${CP1_API}/metrics" 2>/dev/null | awk '/^ih2_cluster_nodes / {print $2}' || true)"
    if [[ "$nodes" == "$NODE_COUNT" || "$nodes" == "${NODE_COUNT}.0" ]]; then
        break
    fi
    sleep 0.5
done

echo "Cluster ready ($NODE_COUNT nodes, $((NODE_COUNT * NODE_CAPACITY)) slots)"

# 1. Generate deterministic 64-task POSIX RL corpus
"$BIN_DIR/ih2-replay" record generate \
    --episodes 64 \
    --steps-per-episode 6 \
    --seed 42 \
    --profile terminal-rl \
    --template base \
    --cpus 1 \
    --memory-mb 256 \
    --api daytona-v0 \
    --out "$OUT_DIR/corpus-64.jsonl"

# 2. Record a real episode through the transparent proxy
"$BIN_DIR/ih2-replay" record proxy \
    --listen "127.0.0.1:${PROXY_REC_PORT}" \
    --upstream "http://127.0.0.1:${CP1_API}" \
    --out "$OUT_DIR/recorded-live.jsonl" \
    >"$OUT_DIR/proxy.log" 2>&1 &
PROXY_PID=$!
PIDS+=($PROXY_PID)
sleep 0.5

IH2_API_KEY="$API_KEY" \
"$BIN_DIR/ih2-replay" replay \
    --episodes "$OUT_DIR/corpus-64.jsonl" \
    --endpoint "http://127.0.0.1:${PROXY_REC_PORT}" \
    --api daytona-v0 \
    --episodes-count 4 \
    --concurrency 2 \
    --start-mode burst \
    --timing-mode fast \
    --out "$OUT_DIR/record-drive-report.json"

kill -INT "$PROXY_PID" 2>/dev/null || true
wait "$PROXY_PID" 2>/dev/null || true

# 3. Replay recorded live episodes at LIVE_CONCURRENCY
IH2_API_KEY="$API_KEY" \
"$BIN_DIR/ih2-replay" replay \
    --episodes "$OUT_DIR/recorded-live.jsonl" \
    --endpoint "http://127.0.0.1:${CP1_API}" \
    --endpoint "http://127.0.0.1:${CP2_API}" \
    --api daytona-v0 \
    --episodes-count "$LIVE_CONCURRENCY" \
    --concurrency "$LIVE_CONCURRENCY" \
    --start-mode burst \
    --timing-mode fast \
    --omit-step-details \
    --metrics-url "http://127.0.0.1:${CP1_API}/metrics" \
    --environment "local-wsl2-process-${NODE_COUNT}x${NODE_CAPACITY}" \
    --out "$OUT_DIR/report-live-c${LIVE_CONCURRENCY}.json"

# 4. Full 1,536-episode queued admission workload across both replicas
IH2_API_KEY="$API_KEY" \
"$BIN_DIR/ih2-replay" replay \
    --episodes "$OUT_DIR/corpus-64.jsonl" \
    --endpoint "http://127.0.0.1:${CP1_API}" \
    --endpoint "http://127.0.0.1:${CP2_API}" \
    --api daytona-v0 \
    --episodes-count "$FULL_EPISODES" \
    --concurrency "$FULL_CONCURRENCY" \
    --start-mode burst \
    --timing-mode fast \
    --omit-step-details \
    --metrics-url "http://127.0.0.1:${CP1_API}/metrics" \
    --environment "local-wsl2-process-${NODE_COUNT}x${NODE_CAPACITY}" \
    --out "$OUT_DIR/report-${FULL_EPISODES}-c${FULL_CONCURRENCY}.json"

# 5. Compare cohorts
"$BIN_DIR/ih2-replay" compare \
    "$OUT_DIR/report-live-c${LIVE_CONCURRENCY}.json" \
    "$OUT_DIR/report-${FULL_EPISODES}-c${FULL_CONCURRENCY}.json" \
    --format markdown \
    --out "$OUT_DIR/comparison.md"
