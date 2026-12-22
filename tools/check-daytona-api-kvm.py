#!/usr/bin/env python3
"""Daytona's API on one node, on real KVM.

Runs an owned ih2-sandboxd and drives it with raw HTTP, making the calls the
official `daytona` Python SDK makes (0.x: /api and the toolbox at
<toolboxProxyUrl>/<id>/...; 2.x: /api/v2 and /api/v2/toolbox/<id>/...), so
it needs no SDK installed. Checks:

1. 0.x create from a snapshot (a template) answers a started sandbox with
   its toolbox URL, its labels and its resources.
2. process/execute merges both streams, keeps the exit code, and takes a
   working directory and variables.
3. A session is one shell: a cd, an export and a variable outlive the
   command that made them; an async command is read back, its logs over
   the 0.x WebSocket as framed stdout and stderr.
4. Files: bulk upload, download, info, list, folder, delete, and a bulk
   download that answers a missing file with an error part.
5. Stop and start are pause and resume: the toolbox refuses a stopped
   sandbox with 409, and a session's state survives the pause.
6. 2.x: create, an exec process waited on with its logs inline, a session
   process whose commands share state, a background process waited on and
   its logs over SSE, files, search by label, and delete.
7. Errors wear each protocol's envelope, and a deleted sandbox is gone.
8. A request made for a team (the control plane's team header) never
   reaches the main API, and the toolbox reads another team's sandbox as
   absent.
9. A Dockerfile of more than FROM (ENV, WORKDIR, RUN on the base template)
   is built into a template whose sandboxes hold what the RUN made, with the
   ENV and the WORKDIR; the same Dockerfile registered as a 2.x image is the
   same template, not built again; and what needs a build context, or does
   not parse, is refused before anything is built. The daemon's
   `--guest-kit` is an empty directory: a build on a template pulls nothing.

Writes report.json and the daemon's log into --output.
"""
import argparse, base64, hashlib, json, os, socket, subprocess, tempfile, time, uuid
import urllib.error, urllib.parse, urllib.request
from pathlib import Path


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def multipart(fields):
    """fields: (name, filename or None, bytes)."""
    boundary = uuid.uuid4().hex
    body = b""
    for name, filename, data in fields:
        disposition = f'form-data; name="{name}"'
        if filename is not None:
            disposition += f'; filename="{filename}"'
        body += (f"--{boundary}\r\nContent-Disposition: {disposition}\r\n"
                 "Content-Type: application/octet-stream\r\n\r\n").encode() + data + b"\r\n"
    body += f"--{boundary}--\r\n".encode()
    return f"multipart/form-data; boundary={boundary}", body


def parse_multipart(content_type, body):
    boundary = content_type.split("boundary=", 1)[1].strip('"').encode()
    parts = []
    for chunk in body.split(b"--" + boundary)[1:]:
        if chunk.startswith(b"--"):
            break
        head, _, data = chunk.lstrip(b"\r\n").partition(b"\r\n\r\n")
        head = head.decode()
        name = head.split('name="', 1)[1].split('"', 1)[0]
        filename = None
        if "filename*=utf-8''" in head:
            filename = urllib.parse.unquote(head.split("filename*=utf-8''", 1)[1].split("\r\n", 1)[0].split(";")[0])
        elif 'filename="' in head:
            filename = head.split('filename="', 1)[1].split('"', 1)[0]
        parts.append((name, filename, data[:-2] if data.endswith(b"\r\n") else data))
    return parts


def websocket_frames(url, timeout=120, headers=None):
    """The binary frames a server sends until it closes; a minimal client."""
    parsed = urllib.parse.urlsplit(url)
    sock = socket.create_connection((parsed.hostname, parsed.port), timeout=timeout)
    key = base64.b64encode(os.urandom(16)).decode()
    path = parsed.path + ("?" + parsed.query if parsed.query else "")
    extra = "".join(f"{k}: {v}\r\n" for k, v in (headers or {}).items())
    sock.sendall((f"GET {path} HTTP/1.1\r\nHost: {parsed.netloc}\r\nUpgrade: websocket\r\n"
                  f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                  f"Sec-WebSocket-Version: 13\r\n{extra}\r\n").encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        more = sock.recv(4096)
        assert more, "closed during the handshake"
        buf += more
    head, buf = buf.split(b"\r\n\r\n", 1)
    assert head.startswith(b"HTTP/1.1 101"), head

    def take(n):
        nonlocal buf
        while len(buf) < n:
            more = sock.recv(65536)
            assert more, "closed mid-frame"
            buf += more
        out, buf = buf[:n], buf[n:]
        return out

    frames = []
    while True:
        b0, b1 = take(2)
        opcode, length = b0 & 0x0F, b1 & 0x7F
        if length == 126:
            length = int.from_bytes(take(2), "big")
        elif length == 127:
            length = int.from_bytes(take(8), "big")
        payload = take(length)
        if opcode == 8:
            sock.close()
            return frames
        if opcode in (1, 2):
            frames.append(payload)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["daemon", "kernel", "initrd", "output"]:
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    report = {"success": False,
              "purpose": "functional verification of Daytona's API (0.x and 2.x) on one node on KVM; no timing claim",
              "input_sha256": {k: digest(getattr(args, k)) for k in ["daemon", "kernel", "initrd"]},
              "cases": []}
    report["input_sha256"]["driver"] = digest(__file__)
    work = Path(tempfile.mkdtemp(prefix="ih-daytona-check-", dir="/var/tmp"))
    env = dict(os.environ, IH2_KERNEL=str(args.kernel), IH2_INITRD=str(args.initrd), RUST_LOG="info")
    api, proxy = port(), port()
    base = f"http://127.0.0.1:{api}"
    log = (args.output / "daemon.log").open("wb")
    kit = work / "kit"
    kit.mkdir()
    daemon = subprocess.Popen(
        [str(args.daemon), "--port", str(api), "--proxy-port", str(proxy),
         "--snapshot-store", str(work / "store"), "--node-id", "daytona",
         "--guest-kit", str(kit), "--memory-mb", "256", "--cpu-cores", "1", "--capacity", "6"],
        env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)

    def request(method, path, body=None, raw=None, content_type="application/json", timeout=180):
        url = path if path.startswith("http") else base + path
        data = raw if raw is not None else (None if body is None else json.dumps(body).encode())
        req = urllib.request.Request(url, method=method, data=data,
                                     headers={"content-type": content_type})
        try:
            response = urllib.request.urlopen(req, timeout=timeout)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            payload = response.read()
            kind = response.headers.get("content-type", "")
            if "json" in kind:
                return response.status, json.loads(payload) if payload else None
            return response.status, (kind, payload)

    def ok(method, path, body=None, want=200, **kw):
        status, value = request(method, path, body, **kw)
        assert status == want, (method, path, status, value)
        return value

    def case(name, action):
        row = {"name": name, "success": False}
        report["cases"].append(row)
        detail = action()
        row["success"] = True
        if detail:
            row["detail"] = detail
        print("ok:", name, flush=True)

    try:
        deadline = time.monotonic() + 180
        while True:
            assert daemon.poll() is None, "daemon exited"
            try:
                if request("GET", "/sandboxes", timeout=5)[0] == 200:
                    break
            except OSError:
                pass
            assert time.monotonic() < deadline, "daemon readiness"
            time.sleep(0.2)

        s = {}

        def create_v0():
            dto = ok("POST", "/api/sandbox", {
                "snapshot": "base", "labels": {"team": "check"}, "env": {"GREETING": "hello"},
                "autoStopInterval": 0})
            assert dto["state"] == "started", dto
            assert dto["labels"]["team"] == "check", dto
            assert dto["toolboxProxyUrl"] == f"{base}/api/toolbox", dto
            s["id"], s["tb"] = dto["id"], f"{dto['toolboxProxyUrl']}/{dto['id']}"
            got = ok("GET", f"/api/sandbox/{s['id']}")
            assert got["id"] == s["id"] and got["state"] == "started", got
            listed = ok("GET", "/api/sandbox?labels=" + urllib.parse.quote(json.dumps({"team": "check"})))
            assert [x["id"] for x in listed] == [s["id"]], listed
            none = ok("GET", "/api/sandbox?labels=" + urllib.parse.quote(json.dumps({"team": "other"})))
            assert none == [], none
            # A request made for a team: the main API refuses it, and the
            # toolbox reads another team's sandbox as absent.
            for method, path in [("GET", "/api/sandbox"), ("GET", "/api/v2/sandboxes")]:
                req = urllib.request.Request(base + path, method=method,
                                             headers={"x-ih2-sandbox-team": "red"})
                try:
                    urllib.request.urlopen(req, timeout=30)
                    raise AssertionError(f"{path} answered a team's request")
                except urllib.error.HTTPError as error:
                    assert error.code == 403, (path, error.code)
            req = urllib.request.Request(f"{s['tb']}/process/execute", method="POST",
                                         data=b'{"command":"true"}',
                                         headers={"x-ih2-sandbox-team": "red",
                                                  "content-type": "application/json"})
            try:
                urllib.request.urlopen(req, timeout=30)
                raise AssertionError("the toolbox served another team")
            except urllib.error.HTTPError as error:
                assert error.code == 404, error.code
            return {"id": s["id"], "cpu": dto.get("cpu"), "memory": dto.get("memory")}
        case("a 0.x create answers a started sandbox with its toolbox", create_v0)

        def execute():
            r = ok("POST", f"{s['tb']}/process/execute",
                   {"command": "echo out; echo err >&2; exit 3"})
            assert r["exitCode"] == 3 and "out" in r["result"] and "err" in r["result"], r
            r = ok("POST", f"{s['tb']}/process/execute",
                   {"command": 'pwd; echo "$A $GREETING"', "cwd": "/tmp", "envs": {"A": "a b"}})
            assert r["exitCode"] == 0 and r["result"].split("\n")[:2] == ["/tmp", "a b hello"], r
            return {"result": r["result"]}
        case("process/execute merges streams, keeps the exit code, takes cwd and env", execute)

        def session():
            ok("POST", f"{s['tb']}/process/session", {"sessionId": "s1"}, want=201)
            ok("POST", f"{s['tb']}/process/session", {"sessionId": "s1"}, want=409)
            r = ok("POST", f"{s['tb']}/process/session/s1/exec",
                   {"command": "mkdir -p /tmp/w && cd /tmp/w && export FOO=bar && x=1"})
            assert r["exitCode"] == 0, r
            r = ok("POST", f"{s['tb']}/process/session/s1/exec", {"command": 'pwd; echo "$FOO"'})
            assert r["exitCode"] == 0 and r["stdout"].split() == ["/tmp/w", "bar"], r
            r = ok("POST", f"{s['tb']}/process/session/s1/exec",
                   {"command": "echo one; echo two >&2; sleep 2; exit 5", "runAsync": True})
            cid = r["cmdId"]
            frames = websocket_frames(
                f"{s['tb'].replace('http://', 'ws://')}/process/session/s1/command/{cid}/logs?follow=true")
            joined = b"".join(frames)
            assert b"\x01\x01\x01one" in joined and b"\x02\x02\x02two" in joined, frames
            c = ok("GET", f"{s['tb']}/process/session/s1/command/{cid}")
            assert c["exitCode"] == 5, c
            logs = ok("GET", f"{s['tb']}/process/session/s1/command/{cid}/logs")
            assert logs["stdout"] == "one\n" and logs["stderr"] == "two\n", logs
            listed = ok("GET", f"{s['tb']}/process/session/s1")
            assert len(listed["commands"]) == 3, listed
            return {"frames": [f[:3].hex() for f in frames]}
        case("a session is one shell; an async command's logs come over the WebSocket", session)

        def files():
            ctype, body = multipart([("files[0].path", None, b"/tmp/f/a.txt"),
                                     ("files[0].file", "a.txt", b"alpha\n"),
                                     ("files[1].path", None, b"/tmp/f/b.bin"),
                                     ("files[1].file", "b.bin", bytes(range(256)))])
            ok("POST", f"{s['tb']}/files/folder?path=/tmp/f&mode=755")
            ok("POST", f"{s['tb']}/files/bulk-upload", raw=body, content_type=ctype)
            kind, data = ok("GET", f"{s['tb']}/files/download?path=/tmp/f/b.bin")
            assert data == bytes(range(256)), data[:16]
            info = ok("GET", f"{s['tb']}/files/info?path=/tmp/f/a.txt")
            assert info["size"] == 6 and not info["isDir"] and info["name"] == "a.txt", info
            names = sorted(e["name"] for e in ok("GET", f"{s['tb']}/files?path=/tmp/f"))
            assert names == ["a.txt", "b.bin"], names
            kind, data = ok("POST", f"{s['tb']}/files/bulk-download",
                            {"paths": ["/tmp/f/a.txt", "/tmp/f/missing"]})
            parts = parse_multipart(kind, data)
            assert ("file", "/tmp/f/a.txt", b"alpha\n") in parts, parts
            assert any(p[0] == "error" and p[1] == "/tmp/f/missing" for p in parts), parts
            ok("DELETE", f"{s['tb']}/files?path=/tmp/f/a.txt")
            ok("GET", f"{s['tb']}/files/info?path=/tmp/f/a.txt", want=404)
            ok("DELETE", f"{s['tb']}/files?path=/tmp/f&recursive=true")
            ok("GET", f"{s['tb']}/files/info?path=/tmp/f", want=404)
            return {"parts": [(p[0], p[1]) for p in parts]}
        case("files: upload, download, info, list, folder, delete, bulk download", files)

        def stop_start():
            dto = ok("POST", f"/api/sandbox/{s['id']}/stop")
            assert dto["state"] == "stopped", dto
            refused = ok("POST", f"{s['tb']}/process/execute", {"command": "true"}, want=409)
            assert refused["statusCode"] == 409 and "message" in refused, refused
            dto = ok("POST", f"/api/sandbox/{s['id']}/start")
            assert dto["state"] == "started", dto
            r = ok("POST", f"{s['tb']}/process/session/s1/exec", {"command": 'pwd; echo "$FOO"'})
            assert r["stdout"].split() == ["/tmp/w", "bar"], r
            return {}
        case("stop and start are pause and resume; a session outlives them", stop_start)

        v2 = {}

        def create_v2():
            dto = ok("POST", "/api/v2/sandboxes", {
                "image": "base", "name": "box", "labels": {"team": "v2"}, "memory_mib": 256})
            assert dto["status"] == "running", dto
            v2["id"] = dto["id"]
            v2["tb"] = f"/api/v2/toolbox/{dto['id']}"
            got = ok("GET", f"/api/v2/sandboxes/{v2['id']}")
            assert got["id"] == v2["id"], got
            found = ok("GET", "/api/v2/sandboxes/search?labels=" + urllib.parse.quote(json.dumps({"team": "v2"})))
            assert [x["id"] for x in found["sandboxes"]] == [v2["id"]] and found["total"] == 1, found
            return {"id": v2["id"]}
        case("a 2.x create answers a running sandbox, found by its label", create_v2)

        def processes_v2():
            p = ok("POST", f"{v2['tb']}/processes?waitMs=60000&logs=text",
                   {"kind": "exec", "shellCommand": "echo v2; echo e >&2; exit 4"})
            assert p["state"] == "terminal" and p["exitCode"] == 4, p
            channels = {f["channel"]: f["data"] for f in p["logs"]["frames"]}
            assert channels == {"stdout": "v2\n", "stderr": "e\n"}, p["logs"]
            p = ok("POST", f"{v2['tb']}/processes?waitMs=60000&logs=text",
                   {"kind": "exec", "argv": ["sh", "-c", 'echo "$1"', "-", "it's"], "cwd": "/tmp"})
            assert p["exitCode"] == 0 and p["logs"]["frames"][0]["data"] == "it's\n", p
            ses = ok("POST", f"{v2['tb']}/processes", {"kind": "session", "cwd": "/tmp", "env": {"K": "v"}})
            assert ses["kind"] == "session", ses
            ok("POST", f"{v2['tb']}/processes?waitMs=60000",
               {"kind": "exec", "shellCommand": "cd / && export Z=zz", "sessionId": ses["id"]})
            p = ok("POST", f"{v2['tb']}/processes?waitMs=60000&logs=text",
                   {"kind": "exec", "shellCommand": 'pwd; echo "$K $Z"', "sessionId": ses["id"]})
            assert p["logs"]["frames"][0]["data"].split("\n")[:2] == ["/", "v zz"], p
            bg = ok("POST", f"{v2['tb']}/processes", {"kind": "exec", "shellCommand": "sleep 2; echo late"})
            assert bg["state"] == "running", bg
            waited = ok("GET", f"{v2['tb']}/processes/{bg['id']}/wait?timeoutMs=60000")
            assert waited == {"exitCode": 0, "reason": "exited"}, waited
            kind, sse = ok("GET", f"{v2['tb']}/processes/{bg['id']}/logs?follow=true")
            assert kind.startswith("text/event-stream"), kind
            text = sse.decode()
            assert "event: log" in text and "late" in text and "event: eof" in text, text
            ok("DELETE", f"{v2['tb']}/processes/{ses['id']}")
            ok("GET", f"{v2['tb']}/processes/{ses['id']}", want=404)
            return {"session": ses["id"]}
        case("2.x processes: exec, argv, a session's shared state, wait and SSE logs", processes_v2)

        def files_v2():
            ctype, body = multipart([("file", "x.txt", b"xyz")])
            r = ok("POST", f"{v2['tb']}/files/upload?path=/tmp/x.txt", raw=body, content_type=ctype)
            assert r["size"] == 3, r
            kind, data = ok("GET", f"{v2['tb']}/files/download?path=/tmp/x.txt")
            assert data == b"xyz", data
            info = ok("GET", f"{v2['tb']}/files/info?path=/tmp/x.txt")
            assert info["permissions"].startswith("0") and info["size"] == 3, info
            listed = ok("GET", f"{v2['tb']}/files?path=/tmp")
            assert "x.txt" in [e["name"] for e in listed["items"]], listed
            err = ok("GET", f"{v2['tb']}/files/info?path=/nope", want=404)
            assert err["source"] == "hypermachine" and "code" in err, err
            return {}
        case("2.x files, and errors in 2.x's envelope", files_v2)

        def dockerfile_builds():
            dockerfile = "FROM base\nENV IH_DT=built\nWORKDIR /srv\nRUN echo made > /srv/made.txt\n"
            started = time.monotonic()
            one = ok("POST", "/api/sandbox", {"buildInfo": {"dockerfileContent": dockerfile}}, timeout=900)
            first = time.monotonic() - started
            assert one["state"] == "started", one
            tb = f"{one['toolboxProxyUrl']}/{one['id']}"
            r = ok("POST", f"{tb}/process/execute", {"command": 'cat /srv/made.txt; echo "$IH_DT"; pwd'})
            assert r["exitCode"] == 0 and r["result"].split() == ["made", "built", "/srv"], r
            # 2.x: the same Dockerfile, registered as an image, is the same template.
            image = ok("POST", "/api/v2/images", {"dockerfile": dockerfile})
            started = time.monotonic()
            two = ok("POST", "/api/v2/sandboxes", {"image": image["id"]}, timeout=900)
            second = time.monotonic() - started
            p = ok("POST", f"/api/v2/toolbox/{two['id']}/processes?waitMs=60000&logs=text",
                   {"kind": "exec", "shellCommand": "cat /srv/made.txt"})
            assert p["exitCode"] == 0 and p["logs"]["frames"][0]["data"] == "made\n", p
            builds = sum(1 for line in (args.output / "daemon.log").read_text(errors="replace").splitlines()
                         if "built by steps" in line)
            assert builds == 1, f"{builds} step builds, not 1"
            # Multi-stage Dockerfile: COPY --from transfers only requested artifact, not builder-only files.
            ms_df = (
                "FROM base AS builder\n"
                "RUN echo stage-out > /tmp/out.txt && echo secret > /tmp/builder-only.txt\n"
                "FROM base\n"
                "COPY --from=builder /tmp/out.txt /srv/stage.txt\n"
            )
            ms = ok("POST", "/api/sandbox", {"buildInfo": {"dockerfileContent": ms_df}}, timeout=900)
            assert ms["state"] == "started", ms
            ms_tb = f"{ms['toolboxProxyUrl']}/{ms['id']}"
            ms_r = ok("POST", f"{ms_tb}/process/execute",
                      {"command": "cat /srv/stage.txt; test ! -e /tmp/builder-only.txt && echo clean"})
            assert ms_r["exitCode"] == 0 and ms_r["result"].split() == ["stage-out", "clean"], ms_r
            ok("DELETE", f"/api/sandbox/{ms['id']}")
            # Refused before anything is built: missing context for local COPY, or bad instruction.
            for bad, want in [("FROM base\nCOPY . /app\n", 400), ("FROM base\nFROBNICATE x\n", 400)]:
                err = ok("POST", "/api/sandbox", {"buildInfo": {"dockerfileContent": bad}}, want=want)
                assert err["statusCode"] == want, err
            ok("POST", "/api/v2/images", {"dockerfile": "FROM base\nCOPY . /app\n"}, want=400)
            ok("DELETE", f"/api/sandbox/{one['id']}")
            ok("DELETE", f"/api/v2/sandboxes/{two['id']}")
            return {"first_create_seconds": round(first, 1), "second_create_seconds": round(second, 1)}
        case("a Dockerfile of more than FROM is built once, and used by both protocols", dockerfile_builds)

        def deleted():
            gone = ok("DELETE", f"/api/sandbox/{s['id']}")
            assert gone["state"] == "destroyed", gone
            err = ok("GET", f"/api/sandbox/{s['id']}", want=404)
            assert err["statusCode"] == 404 and "error" in err, err
            ok("DELETE", f"/api/v2/sandboxes/{v2['id']}")
            ok("GET", f"/api/v2/sandboxes/{v2['id']}", want=404)
            unsupported = ok("POST", "/api/sandbox", {"snapshot": "base", "volumes": [{"volumeId": "v"}]}, want=400)
            assert unsupported["statusCode"] == 400, unsupported
            return {}
        case("deleted sandboxes are gone; what is not supported is refused", deleted)

        report["success"] = True
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=60)
        except subprocess.TimeoutExpired:
            daemon.kill()
        log.close()
        (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print("success" if report["success"] else "FAILED", flush=True)


if __name__ == "__main__":
    main()
