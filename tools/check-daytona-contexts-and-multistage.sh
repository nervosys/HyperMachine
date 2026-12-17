#!/usr/bin/env bash
# End-to-end check for Daytona 0.x & 2.x build contexts, multi-stage
# Dockerfiles, cache invalidation, negative security cases, and two-team
# control-plane interpreter/PTY WebSockets + process-pause semantics.
set -euo pipefail
if [[ $# -lt 2 || $# -gt 3 || $EUID == 0 ]]; then
    printf 'Run as a non-root user: %s BIN_DIR STATIC_BUSYBOX [GUEST_AGENT]\n' "$0" >&2
    exit 2
fi
bin=$(realpath "$1")
busybox=$(realpath "$2")
agent=${3:-$bin/hv2-guest-agentd}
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
            tail -n 120 "$log" >&2
        done
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

# Build a self-contained rootfs with busybox + python3 so interpreter & PTY work
# without bind-mounting host /usr.
mkdir -p "$work/root"/{bin,usr/bin,etc,root,tmp,proc,sys,dev,run}
cp "$busybox" "$work/root/bin/busybox"
for name in sh ash cat ls rm cp mv mkdir rmdir touch echo printf sleep test tar gzip gunzip ps kill grep sed head tail wc chmod chown ln env pwd id true false; do
    ln -sf busybox "$work/root/bin/$name"
done
pybin=$(command -v python3)
cp -L "$pybin" "$work/root/usr/bin/python3"
ln -sf python3 "$work/root/usr/bin/python"
ln -sf /usr/bin/python3 "$work/root/bin/python3"
pylib=$(python3 -c 'import sysconfig; print(sysconfig.get_paths()["stdlib"])')
mkdir -p "$work/root/$(dirname "$pylib")"
cp -a "$pylib" "$work/root/$pylib"
for target in "$agent" "$work/root/usr/bin/python3"; do
    while IFS= read -r lib; do
        [[ -n "$lib" && -e "$lib" ]] || continue
        cp -L --parents "$lib" "$work/root/"
    done < <({ ldd "$target" 2>/dev/null || true; } |
        awk '{ for (i=1; i<=NF; i++) if ($i ~ /^\//) print $i }')
done
printf 'root:x:0:0:root:/root:/bin/sh\n' >"$work/root/etc/passwd"
printf 'root:x:0:\n' >"$work/root/etc/group"

node_port=${HV2_CTX_NODE_PORT:-4810}
node_proxy=${HV2_CTX_NODE_PROXY_PORT:-4811}
cp_node_port=${HV2_CTX_CP_NODE_PORT:-4812}
cp_node_proxy=${HV2_CTX_CP_NODE_PROXY_PORT:-4813}
cp_port=${HV2_CTX_CP_PORT:-4814}
cp_proxy=${HV2_CTX_CP_PROXY_PORT:-4815}
redis_port=${HV2_CTX_REDIS_PORT:-4816}
export NO_PROXY=127.0.0.1 no_proxy=127.0.0.1

# 1. Start standalone rootless process node.
"$bin/hv2-sandboxd" --backend process \
    --rootfs "$work/root" --process-dir "$work/node-proc" --process-scope off \
    --guest-agent "$agent" --cpu-cores 1 --capacity 8 \
    --port "$node_port" --proxy-port "$node_proxy" \
    >"$work/standalone.log" 2>&1 &
pids+=("$!")

# 2. Connect to Redis (HV2_TEST_REDIS or spawn private redis-server if installed).
if [[ -n ${HV2_TEST_REDIS:-} ]]; then
    redis_url=$HV2_TEST_REDIS
elif command -v redis-server >/dev/null 2>&1; then
    redis-server --save "" --appendonly no --bind 127.0.0.1 --port "$redis_port" \
        --dir "$work" >"$work/redis.log" 2>&1 &
    pids+=("$!")
    for _ in {1..40}; do
        if python3 -c "import socket; s=socket.create_connection(('127.0.0.1', $redis_port), 0.2); s.close()" 2>/dev/null; then
            break
        fi
        sleep 0.1
    done
    redis_url="redis://127.0.0.1:$redis_port"
else
    redis_url="redis://127.0.0.1:6379"
fi

cluster_token=$(python3 -c 'import secrets; print(secrets.token_hex(24))')
key_alpha=$(python3 -c 'import secrets; print("alpha-" + secrets.token_hex(16))')
key_beta=$(python3 -c 'import secrets; print("beta-" + secrets.token_hex(16))')
ns="daytona-ctx-$(basename "$work")"
python3 - "$work/keys.json" "$key_alpha" "$key_beta" <<'PY'
import hashlib, json, sys, time
out, ka, kb = sys.argv[1:4]
exp = int(time.time()) + 3600
policies = [
    {
        "sha256": hashlib.sha256(ka.encode()).hexdigest(),
        "expires_at": exp,
        "preset": "developer",
        "team_id": "team-alpha",
        "principal_id": "alice",
    },
    {
        "sha256": hashlib.sha256(kb.encode()).hexdigest(),
        "expires_at": exp,
        "preset": "developer",
        "team_id": "team-beta",
        "principal_id": "bob",
    },
]
with open(out, "w") as f:
    json.dump(policies, f)
PY

"$bin/hv2-sandboxd" --backend process \
    --rootfs "$work/root" --process-dir "$work/cp-node-proc" --process-scope off \
    --guest-agent "$agent" --cpu-cores 1 --capacity 8 \
    --port "$cp_node_port" --proxy-port "$cp_node_proxy" \
    --cluster-store "$redis_url" --cluster-namespace "$ns" \
    --node-id "ctx-node-1" \
    --advertise-api "http://127.0.0.1:$cp_node_port" \
    --advertise-proxy "127.0.0.1:$cp_node_proxy" \
    --cluster-token "$cluster_token" \
    >"$work/cp-node.log" 2>&1 &
pids+=("$!")

"$bin/hv2-control-plane" \
    --store "$redis_url" --namespace "$ns" \
    --port "$cp_port" --proxy-port "$cp_proxy" \
    --cluster-token "$cluster_token" \
    --api-keys-file "$work/keys.json" \
    >"$work/control.log" 2>&1 &
pids+=("$!")

for port in "$node_port" "$cp_port"; do
    for _ in {1..60}; do
        if curl -s -o /dev/null "http://127.0.0.1:$port/health" || curl -s -o /dev/null "http://127.0.0.1:$port/api/sandbox"; then
            break
        fi
        sleep 0.2
    done
done

python3 - "$node_port" "$cp_port" "$key_alpha" "$key_beta" <<'PY'
import base64
import concurrent.futures
import gzip
import hashlib
import io
import json
import os
import socket
import struct
import sys
import tarfile
import time
from urllib.error import HTTPError
from urllib.parse import urlparse
from urllib.request import Request, urlopen

node_port, cp_port, key_alpha, key_beta = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
NODE_BASE = f"http://127.0.0.1:{node_port}"
CP_BASE = f"http://127.0.0.1:{cp_port}"

def make_tar(entries, compress=False):
    buf = io.BytesIO()
    mode = "w:gz" if compress else "w"
    with tarfile.open(fileobj=buf, mode=mode) as tf:
        for item in entries:
            kind = item[0]
            name = item[1]
            ti = tarfile.TarInfo(name=name)
            if kind == "file":
                data = item[2]
                ti.size = len(data)
                ti.mode = item[3] if len(item) > 3 else 0o644
                tf.addfile(ti, io.BytesIO(data))
            elif kind == "symlink":
                ti.type = tarfile.SYMTYPE
                ti.linkname = item[2]
                tf.addfile(ti)
    return buf.getvalue()

def http_req(url, method="GET", body=None, headers=None, timeout=60):
    hdrs = dict(headers or {})
    if isinstance(body, (dict, list)):
        body = json.dumps(body).encode()
        hdrs.setdefault("Content-Type", "application/json")
    req = Request(url, data=body, method=method, headers=hdrs)
    try:
        with urlopen(req, timeout=timeout) as resp:
            return resp.status, dict(resp.headers), resp.read()
    except HTTPError as err:
        return err.code, dict(err.headers), err.read()

def api_json(base, path, method="GET", body=None, token=None, extra_headers=None, timeout=90):
    hdrs = dict(extra_headers or {})
    if token:
        hdrs["Authorization"] = f"Bearer {token}"
    st, rh, raw = http_req(base + path, method=method, body=body, headers=hdrs, timeout=timeout)
    parsed = json.loads(raw.decode()) if raw else None
    return st, rh, parsed

# Minimal RFC6455 WebSocket client (stdlib only) for control-plane WS verification.
class MiniWS:
    def __init__(self, url, headers=None, timeout=15):
        p = urlparse(url)
        self.sock = socket.create_connection((p.hostname, p.port), timeout=timeout)
        self.sock.settimeout(timeout)
        key = base64.b64encode(os.urandom(16)).decode()
        path = p.path + (f"?{p.query}" if p.query else "")
        lines = [
            f"GET {path} HTTP/1.1",
            f"Host: {p.hostname}:{p.port}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
        ]
        for k, v in (headers or {}).items():
            lines.append(f"{k}: {v}")
        req = ("\r\n".join(lines) + "\r\n\r\n").encode()
        self.sock.sendall(req)
        resp = b""
        while b"\r\n\r\n" not in resp:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("EOF during WS handshake")
            resp += chunk
        head, self.buf = resp.split(b"\r\n\r\n", 1)
        status_line = head.split(b"\r\n", 1)[0].decode()
        self.status = int(status_line.split()[1])

    def _read_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise EOFError("ws closed")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def send(self, payload, binary=False):
        data = payload if isinstance(payload, bytes) else payload.encode()
        opcode = 0x2 if binary else 0x1
        mask = os.urandom(4)
        header = bytearray([0x80 | opcode])
        length = len(data)
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        self.sock.sendall(bytes(header) + masked)

    def recv(self):
        b1, b2 = self._read_exact(2)
        opcode = b1 & 0x0F
        masked = bool(b2 & 0x80)
        length = b2 & 0x7F
        if length == 126:
            length = struct.unpack("!H", self._read_exact(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", self._read_exact(8))[0]
        mask = self._read_exact(4) if masked else None
        data = self._read_exact(length)
        if mask:
            data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        if opcode == 0x8:
            code = struct.unpack("!H", data[:2])[0] if len(data) >= 2 else 1005
            reason = data[2:].decode(errors="replace") if len(data) > 2 else ""
            return ("close", code, reason)
        if opcode == 0x1:
            return ("text", data.decode())
        if opcode == 0x2:
            return ("binary", data)
        if opcode == 0x9:
            self.sock.sendall(bytes([0x8A, 0x80, 0, 0, 0, 0]))
            return self.recv()
        return ("other", data)

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass

# Wait for control plane to discover node.
for _ in range(50):
    st, _, snaps = api_json(CP_BASE, "/api/snapshots", token=key_alpha)
    if st == 200 and any(s["id"] == "base" for s in snaps.get("items", [])):
        break
    time.sleep(0.2)
else:
    raise AssertionError("control plane never saw base template")

print("[1/6] Standalone node: 0.x push-access + local COPY/ADD + multi-stage + cache invalidation")
st, _, push = api_json(NODE_BASE, "/api/object-storage/push-access")
assert st == 200, (st, push)
s3_base = f"{push['storageUrl']}/{push['bucket']}/{push['organizationId']}"
s3_hdrs = {"x-amz-security-token": push["sessionToken"]}

# Negative checks on S3 upload: escaping path (400), escaping symlink (400), broken digest (422), bad org (403).
evil_path_tar = make_tar([("file", "../escape.txt", b"no")])
st, _, _ = http_req(f"{s3_base}/evil1/context.tar", "PUT", evil_path_tar, s3_hdrs)
assert st == 400, f"expected 400 for escaping path, got {st}"

evil_link_tar = make_tar([("symlink", "link", "../../etc/passwd")])
st, _, _ = http_req(f"{s3_base}/evil2/context.tar", "PUT", evil_link_tar, s3_hdrs)
assert st == 400, f"expected 400 for escaping symlink, got {st}"

good_tar_v1 = make_tar([
    ("file", "app.txt", b"hello-v1\n"),
    ("file", "bundle.tar", make_tar([("file", "inside.txt", b"from-add\n")])),
])
bad_sha = "0" * 64
st, _, _ = http_req(f"{s3_base}/ctxv1/context.tar", "PUT", good_tar_v1, {**s3_hdrs, "x-amz-content-sha256": bad_sha})
assert st == 422, f"expected 422 for broken sha256, got {st}"

wrong_org_url = f"{push['storageUrl']}/{push['bucket']}/wrong-org/ctxv1/context.tar"
st, _, _ = http_req(wrong_org_url, "PUT", good_tar_v1, s3_hdrs)
assert st == 403, f"expected 403 for wrong org, got {st}"

# HEAD before upload -> 404; PUT with valid SHA-256 -> 200; HEAD after -> 200.
st, _, _ = http_req(f"{s3_base}/ctxv1/context.tar", "HEAD", None, s3_hdrs)
assert st == 404, f"expected 404 before upload, got {st}"
good_sha_v1 = hashlib.sha256(good_tar_v1).hexdigest()
st, _, _ = http_req(f"{s3_base}/ctxv1/context.tar", "PUT", good_tar_v1, {**s3_hdrs, "x-amz-content-sha256": good_sha_v1})
assert st == 200, f"expected 200 on S3 PUT, got {st}"
st, _, _ = http_req(f"{s3_base}/ctxv1/context.tar", "HEAD", None, s3_hdrs)
assert st == 200, f"expected 200 on S3 HEAD, got {st}"

# Missing context (404), COPY without context (400), bad COPY --from (400).
st, _, _ = api_json(NODE_BASE, "/api/sandbox", "POST", {"buildInfo": {"dockerfileContent": "FROM base\nCOPY app.txt /app/app.txt\n", "contextHashes": ["missing"]}})
assert st == 404, f"expected 404 for missing context, got {st}"
st, _, _ = api_json(NODE_BASE, "/api/sandbox", "POST", {"buildInfo": {"dockerfileContent": "FROM base\nCOPY app.txt /app/app.txt\n"}})
assert st == 400, f"expected 400 for COPY without context, got {st}"
st, _, _ = api_json(NODE_BASE, "/api/sandbox", "POST", {"buildInfo": {"dockerfileContent": "FROM base\nCOPY --from=nope /a /b\n"}})
assert st == 400, f"expected 400 for unknown COPY --from, got {st}"

# Multi-stage Dockerfile using local COPY + ADD + COPY --from=builder.
dockerfile = (
    "FROM base AS builder\n"
    "COPY app.txt /src/app.txt\n"
    "ADD bundle.tar /src/unpacked/\n"
    "RUN mkdir -p /out && cat /src/app.txt /src/unpacked/inside.txt > /out/artifact.txt && echo secret > /builder-only.txt\n"
    "FROM base\n"
    "COPY --from=builder /out/artifact.txt /app/artifact.txt\n"
)

# Async 0.x SDK create + live build logs + concurrent create of the same recipe.
def async_create_v0(ctx_hash):
    st, _, pending = api_json(
        NODE_BASE, "/api/sandbox", "POST",
        {"buildInfo": {"dockerfileContent": dockerfile, "contextHashes": [ctx_hash]}},
        extra_headers={"X-Daytona-SDK-Version": "0.190.0"},
    )
    assert st == 200 and pending["state"] == "pending_build", (st, pending)
    sid = pending["id"]
    st, _, url_obj = api_json(NODE_BASE, f"/api/sandbox/{sid}/build-logs-url")
    assert st == 200 and "url" in url_obj, (st, url_obj)
    # Stream build logs until EOF.
    _, _, log_bytes = http_req(url_obj["url"], "GET", timeout=90)
    for _ in range(90):
        st, _, desc = api_json(NODE_BASE, f"/api/sandbox/{sid}")
        assert st == 200, (st, desc)
        if desc["state"] == "started":
            return sid, log_bytes.decode()
        assert desc["state"] != "build_failed", desc
        time.sleep(0.25)
    raise AssertionError("async build never reached started")

with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
    f1 = pool.submit(async_create_v0, "ctxv1")
    f2 = pool.submit(async_create_v0, "ctxv1")
    sid1, logs1 = f1.result()
    sid2, logs2 = f2.result()

assert ("Building stage 1/2" in logs1 or "Building stage 1/2" in logs2), (logs1, logs2)
assert ("Copying /out/artifact.txt from stage 1" in logs1 or "Copying /out/artifact.txt from stage 1" in logs2), (logs1, logs2)

for sid in (sid1, sid2):
    st, _, ex = api_json(NODE_BASE, f"/api/toolbox/{sid}/process/execute", "POST", {
        "command": "cat /app/artifact.txt && test ! -e /builder-only.txt && echo OK"
    })
    assert st == 200 and ex["exitCode"] == 0 and ex["result"] == "hello-v1\nfrom-add\nOK\n", (st, ex)
    api_json(NODE_BASE, f"/api/sandbox/{sid}", "DELETE")

# Verify no temporary intermediate stage templates leaked into snapshots.
st, _, snaps = api_json(NODE_BASE, "/api/snapshots")
assert st == 200
assert not any("-s0-" in s["id"] for s in snaps["items"]), f"temp stage leaked: {snaps}"

# Changed local file with UNCHANGED Dockerfile -> cache miss -> new content!
good_tar_v2 = make_tar([
    ("file", "app.txt", b"hello-v2-changed\n"),
    ("file", "bundle.tar", make_tar([("file", "inside.txt", b"from-add-v2\n")])),
])
st, _, _ = http_req(f"{s3_base}/ctxv2/context.tar", "PUT", good_tar_v2, s3_hdrs)
assert st == 200
st, _, sb_v2 = api_json(NODE_BASE, "/api/sandbox", "POST", {
    "buildInfo": {"dockerfileContent": dockerfile, "contextHashes": ["ctxv2"]}
})
assert st == 200, (st, sb_v2)
st, _, ex = api_json(NODE_BASE, f"/api/toolbox/{sb_v2['id']}/process/execute", "POST", {
    "command": "cat /app/artifact.txt && test ! -e /builder-only.txt"
})
assert st == 200 and ex["exitCode"] == 0 and ex["result"] == "hello-v2-changed\nfrom-add-v2\n", ex
api_json(NODE_BASE, f"/api/sandbox/{sb_v2['id']}", "DELETE")

# Failing step reporting + cancellation cleanup on async 0.x build.
st, _, fail_sb = api_json(
    NODE_BASE, "/api/sandbox", "POST",
    {"buildInfo": {"dockerfileContent": "FROM base\nRUN echo boom_step && exit 7\n"}},
    extra_headers={"X-Daytona-SDK-Version": "0.190.0"},
)
assert st == 200 and fail_sb["state"] == "pending_build"
_, _, fail_logs = http_req(f"{NODE_BASE}/api/sandbox/{fail_sb['id']}/build-logs", "GET", timeout=60)
for _ in range(40):
    st, _, desc = api_json(NODE_BASE, f"/api/sandbox/{fail_sb['id']}")
    if desc["state"] == "build_failed":
        assert "exited 7" in desc.get("errorReason", ""), desc
        assert b"boom_step" in fail_logs, fail_logs
        break
    time.sleep(0.2)
else:
    raise AssertionError("failing build never reported build_failed")

st, _, cancel_sb = api_json(
    NODE_BASE, "/api/sandbox", "POST",
    {"buildInfo": {"dockerfileContent": "FROM base\nRUN sleep 30\n"}},
    extra_headers={"X-Daytona-SDK-Version": "0.190.0"},
)
assert st == 200 and cancel_sb["state"] == "pending_build"
time.sleep(0.4)
st, _, destroyed = api_json(NODE_BASE, f"/api/sandbox/{cancel_sb['id']}", "DELETE")
assert st == 200 and destroyed["state"] == "destroyed", (st, destroyed)
time.sleep(0.6)
st, _, _ = api_json(NODE_BASE, f"/api/sandbox/{cancel_sb['id']}")
assert st == 404, f"canceled build should not publish sandbox, got {st}"

print("[2/6] Standalone node: 2.x contexts (pending+PUT and direct gzip POST) + multi-stage image")
v2_tar_gz = make_tar([("file", "msg.txt", b"v2-payload\n")], compress=True)
v2_sha = hashlib.sha256(v2_tar_gz).hexdigest()
st, _, pending_ctx = api_json(NODE_BASE, "/api/v2/contexts", "POST", {"expected_sha256": v2_sha})
assert st == 201 and pending_ctx["status"] == "pending", (st, pending_ctx)
ctx_id = pending_ctx["id"]
# Registering image before upload completes -> 404.
st, _, _ = api_json(NODE_BASE, "/api/v2/images", "POST", {"dockerfile": "FROM base\nCOPY msg.txt /msg.txt\n", "context_upload_id": ctx_id})
assert st == 404, f"expected 404 for pending context, got {st}"
# Wrong bytes against pinned expected_sha256 -> 422.
st, _, _ = http_req(pending_ctx["upload_url"], "PUT", make_tar([("file", "msg.txt", b"wrong\n")]))
assert st == 422, f"expected 422 for pinned digest mismatch, got {st}"
# Valid gzipped upload -> 200 ready.
st, _, raw = http_req(pending_ctx["upload_url"], "PUT", v2_tar_gz)
assert st == 200 and json.loads(raw)["status"] == "ready", (st, raw)
st, _, got_ctx = api_json(NODE_BASE, f"/api/v2/contexts/{ctx_id}")
assert st == 200 and got_ctx["status"] == "ready", (st, got_ctx)

v2_df = (
    "FROM base AS stage1\n"
    "COPY msg.txt /tmp/in.txt\n"
    "RUN echo builder-secret > /secret && cp /tmp/in.txt /tmp/final.txt\n"
    "FROM base\n"
    "COPY --from=stage1 /tmp/final.txt /opt/final.txt\n"
)
st, _, img = api_json(NODE_BASE, "/api/v2/images", "POST", {"dockerfile": v2_df, "context_upload_id": ctx_id})
assert st == 200 and img["id"].startswith("img_"), (st, img)
st, _, sb2x = api_json(NODE_BASE, "/api/v2/sandboxes", "POST", {"image": img["id"]})
assert st == 200, (st, sb2x)
st, _, ex2x = api_json(NODE_BASE, f"/api/v2/toolbox/{sb2x['id']}/processes?waitMs=10000&logs=text", "POST", {
    "kind": "exec",
    "shellCommand": "cat /opt/final.txt && test ! -e /secret && echo V2_OK",
})
def v2_logs_text(ex):
    return "".join(f.get("data", "") for f in ex.get("logs", {}).get("frames", []))

assert st == 200 and ex2x["exitCode"] == 0 and "v2-payload\nV2_OK" in v2_logs_text(ex2x), (st, ex2x)
api_json(NODE_BASE, f"/api/v2/sandboxes/{sb2x['id']}", "DELETE")
st, _, _ = api_json(NODE_BASE, f"/api/v2/contexts/{ctx_id}", "DELETE")
assert st == 204, st
st, _, _ = api_json(NODE_BASE, f"/api/v2/contexts/{ctx_id}")
assert st == 404, st

print("[3/6] Control plane (two teams): 0.x push-access + multi-stage + cross-team isolation")
st, _, push_a = api_json(CP_BASE, "/api/object-storage/push-access", token=key_alpha)
assert st == 200 and push_a["organizationId"] == "team-alpha", (st, push_a)
s3_a = f"{push_a['storageUrl']}/{push_a['bucket']}/{push_a['organizationId']}"
hdr_a = {"x-amz-security-token": push_a["sessionToken"]}
# Team A's token cannot upload to Team B's org -> 403.
st, _, _ = http_req(f"{push_a['storageUrl']}/{push_a['bucket']}/team-beta/c1/context.tar", "PUT", good_tar_v1, hdr_a)
assert st == 403, f"cross-org S3 upload must be 403, got {st}"
st, _, _ = http_req(f"{s3_a}/c1/context.tar", "PUT", good_tar_v1, hdr_a)
assert st == 200, st
# Team B cannot reference Team A's 0.x context hash -> 404.
st, _, _ = api_json(CP_BASE, "/api/sandbox", "POST", {
    "buildInfo": {"dockerfileContent": dockerfile, "contextHashes": ["c1"]}
}, token=key_beta)
assert st == 404, f"cross-team 0.x context must be 404, got {st}"
# Team A builds multi-stage sandbox through control plane.
st, _, sb_a = api_json(CP_BASE, "/api/sandbox", "POST", {
    "buildInfo": {"dockerfileContent": dockerfile, "contextHashes": ["c1"]}
}, token=key_alpha)
assert st == 200, (st, sb_a)
st, _, ex_a = api_json(CP_BASE, f"/api/toolbox/{sb_a['id']}/process/execute", "POST", {
    "command": "cat /app/artifact.txt && test ! -e /builder-only.txt && echo CP0X_OK"
}, token=key_alpha)
assert st == 200 and ex_a["exitCode"] == 0 and ex_a["result"] == "hello-v1\nfrom-add\nCP0X_OK\n", ex_a
# Team B cannot see or use Team A's sandbox or built template.
st, _, _ = api_json(CP_BASE, f"/api/sandbox/{sb_a['id']}", token=key_beta)
assert st == 404, st
api_json(CP_BASE, f"/api/sandbox/{sb_a['id']}", "DELETE", token=key_alpha)

print("[4/6] Control plane (two teams): 2.x direct context upload + multi-stage + cross-team denial")
st, _, raw = http_req(
    f"{CP_BASE}/api/v2/contexts",
    "POST",
    v2_tar_gz,
    {"Authorization": f"Bearer {key_alpha}", "Content-Type": "application/gzip", "x-content-sha256": v2_sha},
)
assert st == 201, (st, raw)
cp_ctx_id = json.loads(raw)["id"]
# Team B gets 404 on Team A's context & image.
st, _, _ = api_json(CP_BASE, f"/api/v2/contexts/{cp_ctx_id}", token=key_beta)
assert st == 404, st
st, _, _ = api_json(CP_BASE, "/api/v2/images", "POST", {"dockerfile": v2_df, "context_upload_id": cp_ctx_id}, token=key_beta)
assert st == 404, st
st, _, img_a = api_json(CP_BASE, "/api/v2/images", "POST", {"dockerfile": v2_df, "context_upload_id": cp_ctx_id}, token=key_alpha)
assert st == 200 and img_a["id"].startswith("img_"), (st, img_a)
st, _, _ = api_json(CP_BASE, f"/api/v2/images/{img_a['id']}", token=key_beta)
assert st == 404, st
st, _, sb2_a = api_json(CP_BASE, "/api/v2/sandboxes", "POST", {"image": img_a["id"]}, token=key_alpha)
assert st == 200, (st, sb2_a)
st, _, ex2_a = api_json(CP_BASE, f"/api/v2/toolbox/{sb2_a['id']}/processes?waitMs=10000&logs=text", "POST", {
    "kind": "exec",
    "shellCommand": "cat /opt/final.txt && test ! -e /secret && echo CP2X_OK",
}, token=key_alpha)
assert st == 200 and ex2_a["exitCode"] == 0 and "v2-payload\nCP2X_OK" in v2_logs_text(ex2_a), (st, ex2_a)
api_json(CP_BASE, f"/api/v2/sandboxes/{sb2_a['id']}", "DELETE", token=key_alpha)

print("[5/6] Control plane (two teams): Interpreter & PTY WebSockets (reconnect, timeout, cross-team denial, cleanup)")
st, _, ws_sb = api_json(CP_BASE, "/api/sandbox", "POST", {"snapshot": "base"}, token=key_alpha)
assert st == 200, (st, ws_sb)
ws_id = ws_sb["id"]

# Interpreter context + WS execute + persistent state.
st, _, ctx_obj = api_json(CP_BASE, f"/api/toolbox/{ws_id}/process/interpreter/context", "POST", {"cwd": "/tmp"}, token=key_alpha)
assert st == 200, (st, ctx_obj)
interp_id = ctx_obj["id"]

def ws_interp(code, token, timeout_sec=None):
    ws = MiniWS(f"ws://127.0.0.1:{cp_port}/api/toolbox/{ws_id}/process/interpreter/execute",
                headers={"Authorization": f"Bearer {token}"})
    if ws.status != 101:
        st_code = ws.status
        ws.close()
        return st_code, [], None
    payload = {"code": code, "contextId": interp_id}
    if timeout_sec is not None:
        payload["timeout"] = timeout_sec
    ws.send(json.dumps(payload))
    frames = []
    close_code = None
    while True:
        ev = ws.recv()
        if ev[0] == "close":
            close_code = ev[1]
            break
        elif ev[0] == "text":
            frames.append(json.loads(ev[1]))
    ws.close()
    return 101, frames, close_code

st, frames, code = ws_interp("val = 41\nprint('set')", key_alpha)
assert st == 101 and code == 1000 and any("set" in f.get("text", "") for f in frames), (st, frames, code)
st, frames, code = ws_interp("print(val + 1)", key_alpha)
assert st == 101 and code == 1000 and any("42" in f.get("text", "") for f in frames), (st, frames, code)
# Interpreter timeout -> WebSocket close code 4008.
st, frames, code = ws_interp("import time\ntime.sleep(5)", key_alpha, timeout_sec=1)
assert st == 101 and code == 4008, (st, frames, code)
# Cross-team interpreter denial -> HTTP 404 on upgrade.
st, _, _ = ws_interp("print('hack')", key_beta)
assert st == 404, f"cross-team interpreter WS must be 404, got {st}"

# PTY create + WS connect + disconnect + RECONNECT + cross-team denial.
st, _, pty = api_json(CP_BASE, f"/api/toolbox/{ws_id}/process/pty", "POST", {"id": "p1", "rows": 24, "cols": 80}, token=key_alpha)
assert st in (200, 201), (st, pty)
# Cross-team PTY WS denial -> 404.
bad_pty = MiniWS(f"ws://127.0.0.1:{cp_port}/api/toolbox/{ws_id}/process/pty/p1/connect",
                 headers={"Authorization": f"Bearer {key_beta}"})
assert bad_pty.status == 404, f"cross-team PTY WS must be 404, got {bad_pty.status}"
bad_pty.close()

def pty_exchange(command, expect):
    ws = MiniWS(f"ws://127.0.0.1:{cp_port}/api/toolbox/{ws_id}/process/pty/p1/connect",
                headers={"Authorization": f"Bearer {key_alpha}"})
    assert ws.status == 101, ws.status
    ev = ws.recv()
    assert ev[0] == "text" and json.loads(ev[1]).get("status") == "connected", ev
    ws.send(command.encode(), binary=True)
    buf = b""
    deadline = time.time() + 8
    while expect.encode() not in buf and time.time() < deadline:
        ev = ws.recv()
        if ev[0] == "binary":
            buf += ev[1]
        elif ev[0] == "close":
            break
    ws.close()
    assert expect.encode() in buf, f"expected {expect!r} in PTY output {buf!r}"

pty_exchange("export PTY_MARKER=survived_reconnect\necho FIRST_OK\n", "FIRST_OK")
# Disconnect happened; reconnect to the same PTY and verify shell state persisted!
pty_exchange("echo SECOND_$PTY_MARKER\n", "SECOND_survived_reconnect")

print("[6/6] Control plane: process-pause behavior (files kept, processes gone) & delete cleanup")
st, _, ex = api_json(CP_BASE, f"/api/toolbox/{ws_id}/process/execute", "POST", {
    "command": "echo persisted_across_pause > /tmp/persist.txt && (sleep 300 >/dev/null 2>&1 </dev/null &) && sleep 0.2 && echo $!"
}, token=key_alpha)
assert st == 200 and ex["exitCode"] == 0, ex
st, _, stopped = api_json(CP_BASE, f"/api/sandbox/{ws_id}/stop", "POST", token=key_alpha)
assert st == 200 and stopped["state"] == "stopped", (st, stopped)
st, _, started = api_json(CP_BASE, f"/api/sandbox/{ws_id}/start", "POST", token=key_alpha)
assert st == 200 and started["state"] == "started", (st, started)
st, _, ex = api_json(CP_BASE, f"/api/toolbox/{ws_id}/process/execute", "POST", {
    "command": "cat /tmp/persist.txt && if ps | grep '[s]leep 300'; then echo STILL_RUNNING; else echo PROC_GONE; fi"
}, token=key_alpha)
assert st == 200 and ex["exitCode"] == 0 and ex["result"] == "persisted_across_pause\nPROC_GONE\n", ex

# Delete sandbox and confirm cleanup on both interpreter and PTY WebSockets.
st, _, _ = api_json(CP_BASE, f"/api/sandbox/{ws_id}", "DELETE", token=key_alpha)
assert st == 200, st
st, _, _ = ws_interp("print(1)", key_alpha)
assert st == 404, f"deleted sandbox interpreter WS must be 404, got {st}"
gone_pty = MiniWS(f"ws://127.0.0.1:{cp_port}/api/toolbox/{ws_id}/process/pty/p1/connect",
                  headers={"Authorization": f"Bearer {key_alpha}"})
assert gone_pty.status == 404, f"deleted sandbox PTY WS must be 404, got {gone_pty.status}"
gone_pty.close()

print("ALL GAP 1C & GAP 1A CONTROL-PLANE CHECKS PASSED!")
PY
