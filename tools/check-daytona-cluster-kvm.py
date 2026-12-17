#!/usr/bin/env python3
"""Daytona's API through the control plane, on one real KVM cluster.

Runs an owned Redis, one hv2-sandboxd node holding a cluster token, and the
hv2-control-plane with two team keys, red and blue, which hold only the
`sandboxes` scope. It drives the control plane over raw HTTP, making the
calls the official `daytona` SDK makes: the key goes in as
`Authorization: Bearer`, as the SDK sends it. Checks:

1. Red's 0.x create from a snapshot is placed on the node and answers a
   started sandbox whose toolbox is the control plane's.
2. Red's toolbox calls are relayed to the node: exec; a session whose state
   carries between commands; an async command whose logs come over the 0.x
   WebSocket, answered by the control plane; a file uploaded as multipart
   and read back.
3. Stop and start through the control plane pause and resume the sandbox,
   and the session outlives them.
4. 2.x through the control plane: create, an exec process waited on with its
   logs, server-sent-event logs, search by label.
5. Blue sees none of red's sandboxes: absent from its lists, and 404 on
   get, toolbox, stop and delete.
6. Red's key holds no `templates` scope: registering an image is 403, and a
   create that would have to build its image is 403 before anything is
   built.
7. A request with no key is 401; deleted sandboxes are gone from the
   Daytona API and from the cluster's store.
8. Green's key holds `templates` too: a Dockerfile of more than FROM (ENV,
   WORKDIR, RUN on the base template) is built on the node as green's own
   template, and its sandbox holds what the RUN made, with the ENV and the
   WORKDIR; the same Dockerfile registered as a 2.x image is the same
   template, not built again; red, which may not build, cannot use it
   either; a Dockerfile that needs a build context is refused at once.
   The node's `--guest-kit` is an empty directory: a build on a template
   pulls nothing.

Writes report.json and each service's log into --output.
"""
import argparse, hashlib, importlib.util, json, os, secrets, socket, subprocess, tempfile, time
import urllib.error, urllib.parse, urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("daytona_node_check", HERE / "check-daytona-api-kvm.py")
node_check = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(node_check)
multipart, websocket_frames = node_check.multipart, node_check.websocket_frames


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["daemon", "control", "kernel", "initrd", "output"]:
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--redis", type=Path, default=Path("redis-server"))
    parser.add_argument("--redis-libs", type=Path, default=None)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    report = {"success": False,
              "purpose": "functional verification of Daytona's API through the control plane on KVM; no timing claim",
              "input_sha256": {k: digest(getattr(args, k)) for k in ["daemon", "control", "kernel", "initrd"]},
              "cases": []}
    report["input_sha256"]["driver"] = digest(__file__)
    # Keys made here, never written into the repository.
    keys = {k: secrets.token_hex(16) for k in ["red", "blue", "green", "admin", "token"]}
    processes, handles = [], []
    ports = set()
    while len(ports) < 5:
        ports.add(port())
    redis_port, node_port, node_proxy, api_port, proxy_port = list(ports)
    base = f"http://127.0.0.1:{api_port}"

    def start(name, argv, environment):
        handle = (args.output / (name + ".log")).open("wb")
        handles.append(handle)
        child = subprocess.Popen(argv, env=environment, stdin=subprocess.DEVNULL, stdout=handle,
                                 stderr=subprocess.STDOUT)
        processes.append(child)
        return child

    def request(method, path, body=None, raw=None, content_type="application/json", key="red",
                bearer=True, timeout=300):
        url = path if path.startswith("http") else base + path
        data = raw if raw is not None else (None if body is None else json.dumps(body).encode())
        headers = {"content-type": content_type}
        if key is not None:
            if bearer:
                headers["authorization"] = "Bearer " + keys[key]
            else:
                headers["x-api-key"] = keys[key]
        req = urllib.request.Request(url, method=method, data=data, headers=headers)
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

    def eventually(check, seconds):
        deadline = time.monotonic() + seconds
        while True:
            try:
                return check()
            except (AssertionError, OSError) as error:
                if time.monotonic() > deadline:
                    raise AssertionError(f"not within {seconds}s: {error}") from error
                time.sleep(0.5)

    def case(name, action):
        row = {"name": name, "success": False}
        report["cases"].append(row)
        detail = action()
        row["success"] = True
        if detail:
            row["detail"] = detail
        print("ok:", name, flush=True)

    env = dict(os.environ, RUST_LOG="info")
    with tempfile.TemporaryDirectory(prefix="hm-daytona-cluster-", dir="/var/tmp") as temporary:
        directory = Path(temporary)
        try:
            # Redis refuses to start under a locale the host does not have.
            redis_env = dict(env, LC_ALL="C")
            if args.redis_libs:
                redis_env["LD_LIBRARY_PATH"] = str(args.redis_libs)
            start("redis", [str(args.redis), "--bind", "127.0.0.1", "--port", str(redis_port), "--save", "",
                            "--appendonly", "no", "--dir", str(directory)], redis_env)

            def redis_ready():
                with socket.create_connection(("127.0.0.1", redis_port), timeout=0.2):
                    pass
            eventually(redis_ready, 10)
            store = f"redis://127.0.0.1:{redis_port}"
            namespace = "daytona-" + secrets.token_hex(8)
            expiry = int(time.time()) + 3600
            policy = [{"sha256": hashlib.sha256(keys[k].encode()).hexdigest(), "expires_at": expiry,
                       "scopes": scopes, "principal_id": f"{k}-a", "team_id": k}
                      for k, scopes in [("red", ["sandboxes"]), ("blue", ["sandboxes"]),
                                        ("green", ["sandboxes", "templates"])]]
            policies = directory / "keys.json"
            kit = directory / "kit"
            kit.mkdir()
            policies.write_text(json.dumps(policy))
            start("node", [str(args.daemon), "--port", str(node_port), "--proxy-port", str(node_proxy),
                           "--memory-mb", "256", "--cpu-cores", "1", "--capacity", "6",
                           "--snapshot-store", str(directory / "snapshots"), "--guest-kit", str(kit),
                           "--cluster-store", store, "--cluster-namespace", namespace, "--node-id", "daytona-node",
                           "--advertise-api", f"http://127.0.0.1:{node_port}",
                           "--advertise-proxy", f"127.0.0.1:{node_proxy}"],
                  {**env, "HV2_KERNEL": str(args.kernel), "HV2_INITRD": str(args.initrd),
                   "HV2_CLUSTER_TOKEN": keys["token"]})
            start("control", [str(args.control), "--store", store, "--namespace", namespace,
                              "--port", str(api_port), "--proxy-port", str(proxy_port),
                              "--api-keys-file", str(policies)],
                  {**env, "HV2_API_KEY": keys["admin"], "HV2_CLUSTER_TOKEN": keys["token"]})

            def prepared():
                assert all(child.poll() is None for child in processes), "an owned service exited"
                status, templates = request("GET", "/templates", key="admin", bearer=False, timeout=10)
                assert status == 200, (status, templates)
                assert any(row.get("templateID") == "base" for row in templates), "no base template yet"
            eventually(prepared, 300)

            s = {}

            def create_v0():
                dto = ok("POST", "/api/sandbox", {"snapshot": "base", "labels": {"run": "cluster"},
                                                   "autoStopInterval": 0})
                assert dto["state"] == "started", dto
                assert dto["toolboxProxyUrl"] == f"{base}/api/toolbox", dto
                assert dto["organizationId"] == "red", dto
                s["id"], s["tb"] = dto["id"], f"{dto['toolboxProxyUrl']}/{dto['id']}"
                listed = ok("GET", "/api/sandbox")
                assert [x["id"] for x in listed] == [s["id"]], listed
                return {"id": s["id"]}
            case("red's 0.x create is placed and answers the control plane's toolbox", create_v0)

            def toolbox():
                r = ok("POST", f"{s['tb']}/process/execute", {"command": "echo hi; exit 2"})
                assert r == {"exitCode": 2, "result": "hi\n"}, r
                ok("POST", f"{s['tb']}/process/session", {"sessionId": "w"}, want=201)
                ok("POST", f"{s['tb']}/process/session/w/exec", {"command": "cd /tmp && export Q=q"})
                r = ok("POST", f"{s['tb']}/process/session/w/exec", {"command": 'pwd; echo "$Q"'})
                assert r["stdout"].split() == ["/tmp", "q"], r
                cid = ok("POST", f"{s['tb']}/process/session/w/exec",
                         {"command": "sleep 1; echo out; echo err >&2", "runAsync": True})["cmdId"]
                frames = websocket_frames(
                    f"{s['tb'].replace('http://', 'ws://')}/process/session/w/command/{cid}/logs?follow=true",
                    headers={"authorization": "Bearer " + keys["red"]})
                joined = b"".join(frames)
                assert b"\x01\x01\x01out" in joined and b"\x02\x02\x02err" in joined, frames
                payload = os.urandom(3 * 1024 * 1024)
                ctype, body = multipart([("files[0].path", None, b"/tmp/big.bin"),
                                         ("files[0].file", "big.bin", payload)])
                ok("POST", f"{s['tb']}/files/bulk-upload", raw=body, content_type=ctype)
                kind, data = ok("GET", f"{s['tb']}/files/download?path=/tmp/big.bin")
                assert data == payload, (len(data), len(payload))
                return {"upload_bytes": len(payload)}
            case("red's toolbox is relayed: exec, a session, WebSocket logs, a 3 MiB file", toolbox)

            def stop_start():
                assert ok("POST", f"/api/sandbox/{s['id']}/stop")["state"] == "stopped"
                ok("POST", f"{s['tb']}/process/execute", {"command": "true"}, want=409)
                assert ok("POST", f"/api/sandbox/{s['id']}/start")["state"] == "started"
                r = ok("POST", f"{s['tb']}/process/session/w/exec", {"command": 'pwd; echo "$Q"'})
                assert r["stdout"].split() == ["/tmp", "q"], r
                return {}
            case("stop and start through the control plane; the session outlives them", stop_start)

            v2 = {}

            def through_v2():
                dto = ok("POST", "/api/v2/sandboxes", {"image": "base", "name": "two", "labels": {"v": "2"}},
                         bearer=False)
                assert dto["status"] == "running", dto
                v2["id"] = dto["id"]
                tb = f"/api/v2/toolbox/{dto['id']}"
                p = ok("POST", f"{tb}/processes?waitMs=60000&logs=text",
                       {"kind": "exec", "shellCommand": "echo two; exit 3"})
                assert p["exitCode"] == 3 and p["logs"]["frames"][0]["data"] == "two\n", p
                bg = ok("POST", f"{tb}/processes", {"kind": "exec", "shellCommand": "sleep 1; echo late"})
                kind, sse = ok("GET", f"{tb}/processes/{bg['id']}/logs?follow=true")
                assert kind.startswith("text/event-stream") and b"late" in sse and b"event: eof" in sse, sse
                found = ok("GET", "/api/v2/sandboxes/search?labels=" + urllib.parse.quote(json.dumps({"v": "2"})))
                assert [x["id"] for x in found["sandboxes"]] == [v2["id"]], found
                return {"id": v2["id"]}
            case("2.x through the control plane: create, processes, SSE logs, search", through_v2)

            def blue_sees_nothing():
                assert ok("GET", "/api/sandbox", key="blue") == []
                assert ok("GET", "/api/v2/sandboxes", key="blue")["items"] == []
                for method, path, body in [
                    ("GET", f"/api/sandbox/{s['id']}", None),
                    ("POST", f"/api/toolbox/{s['id']}/process/execute", {"command": "id"}),
                    ("POST", f"/api/sandbox/{s['id']}/stop", None),
                    ("DELETE", f"/api/sandbox/{s['id']}", None),
                    ("GET", f"/api/v2/toolbox/{v2['id']}/files?path=/", None),
                    ("DELETE", f"/api/v2/sandboxes/{v2['id']}", None),
                ]:
                    status, value = request(method, path, body, key="blue")
                    assert status == 404, (method, path, status, value)
                # Red's still runs.
                assert ok("GET", f"/api/sandbox/{s['id']}")["state"] == "started"
                return {}
            case("blue sees none of red's sandboxes and reaches none of them", blue_sees_nothing)

            def needs_templates():
                status, value = request("POST", "/api/v2/images", {"source": {"ref": "alpine:3"}})
                assert status == 403, (status, value)
                # As the 0.x SDK sends an Image: a Dockerfile in buildInfo.
                status, value = request("POST", "/api/sandbox",
                                        {"buildInfo": {"dockerfileContent": "FROM alpine:3\n"}})
                assert status == 403 and "templates" in value["message"], (status, value)
                return {}
            case("without the templates scope, nothing is built", needs_templates)

            def green_builds():
                dockerfile = "FROM base\nENV HM_DT=built\nWORKDIR /srv\nRUN echo made > /srv/made.txt\n"
                started = time.monotonic()
                one = ok("POST", "/api/sandbox", {"buildInfo": {"dockerfileContent": dockerfile}},
                         key="green", timeout=900)
                first = time.monotonic() - started
                assert one["state"] == "started" and one["organizationId"] == "green", one
                tb = f"{one['toolboxProxyUrl']}/{one['id']}"
                r = ok("POST", f"{tb}/process/execute", {"command": 'cat /srv/made.txt; echo "$HM_DT"; pwd'},
                       key="green")
                assert r["exitCode"] == 0 and r["result"].split() == ["made", "built", "/srv"], r
                image = ok("POST", "/api/v2/images", {"dockerfile": dockerfile}, key="green")
                two = ok("POST", "/api/v2/sandboxes", {"image": image["id"]}, key="green", timeout=900)
                p = ok("POST", f"/api/v2/toolbox/{two['id']}/processes?waitMs=60000&logs=text",
                       {"kind": "exec", "shellCommand": "cat /srv/made.txt"}, key="green")
                assert p["exitCode"] == 0 and p["logs"]["frames"][0]["data"] == "made\n", p
                node_log = (args.output / "node.log").read_text(errors="replace")
                builds = sum(1 for line in node_log.splitlines() if "built by steps" in line)
                assert builds == 1, f"{builds} step builds, not 1"
                # The template is green's: red, which may not build, gets no use of it.
                status, value = request("POST", "/api/sandbox", {"buildInfo": {"dockerfileContent": dockerfile}})
                assert status == 403, (status, value)
                # Multi-stage Dockerfile through the control plane (COPY --from).
                ms_df = (
                    "FROM base AS builder\n"
                    "RUN echo stage-out > /tmp/out.txt && echo secret > /tmp/builder-only.txt\n"
                    "FROM base\n"
                    "COPY --from=builder /tmp/out.txt /srv/stage.txt\n"
                )
                ms = ok("POST", "/api/sandbox", {"buildInfo": {"dockerfileContent": ms_df}},
                        key="green", timeout=900)
                assert ms["state"] == "started", ms
                ms_tb = f"{ms['toolboxProxyUrl']}/{ms['id']}"
                ms_r = ok("POST", f"{ms_tb}/process/execute",
                          {"command": "cat /srv/stage.txt; test ! -e /tmp/builder-only.txt && echo clean"},
                          key="green")
                assert ms_r["exitCode"] == 0 and ms_r["result"].split() == ["stage-out", "clean"], ms_r
                ok("DELETE", f"/api/sandbox/{ms['id']}", key="green")
                # Missing context for local COPY is refused at once with 400.
                status, value = request("POST", "/api/sandbox",
                                        {"buildInfo": {"dockerfileContent": "FROM base\nCOPY . /app\n"}},
                                        key="green")
                assert status == 400, (status, value)
                ok("DELETE", f"/api/sandbox/{one['id']}", key="green")
                ok("DELETE", f"/api/v2/sandboxes/{two['id']}", key="green")
                return {"first_create_seconds": round(first, 1)}
            case("green builds a Dockerfile of more than FROM, once, as its own template", green_builds)

            def ends():
                status, _ = request("GET", "/api/sandbox", key=None)
                assert status == 401, status
                assert ok("DELETE", f"/api/sandbox/{s['id']}")["state"] == "destroyed"
                ok("DELETE", f"/api/v2/sandboxes/{v2['id']}")
                ok("GET", f"/api/sandbox/{s['id']}", want=404)
                ok("GET", f"/api/v2/sandboxes/{v2['id']}", want=404)
                for sandbox in [s["id"], v2["id"]]:
                    status, _ = request("GET", f"/sandboxes/{sandbox}", key="admin", bearer=False)
                    assert status == 404, (sandbox, status)
                return {}
            case("no key is 401; deleted sandboxes are gone, from the store too", ends)

            report["success"] = True
        finally:
            for child in processes:
                child.terminate()
            for child in processes:
                try:
                    child.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    child.kill()
            for handle in handles:
                handle.close()
            (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print("success" if report["success"] else "FAILED", flush=True)


if __name__ == "__main__":
    main()
