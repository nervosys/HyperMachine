#!/usr/bin/env bash
# Run one simulated Slurm pilot and two control planes against a real Redis.
set -euo pipefail
if [[ $# != 4 || $EUID == 0 ]]; then
    printf 'Run as a non-root user: %s BIN_DIR STATIC_BUSYBOX REDIS_URL NODE_IP\n' "$0" >&2
    exit 2
fi
bin=$(realpath "$1")
busybox=$(realpath "$2")
repo=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
pids=()
cleanup() {
    local status=$?
    for pid in "${pids[@]}"; do kill -TERM "$pid" 2>/dev/null || true; done
    for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
    if ((status != 0)); then cat "$work"/*.log >&2; fi
    rm -rf -- "$work"
}
trap cleanup EXIT
mkdir -p "$work/root"/{bin,etc,root,tmp,proc,sys,dev,run}
cp "$busybox" "$work/root/bin/busybox"
# The test root must also support a dynamically linked guest agent.
while IFS= read -r library; do
    cp -L --parents "$library" "$work/root/"
done < <({ ldd "$bin/ih2-guest-agentd" 2>/dev/null || true; } |
    awk '{ for (i=1; i<=NF; i++) if ($i ~ /^\//) print $i }')
ln -s busybox "$work/root/bin/sh"
printf 'root:x:0:0:root:/root:/bin/sh\n' >"$work/root/etc/passwd"
printf 'root:x:0:\n' >"$work/root/etc/group"

export SLURM_JOB_ID=$$ SLURM_CPUS_PER_TASK=4 SLURM_MEM_PER_NODE=4096
export IH2_SLURM_STORE=$3 IH2_SLURM_ADVERTISE_IP=$4
export IH2_SLURM_NAMESPACE="admission-test-$(basename "$work")"
export IH2_CLUSTER_TOKEN=$(python3 -c 'import secrets; print(secrets.token_hex(32))')
export IH2_API_KEY=$(python3 -c 'import secrets; print(secrets.token_hex(32))')
export IH2_SLURM_ROOTFS="$work/root" IH2_SLURM_AGENT="$bin/ih2-guest-agentd"
export IH2_SLURM_DAEMON="$bin/ih2-sandboxd" IH2_SLURM_API_PORT=4780 IH2_SLURM_PROXY_PORT=4781
export NO_PROXY="127.0.0.1,$4" no_proxy="127.0.0.1,$4"

for url in "http://$4:4780" http://127.0.0.1:4782 http://127.0.0.1:4784; do
    if curl -s -o /dev/null "$url"; then printf 'In use: %s\n' "$url" >&2; exit 1; fi
done
bash "$repo/deploy/slurm/pilot.sh" >"$work/pilot.log" 2>&1 &
pids+=("$!")
for n in 0 1; do
    port=$((4782 + n * 2))
    "$bin/ih2-control-plane" --store "$3" --namespace "$IH2_SLURM_NAMESPACE" \
        --port "$port" --proxy-port "$((port+1))" --admission-wait 6 \
        >"$work/replica-$n.log" 2>&1 &
    pids+=("$!")
done

python3 - "${pids[0]}" <<'PY'
import concurrent.futures
import json
import os
import signal
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

def call(replica, method, path, body=None, ticket=None):
    headers = {"Content-Type": "application/json", "X-API-Key": os.environ["IH2_API_KEY"]}
    if ticket:
        headers["x-ih-queue-ticket"] = ticket
    data = None if body is None else json.dumps(body).encode()
    req = Request(f"http://127.0.0.1:{4782 + replica * 2}{path}", data=data,
                  method=method, headers=headers)
    with urlopen(req, timeout=20) as response:
        content = response.read()
        return json.loads(content) if content else None

for replica in range(2):
    for _ in range(60):
        try:
            call(replica, "GET", "/sandboxes")
            break
        except URLError:
            time.sleep(0.15)
    else:
        raise AssertionError("control plane never answered")

def create(replica, cpus, ticket=None):
    return call(replica, "POST", "/sandboxes", {"templateID": "base", "cpuCount": cpus}, ticket)

def remove(guest):
    call(0, "DELETE", f"/sandboxes/{guest['sandboxID']}")

for _ in range(40):
    try:
        guests = [create(0, 1)]
        break
    except HTTPError as exc:
        if exc.code != 404:
            raise
        time.sleep(0.25)
else:
    raise AssertionError("pilot never registered its template")
guests.extend(create(0, 1) for _ in range(3))

try:
    create(0, 3)
except HTTPError as exc:
    assert exc.code == 503, exc
    ticket = exc.headers["x-ih-queue-ticket"]
    assert ticket and exc.headers["Retry-After"] == "1", exc.headers
else:
    raise AssertionError("the pool accepted a request above its core budget")

with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
    younger = pool.submit(create, 0, 1)
    older = pool.submit(create, 1, 3, ticket)
    time.sleep(0.5)
    remove(guests.pop())
    time.sleep(0.5)
    assert not younger.done(), "a younger ticket overtook the shared head"
    remove(guests.pop())
    remove(guests.pop())
    old_guest = older.result(timeout=4)
    assert not younger.done(), "the node admitted more than four cores"
    remove(old_guest)
    new_guest = younger.result(timeout=3)
    remove(new_guest)
remove(guests.pop())
print("two replicas preserved cross-replica retry order at a four-core Slurm pilot")

create(1, 1)
nodes = call(0, "GET", "/cluster/nodes")
assert len(nodes) == 1 and nodes[0]["capacity"] > 0, nodes
os.kill(int(sys.argv[1]), signal.SIGTERM)
for _ in range(40):
    nodes = call(1, "GET", "/cluster/nodes")
    if not nodes:
        break
    time.sleep(0.1)
else:
    raise AssertionError(f"pilot left live placement capacity after shutdown: {nodes}")
print("pilot unregistered on SIGTERM while a guest was active")
PY
