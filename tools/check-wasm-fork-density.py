#!/usr/bin/env python3
"""How many wasm sandboxes one node holds when they are forks of one.

Starts hv2-sandboxd --backend wasm, creates one sandbox, gives it some state
(a 16 MiB file in its root, which is in its memory, and a running program),
forks it N times, and checks every fork answers with that state. Then it
measures each machine's proportional set size (Pss: its private pages plus
its share of pages it shares), which is what the node pays per sandbox, and
compares a fork with a sandbox that booted.

Linux only (it reads /proc). Needs no root and no KVM.

    tools/check-wasm-fork-density.py HV2_SANDBOXD IU KERNEL AGENT [N] [MEMORY_MB]

HV2_SANDBOXD is the hv2-sandboxd binary, IU IronUnkernel's iu, KERNEL
unkernel.wasm and AGENT hv2-guest-agentd built for aarch64 Linux. N is the
number of forks (default 50, at most 100: one fork request); MEMORY_MB each
machine's memory (default 256). Exits non-zero if any check fails.
"""

import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

FAILURES = []


def check(what, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + what + (f": {detail}" if detail and not ok else ""))
    if not ok:
        FAILURES.append(what)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def call(base, method, path, body=None, timeout=120):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(base + path, data=data, method=method)
    if data is not None:
        request.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            text = response.read().decode()
            return response.status, (json.loads(text) if text else None)
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def exec_in(base, sandbox, cmd):
    status, out = call(base, "POST", f"/sandboxes/{sandbox}/exec", {"cmd": cmd})
    if status != 200 or not isinstance(out, dict):
        return None
    return out


def machines():
    """Every iu process: {sandbox ID: pid}, by the vsock socket in its run directory."""
    found = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            with open(f"/proc/{entry}/cmdline", "rb") as f:
                argv = f.read().split(b"\0")
        except OSError:
            continue
        if len(argv) < 2 or os.path.basename(argv[0]) != b"iu" or argv[1] != b"run":
            continue
        for i, arg in enumerate(argv[:-1]):
            if arg == b"--vsock":
                found[os.path.basename(os.path.dirname(argv[i + 1])).decode()] = int(entry)
    return found


def memory_kib(pid):
    """(Pss, Rss) in KiB."""
    fields = {}
    try:
        with open(f"/proc/{pid}/smaps_rollup") as f:
            for line in f:
                parts = line.split()
                if len(parts) >= 2 and parts[0] in ("Pss:", "Rss:"):
                    fields[parts[0]] = int(parts[1])
    except OSError:
        return None
    return fields.get("Pss:"), fields.get("Rss:")


def main():
    if len(sys.argv) < 5:
        print(__doc__)
        return 2
    sandboxd, iu, kernel, agent = sys.argv[1:5]
    count = int(sys.argv[5]) if len(sys.argv) > 5 else 50
    memory_mb = int(sys.argv[6]) if len(sys.argv) > 6 else 256
    if not 1 <= count <= 100:
        print("N is between 1 and 100")
        return 2

    scratch = tempfile.mkdtemp(prefix="hv2-wasm-density-")
    port = free_port()
    base = f"http://127.0.0.1:{port}"
    log = open(os.path.join(scratch, "daemon.log"), "w")
    daemon = subprocess.Popen(
        [
            sandboxd, "--backend", "wasm", "--wasm-iu", iu, "--wasm-kernel", kernel,
            "--guest-agent", agent, "--process-dir", os.path.join(scratch, "wasm"),
            "--port", str(port), "--proxy-port", str(free_port()),
            "--capacity", str(count + 4),
        ],
        stdout=log, stderr=subprocess.STDOUT,
        env={k: v for k, v in os.environ.items()
             if k not in ("HV2_KERNEL", "HV2_INITRD", "HV2_CLUSTER_TOKEN")},
    )
    try:
        deadline = time.time() + 60
        while True:
            if daemon.poll() is not None:
                print(open(os.path.join(scratch, "daemon.log")).read())
                check("hv2-sandboxd starts", False, f"exited {daemon.returncode}")
                return 1
            try:
                if call(base, "GET", "/sandboxes", timeout=2)[0] == 200:
                    break
            except OSError:
                pass
            if time.time() > deadline:
                check("hv2-sandboxd starts", False, "not listening within 60 s")
                return 1
            time.sleep(0.1)

        def create():
            t = time.time()
            status, out = call(base, "POST", "/sandboxes",
                               {"templateID": "base", "timeout": 1800, "memoryMB": memory_mb})
            ok = status == 201 and isinstance(out, dict)
            return (out["sandboxID"] if ok else None), time.time() - t, (status, out)

        source, booted_in, answer = create()
        check("a source sandbox boots", source is not None, str(answer))
        if source is None:
            return 1
        state = exec_in(base, source,
                        "head -c 16777216 /dev/urandom > /root/state.bin && "
                        "md5sum /root/state.bin | cut -d' ' -f1 > /root/state.md5; "
                        "setsid sh -c 'i=0; while :; do i=$((i+1)); echo $i > /root/count; "
                        "sleep 1; done' </dev/null >/dev/null 2>&1 & echo $! > /root/pid; "
                        "cat /root/state.md5")
        digest = (state or {}).get("stdout", "").strip()
        check("the source has a 16 MiB file and a running program",
              state is not None and state.get("exit_code") == 0 and len(digest) == 32, str(state))

        time.sleep(2)
        source_before = memory_kib(machines().get(source, -1))

        t = time.time()
        status, forks = call(base, "POST", f"/sandboxes/{source}/fork",
                             {"count": count, "timeout": 1800}, timeout=600)
        fork_ids = [f["sandbox"]["sandboxID"] for f in (forks if isinstance(forks, list) else [])
                    if isinstance(f, dict) and "sandbox" in f]
        forked_in = time.time() - t
        errors = [f["error"] for f in (forks if isinstance(forks, list) else [])
                  if isinstance(f, dict) and "error" in f]
        check(f"{count} forks are made", len(fork_ids) == count,
              f"{len(fork_ids)} made; errors {errors[:3]}")

        t = time.time()
        answered = 0
        for fork in fork_ids:
            out = exec_in(base, fork,
                          "cat /root/state.md5; md5sum /root/state.bin | cut -d' ' -f1; "
                          "kill -0 $(cat /root/pid) && echo alive")
            lines = (out or {}).get("stdout", "").split()
            if lines == [digest, digest, "alive"]:
                answered += 1
        checked_in = time.time() - t
        check("every fork has the source's file, whole, and its running program",
              answered == len(fork_ids), f"{answered} of {len(fork_ids)}")

        # A sandbox that booted, for comparison, given the same state.
        fresh, _, answer = create()
        check("a second sandbox boots", fresh is not None, str(answer))
        if fresh:
            exec_in(base, fresh, "head -c 16777216 /dev/urandom > /root/state.bin")
        time.sleep(2)  # let every machine settle after its last request

        running = machines()
        measured = {sid: memory_kib(pid) for sid, pid in running.items()}
        fork_pss = [measured[f][0] for f in fork_ids if measured.get(f)]
        fork_rss = [measured[f][1] for f in fork_ids if measured.get(f)]
        check("every fork's machine is found", len(fork_pss) == len(fork_ids),
              f"{len(fork_pss)} of {len(fork_ids)}")
        source_pss = (measured.get(source) or (None,))[0]
        fresh_pss = (measured.get(fresh) or (None,))[0] if fresh else None

        mib = lambda kib: f"{kib / 1024:.1f} MiB"
        print()
        print(f"machines: {memory_mb} MiB each; {count} forks of one source")
        print(f"source booted in {booted_in:.2f} s")
        print(f"{count} forks made in {forked_in:.2f} s "
              f"({forked_in / max(count, 1) * 1000:.0f} ms each, one request)")
        print(f"every fork checked (file hash, running program) in {checked_in:.2f} s")
        if fork_pss:
            print(f"fork Pss: mean {mib(sum(fork_pss) / len(fork_pss))}, "
                  f"min {mib(min(fork_pss))}, max {mib(max(fork_pss))}; "
                  f"all {len(fork_pss)} together {mib(sum(fork_pss))}")
            print(f"fork Rss: mean {mib(sum(fork_rss) / len(fork_rss))}")
        if source_before:
            print(f"source Pss before the fork: {mib(source_before[0])}")
        if source_pss:
            print(f"source Pss after: {mib(source_pss)}")
        if fresh_pss:
            print(f"a booted sandbox with the same 16 MiB file: Pss {mib(fresh_pss)}")
            if fork_pss:
                print(f"a fork costs {sum(fork_pss) / len(fork_pss) / fresh_pss:.0%} "
                      f"of a booted sandbox")

        for sandbox in fork_ids + [source] + ([fresh] if fresh else []):
            call(base, "DELETE", f"/sandboxes/{sandbox}")
        time.sleep(1)
        ours = set(fork_ids + [source] + ([fresh] if fresh else []))
        left = ours & set(machines())
        check("deleting them ends every machine", not left, f"{len(left)} still running")
    finally:
        daemon.send_signal(signal.SIGTERM)
        try:
            daemon.wait(timeout=30)
        except subprocess.TimeoutExpired:
            daemon.kill()
            daemon.wait()
        log.close()
        shutil.rmtree(scratch, ignore_errors=True)
    print("RESULT", "ok" if not FAILURES else f"{len(FAILURES)} failed")
    return 0 if not FAILURES else 1


if __name__ == "__main__":
    sys.exit(main())
