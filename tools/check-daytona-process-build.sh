#!/usr/bin/env bash
# Exercise the process backend with a minimal static BusyBox root filesystem.
set -euo pipefail
if [[ $# != 2 || $EUID == 0 ]]; then
    printf 'Run as a non-root user: %s BIN_DIR STATIC_BUSYBOX\n' "$0" >&2
    exit 2
fi
bin=$(realpath "$1")
busybox=$(realpath "$2")
work=$(mktemp -d)
node=
cleanup() {
    local status=$?
    if [[ -n $node ]]; then
        kill -TERM "$node" 2>/dev/null || true
        wait "$node" || true
    fi
    if ((status != 0)); then cat "$work/node.log" >&2; fi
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
for name in sh cat rm; do ln -s busybox "$work/root/bin/$name"; done
printf 'root:x:0:0:root:/root:/bin/sh\n' >"$work/root/etc/passwd"
printf 'root:x:0:\n' >"$work/root/etc/group"
printf 'base file\n' >"$work/root/etc/old"
mkdir "$work/bind"
touch "$work/bind/sentinel"
port=${IH2_BUILD_TEST_PORT:-3984}
proxy=${IH2_BUILD_TEST_PROXY_PORT:-3985}
export NO_PROXY=127.0.0.1 no_proxy=127.0.0.1
if curl -s -o /dev/null "http://127.0.0.1:$port/"; then
    printf 'Port %s is in use\n' "$port" >&2
    exit 1
fi
IH2_NODE_CPU_BUDGET=1 "$bin/ih2-sandboxd" --backend process \
    --rootfs "$work/root" --process-dir "$work/process" --process-scope off \
    --guest-agent "$bin/ih2-guest-agentd" --cpu-cores 1 --capacity 4 \
    --process-bind "$work/bind:/private-fixture" \
    --port "$port" --proxy-port "$proxy" >"$work/node.log" 2>&1 &
node=$!
for _ in {1..50}; do
    if curl -fs "http://127.0.0.1:$port/api/sandbox" >/dev/null; then break; fi
    if ! kill -0 "$node" 2>/dev/null; then cat "$work/node.log" >&2; exit 1; fi
    sleep 0.2
done

python3 - "$port" <<'PY'
import json
import sys
from urllib.error import HTTPError
from urllib.request import Request, urlopen

base = f"http://127.0.0.1:{sys.argv[1]}/api"

def request(method, path, payload=None):
    body = json.dumps(payload).encode() if payload is not None else None
    query = Request(base + path, data=body, method=method,
                    headers={"Content-Type": "application/json"})
    with urlopen(query, timeout=60) as response:
        content = response.read()
        return json.loads(content) if content else None

recipe = {"buildInfo": {"dockerfileContent": (
    "FROM base\n"
    "RUN test ! -e /private-fixture/sentinel && rm /etc/old && printf built > /etc/built\n"
    "ENV IH_BUILD_TEST=ready\n"
)}}

def verify(sandbox):
    result = request("POST", f"/toolbox/{sandbox['id']}/process/execute", {
        "command": 'test ! -e /etc/old && printf "%s/" "$IH_BUILD_TEST" && cat /etc/built',
    })
    assert result["exitCode"] == 0 and result["result"] == "ready/built", result

try:
    first = request("POST", "/sandbox", recipe)
except HTTPError as exc:
    raise RuntimeError(exc.read().decode()) from exc
try:
    verify(first)
    try:
        request("POST", "/sandbox", {})
    except HTTPError as exc:
        assert exc.code == 503, exc
    else:
        raise AssertionError("the node admitted a second guest past its CPU budget")
finally:
    request("DELETE", f"/sandbox/{first['id']}")
second = request("POST", "/sandbox", recipe)
try:
    verify(second)
finally:
    request("DELETE", f"/sandbox/{second['id']}")
print("process build, reuse and CPU budget passed")
PY
test -f "$work/root/etc/old"
test ! -e "$work/root/etc/built"
