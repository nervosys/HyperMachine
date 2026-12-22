"""Guest-side Daytona Python contexts. Each worker owns one live namespace."""

import contextlib
import datetime
import fcntl
import io
import json
import os
from pathlib import Path
import re
import signal
import socket
import sys
import traceback

ROOT = Path("/tmp/.ih-daytona/interpreters")


def execute(scope, request):
    stdout, stderr = io.StringIO(), io.StringIO()
    frames = []
    previous = {}
    try:
        raw_env = request.get("envs")
        if raw_env is None:
            env = {}
        elif isinstance(raw_env, dict):
            env = {str(k): str(v) for k, v in raw_env.items()}
        else:
            raise TypeError("envs must be a mapping")
        previous = {key: os.environ.get(key) for key in env}
        os.environ.update(env)
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            exec(compile(request["code"], "<daytona>", "exec"), scope)
    except BaseException as exc:
        frames.append(dict(type="error", name=type(exc).__name__, value=str(exc),
                           traceback=traceback.format_exc()))
    finally:
        for key, value in previous.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
    return [dict(type=kind, text=stream.getvalue())
            for kind, stream in (("stdout", stdout), ("stderr", stderr))
            if stream.tell()] + frames


def serve(listener, path):
    os.setsid()
    with open(os.devnull, "r+") as null:
        for fd in range(3):
            os.dup2(null.fileno(), fd)
    sys.path.insert(0, "")
    scope = {"__name__": "__main__"}
    info = dict(id=path.stem, cwd=os.getcwd(), language="python", active=True,
                createdAt=datetime.datetime.now(datetime.timezone.utc).isoformat())
    while True:
        conn, _ = listener.accept()
        with conn:
            try:
                conn.settimeout(10)
                op, request = json.load(conn.makefile("rb"))
                if op == "delete":
                    path.unlink(missing_ok=True)
                    conn.sendall(b"{}")
                    return
                answer = info
                if op == "execute":
                    signal.alarm(request["timeout"])
                    try:
                        answer = execute(scope, request)
                    finally:
                        signal.alarm(0)
                conn.sendall(json.dumps(answer).encode())
            except (OSError, ValueError, KeyError, TypeError):
                continue


def call(path, op, request):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(request.get("timeout", 5) + 1)
        client.connect(str(path))
        client.sendall(json.dumps([op, request]).encode())
        client.shutdown(socket.SHUT_WR)
        return json.load(client.makefile("rb"))


def dispatch(op, request):
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    if op == "list":
        contexts = []
        for path in ROOT.glob("*.sock"):
            if path.stem != "default":
                try:
                    contexts.append(call(path, "info", {}))
                except (OSError, ValueError):
                    continue
        return 200, {"contexts": contexts}
    name = request.get("contextId", "default")
    if not isinstance(name, str) or not re.fullmatch("default|[a-f0-9]{32}", name):
        return 400, "invalid interpreter context"
    if name == "default" and op == "delete":
        return 400, "cannot delete the default context"
    path = ROOT / (name + ".sock")
    # Serialize startup, including two first uses of the default context.
    with (ROOT / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if op == "create" or name == "default":
            if op == "create" and request.get("cwd"):
                os.chdir(request["cwd"])
            with socket.socket(socket.AF_UNIX) as listener:
                if path.exists():
                    try:
                        with socket.socket(socket.AF_UNIX) as probe:
                            probe.connect(str(path))
                    except ConnectionRefusedError:
                        path.unlink()
                if not path.exists():
                    listener.bind(str(path))
                    listener.listen()
                    if os.fork() == 0:
                        lock.close()
                        try:
                            serve(listener, path)
                        finally:
                            os._exit(0)
    return 200, call(path, op, request)


if __name__ == "__main__":
    try:
        with open(sys.argv[2], encoding="utf-8") as source:
            data = json.load(source)
        os.unlink(sys.argv[2])
        result = dispatch(sys.argv[1], data)
    except (FileNotFoundError, ConnectionRefusedError):
        result = 404, "interpreter context or working directory not found"
    except (TimeoutError, json.JSONDecodeError, ConnectionResetError):
        result = 408, "interpreter timed out or exited"
    print(json.dumps(result))
