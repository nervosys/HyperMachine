#!/usr/bin/env bash
# Exercise Redis-backed shared FIFO admission with atomic core reservations:
# - impossible-request fast rejection before queueing (422/400/404)
# - mixed E2B + Daytona 0.x/2.x creates across two control-plane replicas
# - cross-replica retry-in-place with x-hm-queue-ticket & Retry-After
# - replica SIGKILL during placement -> lease recovery with zero leaked reservations
# - observability metrics (waiting, tickets, oldest_seconds, reserved_cores, expired_total)
# - simulated Slurm pilot drain under load with replacement pilot respecting FIFO + CPU budget
set -euo pipefail
if [[ $# != 4 || $EUID == 0 ]]; then
    printf 'Run as a non-root user: %s BIN_DIR STATIC_BUSYBOX REDIS_URL NODE_IP\n' "$0" >&2
    exit 2
fi
bin=$(realpath "$1")
busybox=$(realpath "$2")
redis_url=$3
node_ip=$4
repo=$(cd "$(dirname "$0")/.." && pwd)
agent=${HV2_GUEST_AGENTD:-$bin/hv2-guest-agentd}
agent=$(realpath "$agent")
work=$(mktemp -d)
pids=()
cleanup() {
    local status=$?
    for pid in "${pids[@]}"; do kill -TERM "$pid" 2>/dev/null || true; done
    for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
    if ((status != 0)); then
        for log in "$work"/*.log; do
            [[ -f "$log" ]] || continue
            printf '=== %s ===\n' "$log" >&2
            tail -n 100 "$log" >&2
        done
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

mkdir -p "$work/root"/{bin,etc,root,tmp,proc,sys,dev,run}
cp "$busybox" "$work/root/bin/busybox"
while IFS= read -r library; do
    [[ -n "$library" && -e "$library" ]] || continue
    cp -L --parents "$library" "$work/root/"
done < <({ ldd "$agent" 2>/dev/null || true; } |
    awk '{ for (i=1; i<=NF; i++) if ($i ~ /^\//) print $i }')
ln -sf busybox "$work/root/bin/sh"
printf 'root:x:0:0:root:/root:/bin/sh\n' >"$work/root/etc/passwd"
printf 'root:x:0:\n' >"$work/root/etc/group"

export SLURM_JOB_ID=$$ SLURM_CPUS_PER_TASK=4 SLURM_MEM_PER_NODE=4096
export HV2_SLURM_STORE=$redis_url HV2_SLURM_ADVERTISE_IP=$node_ip
export HV2_SLURM_NAMESPACE="admission-rec-$(basename "$work")"
export HV2_CLUSTER_TOKEN=$(python3 -c 'import secrets; print(secrets.token_hex(24))')
export HV2_API_KEY=$(python3 -c 'import secrets; print(secrets.token_hex(24))')
export HV2_SLURM_ROOTFS="$work/root" HV2_SLURM_AGENT="$agent"
export HV2_SLURM_DAEMON="$bin/hv2-sandboxd"
export HV2_ADMISSION_LEASE_MS=2000
export NO_PROXY="127.0.0.1,$node_ip" no_proxy="127.0.0.1,$node_ip"

# Start pilot-1 on 4860/4861.
SLURMD_NODENAME=pilot1 HV2_SLURM_API_PORT=4860 HV2_SLURM_PROXY_PORT=4861 \
    bash "$repo/deploy/slurm/pilot.sh" >"$work/pilot1.log" 2>&1 &
pilot1_pid=$!
pids+=("$pilot1_pid")

# Start two control-plane replicas on 4862/4863 and 4864/4865.
for n in 0 1; do
    port=$((4862 + n * 2))
    "$bin/hv2-control-plane" --store "$redis_url" --namespace "$HV2_SLURM_NAMESPACE" \
        --port "$port" --proxy-port "$((port+1))" \
        --admission-wait 3 --admission-ticket-ttl 4 \
        >"$work/replica-$n.log" 2>&1 &
    pids+=("$!")
    eval "rep${n}_pid=$!"
done

python3 - "$pilot1_pid" "$rep0_pid" "$repo" "$work" <<'PY'
import concurrent.futures
import json
import os
import re
import signal
import subprocess
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

pilot1_pid, rep0_pid, repo, work = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]

def raw_call(replica, method, path, body=None, ticket=None, bearer=False, timeout=25):
    headers = {"Content-Type": "application/json"}
    if bearer:
        headers["Authorization"] = f"Bearer {os.environ['HV2_API_KEY']}"
    else:
        headers["X-API-Key"] = os.environ["HV2_API_KEY"]
    if ticket:
        headers["x-hm-queue-ticket"] = ticket
    data = None if body is None else json.dumps(body).encode()
    req = Request(f"http://127.0.0.1:{4862 + replica * 2}{path}", data=data, method=method, headers=headers)
    try:
        with urlopen(req, timeout=timeout) as resp:
            content = resp.read()
            return resp.status, dict(resp.headers), content
    except HTTPError as err:
        return err.code, dict(err.headers), err.read()

def api(replica, method, path, body=None, ticket=None, bearer=False, timeout=25):
    st, hdrs, raw = raw_call(replica, method, path, body, ticket, bearer, timeout)
    parsed = json.loads(raw.decode()) if raw else None
    return st, hdrs, parsed

def metrics_text(replica):
    st, _, raw = raw_call(replica, "GET", "/metrics")
    assert st == 200, st
    return raw.decode()

def metric_val(text, name):
    m = re.search(rf"^{re.escape(name)}\s+([0-9.eE+-]+)$", text, re.M)
    assert m, f"metric {name} missing from:\n{text}"
    return float(m.group(1))

# Wait for both replicas and pilot-1.
for replica in (0, 1):
    for _ in range(60):
        try:
            st, _, nodes = api(replica, "GET", "/cluster/nodes")
            if st == 200 and len(nodes) == 1 and nodes[0].get("allocatable_cores") == 4:
                break
        except URLError:
            pass
        time.sleep(0.2)
    else:
        raise AssertionError(f"replica {replica} never saw 4-core pilot-1")

print("[1/5] Impossible request fast rejection before queueing")
st, hdrs, err = api(0, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 8})
assert st == 422, (st, err)
assert "x-hm-queue-ticket" not in {k.lower() for k in hdrs}, hdrs

st, _, _ = api(0, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 0})
assert st == 400, st

st, _, _ = api(0, "POST", "/sandboxes", {"templateID": "missing-tpl", "cpuCount": 1})
assert st == 404, st

print("[2/5] Mixed E2B + Daytona 0.x/2.x creates, FIFO and cross-replica retry-in-place")
st, _, g_e2b = api(0, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 2})
assert st == 201, (st, g_e2b)
st, _, g_dt0 = api(1, "POST", "/api/sandbox", {"snapshot": "base", "cpu": 1}, bearer=True)
assert st == 200, (st, g_dt0)
st, _, g_dt2 = api(0, "POST", "/api/v2/sandboxes", {"image": "base", "cpu": 1}, bearer=True)
assert st == 200, (st, g_dt2)

# All 4 cores are full! A 3-core Daytona 0.x create waits and times out with a queue ticket.
st, hdrs, body = api(0, "POST", "/api/sandbox", {"snapshot": "base", "cpu": 3}, bearer=True)
assert st == 503, (st, body)
low = {k.lower(): v for k, v in hdrs.items()}
ticket = low.get("x-hm-queue-ticket")
assert ticket and low.get("retry-after") == "1", (hdrs, body)

# Submit younger 1-core E2B create on replica 0, and retry older 3-core Daytona ticket on replica 1.
with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
    older = pool.submit(api, 1, "POST", "/api/sandbox", {"snapshot": "base", "cpu": 3}, ticket, True)
    time.sleep(0.35)
    younger = pool.submit(api, 0, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 1})
    time.sleep(0.35)
    # Check live admission metrics while both are queued!
    mtxt = metrics_text(1)
    assert metric_val(mtxt, "hv2_control_admission_waiting") >= 2.0, mtxt
    assert metric_val(mtxt, "hv2_control_admission_oldest_seconds") > 0.0, mtxt
    assert "hv2_control_admission_reserved_cores" in mtxt, mtxt
    assert "hv2_control_admission_expired_total" in mtxt, mtxt

    # Free 1 core -> younger (1 core) MUST NOT overtake older (3 cores)!
    api(0, "DELETE", f"/sandboxes/{g_dt0['id']}")
    time.sleep(0.6)
    assert not younger.done(), "younger 1-core E2B overtook older 3-core Daytona ticket"
    # Free 2 more cores (total 3 free) -> older Daytona 3-core lands first!
    api(0, "DELETE", f"/sandboxes/{g_e2b['sandboxID']}")
    st_o, _, sb_o = older.result(timeout=10)
    assert st_o == 200, (st_o, sb_o)
    assert not younger.done(), "pilot oversubscribed past 4 cores"
    # Free the 3-core Daytona sandbox -> younger E2B lands!
    api(1, "DELETE", f"/api/sandbox/{sb_o['id']}", bearer=True)
    st_y, _, sb_y = younger.result(timeout=10)
    assert st_y == 201, (st_y, sb_y)
    api(0, "DELETE", f"/sandboxes/{sb_y['sandboxID']}")
api(0, "DELETE", f"/sandboxes/{g_dt2['id']}")

print("[3/5] Ticket expiry increments hv2_control_admission_expired_total")
# Fill 4 cores, create a ticket, let it detach and expire after 4s TTL.
fillers = []
for _ in range(4):
    st, _, g = api(1, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 1})
    assert st == 201, (st, g)
    fillers.append(g["sandboxID"])
st, hdrs, _ = api(1, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 1})
assert st == 503
# Wait past 4s ticket_ttl for expiry.
time.sleep(4.6)
mtxt = metrics_text(1)
assert metric_val(mtxt, 'hv2_control_admission_expired_total{reason="ttl"}') >= 1.0, mtxt

print("[4/5] Drain pilot-1 under load, retry ticket through other replica on pilot-2 with FIFO + CPU budget")
# pilot-1 is currently full (4 x 1-core fillers). Obtain a 3-core Daytona ticket on replica-0.
st, hdrs, body = api(0, "POST", "/api/sandbox", {"snapshot": "base", "cpu": 3}, bearer=True)
assert st == 503, (st, body)
low = {k.lower(): v for k, v in hdrs.items()}
drain_ticket = low.get("x-hm-queue-ticket")
assert drain_ticket and low.get("retry-after") == "1", (hdrs, body)

# Drain pilot-1 under load (SIGTERM) and launch replacement 4-core pilot-2.
os.kill(pilot1_pid, signal.SIGTERM)
env2 = dict(os.environ)
env2["SLURMD_NODENAME"] = "pilot2"
env2["HV2_SLURM_API_PORT"] = "4866"
env2["HV2_SLURM_PROXY_PORT"] = "4867"
p2_log = open(f"{work}/pilot2.log", "wb")
p2 = subprocess.Popen(["bash", f"{repo}/deploy/slurm/pilot.sh"], env=env2, stdout=p2_log, stderr=subprocess.STDOUT)
try:
    # Wait until pilot-1 withdraws placement capacity AND pilot-2 registers with 4 allocatable cores.
    for _ in range(60):
        _, _, nodes = api(1, "GET", "/cluster/nodes")
        p1_active = any("pilot1" in n["id"] and n["capacity"] > 0 for n in nodes)
        p2_ready = any("pilot2" in n["id"] and n.get("allocatable_cores") == 4 and n["capacity"] > 0 for n in nodes)
        if not p1_active and p2_ready:
            break
        time.sleep(0.1)
    else:
        raise AssertionError(f"pilot-1 did not drain or pilot-2 did not join: {nodes}")

    # Retry the older 3-core Daytona ticket on the OTHER replica (replica-1) concurrently with
    # a younger 2-core E2B create on replica-0. Together they need 5 cores > pilot-2's 4-core budget,
    # so the older ticket must land first and the younger create must wait until room frees!
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        first_repl = pool.submit(api, 1, "POST", "/api/sandbox", {"snapshot": "base", "cpu": 3}, drain_ticket, True)
        time.sleep(0.15)
        second_repl = pool.submit(api, 0, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 2})
        st1, _, sb1 = first_repl.result(timeout=10)
        assert st1 == 200, (st1, sb1)
        time.sleep(0.5)
        assert not second_repl.done(), "pilot-2 oversubscribed past 4-core budget (3 + 2 cores)"
        api(1, "DELETE", f"/api/sandbox/{sb1['id']}", bearer=True)
        st2, _, sb2 = second_repl.result(timeout=10)
        assert st2 == 201, (st2, sb2)
        api(0, "DELETE", f"/sandboxes/{sb2['sandboxID']}")

    print("[5/5] SIGKILL replica-0 while queued/placing -> replica-1 recovers with zero leaked reservations")
    # Fill 3 of 4 cores on pilot-2 (1 core free).
    p2_fillers = []
    for _ in range(3):
        st, _, g = api(1, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 1})
        assert st == 201, (st, g)
        p2_fillers.append(g["sandboxID"])
    # replica-0 holds head of queue waiting for 2 cores; immediately SIGKILL replica-0!
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        doomed = pool.submit(api, 0, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 2})
        time.sleep(0.4)
        os.kill(rep0_pid, signal.SIGKILL)
        # Free 1 more core (now 2 cores free) and submit a 2-core create on surviving replica-1!
        api(1, "DELETE", f"/sandboxes/{p2_fillers.pop()}")
        survivor = pool.submit(api, 1, "POST", "/sandboxes", {"templateID": "base", "cpuCount": 2})
        # Within 2s lease expiry + poll, replica-1 must reap replica-0's orphaned lease and land survivor!
        st_s, _, sb_s = survivor.result(timeout=10)
        assert st_s == 201, (st_s, sb_s)
        try:
            doomed.result(timeout=2)
        except Exception:
            pass
        api(1, "DELETE", f"/sandboxes/{sb_s['sandboxID']}")

    for sid in p2_fillers:
        api(1, "DELETE", f"/sandboxes/{sid}")
    time.sleep(0.3)
    mtxt = metrics_text(1)
    assert metric_val(mtxt, "hv2_control_admission_reserved_cores") == 0.0, mtxt
finally:
    p2.terminate()
    try:
        p2.wait(timeout=10)
    except subprocess.TimeoutExpired:
        p2.kill()
    p2_log.close()

print("ALL GAP 4 SHARED ADMISSION, RECOVERY, METRICS AND PILOT-DRAIN CHECKS PASSED!")
PY
