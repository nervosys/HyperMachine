"""A wasm machine's network is decided by IronHypervisor's sandbox gateway.

Usage:
    python3 tools/check-wasm-gateway.py STREAM_GATEWAY IU KERNEL

STREAM_GATEWAY is ih2-net's example (cargo build -p ih2-net --example
stream_gateway), IU is IronUnkernel's iu, KERNEL an unkernel .wasm. Linux
x86-64 only (iu's stack switching); needs no KVM, no root and no Internet.

Starts a local HTTP server, the gateway on a Unix socket with the policy
"site.test, nothing else" (site.test is dialled to that server), and a wasm
machine whose eth0 is that socket. Then checks, from inside the guest:
- its init configures eth0 by the gateway's DHCP (10.0.2.15, via 10.0.2.2);
- site.test resolves through the gateway's DNS and its page comes back;
- a name the policy does not allow does not resolve;
- an address the policy refuses is reset once the request names no
  allowed host;
- a 4 MiB download and a 1 MiB upload arrive intact (TCP through the
  gateway both ways, with the checksums iu completes for the guest);
and, from the gateway's decision log once the machine is off, that each was
the gateway's decision.
"""
import hashlib
import http.server
import os
import socketserver
import subprocess
import sys
import tempfile
import threading
import time

GATEWAY, IU, KERNEL = sys.argv[1], sys.argv[2], sys.argv[3]
DIR = tempfile.mkdtemp(prefix="ih-wasm-gw-")
SOCK = f"{DIR}/net.sock"
PAGE = b"served-by-the-host-through-the-gateway\n"
failures = []


def check(name, ok, detail=""):
    print(("PASS " if ok else "FAIL ") + name + (f"  ({detail})" if detail else ""), flush=True)
    if not ok:
        failures.append(name)


BIG = hashlib.sha256(b"seed").digest() * (4 * 1024 * 1024 // 32)  # 4 MiB


class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = BIG if self.path == "/big" else PAGE
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        answer = hashlib.sha256(body).hexdigest().encode() + b"\n"
        self.send_response(200)
        self.send_header("Content-Length", str(len(answer)))
        self.end_headers()
        self.wfile.write(answer)

    def log_message(self, *args):
        pass


server = socketserver.TCPServer(("127.0.0.1", 0), Page)
threading.Thread(target=server.serve_forever, daemon=True).start()
http_addr = f"127.0.0.1:{server.server_address[1]}"

gw = subprocess.Popen([GATEWAY, SOCK, "site.test", http_addr],
                      stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
if gw.stdout.readline().strip() != "listening":
    print("RESULT FAIL (the gateway did not start)")
    sys.exit(1)


class Machine:
    def __init__(self):
        self.out = bytearray()
        self.lock = threading.Lock()
        self.seq = 100
        self.vm = subprocess.Popen([IU, "run", KERNEL, "--net", SOCK],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.STDOUT)
        threading.Thread(target=self.pump, daemon=True).start()

    def pump(self):
        while True:
            b = self.vm.stdout.read1(65536)
            if not b:
                return
            with self.lock:
                self.out.extend(b)

    def wait_for(self, text, timeout):
        deadline = time.time() + timeout
        while time.time() < deadline:
            with self.lock:
                if text.encode() in self.out:
                    return True
            if self.vm.poll() is not None:
                return False
            time.sleep(0.02)
        return False

    def run(self, cmd, timeout=60):
        self.seq += 1
        n = self.seq
        with self.lock:
            start = len(self.out)
        self.vm.stdin.write(f"{cmd}; echo RC=$? END$(({n}+0))\n".encode())
        self.vm.stdin.flush()
        self.wait_for(f"END{n}\r", timeout) or self.wait_for(f"END{n}\n", 0.1)
        with self.lock:
            return self.out[start:].decode(errors="replace")


m = Machine()
try:
    check("the guest boots to a shell", m.wait_for("~ # ", 120))
    addr = ""
    deadline = time.time() + 60
    while time.time() < deadline:
        addr = m.run("ip -4 addr show eth0")
        if "10.0.2.15/" in addr:
            break
        time.sleep(1)
    check("eth0 is configured by the gateway's DHCP", "10.0.2.15/" in addr, addr.strip()[-160:])
    route = m.run("ip route")
    check("its default route is the gateway", "default via 10.0.2.2" in route, route.strip()[-160:])

    page = m.run("wget -T 10 -qO- http://site.test/", timeout=30)
    check("the allowed name's page comes back", PAGE.decode().strip() in page, page.strip()[-200:])

    started = time.time()
    out = m.run("wget -T 30 -qO- http://site.test/big | sha256sum", timeout=120)
    took = time.time() - started
    want = hashlib.sha256(BIG).hexdigest()
    check("a 4 MiB download arrives intact", want in out,
          f"{4 / took:.1f} MiB/s including the shell round trip" if want in out else out.strip()[-200:])

    # base64: busybox wget sends a --post-file as a C string, so random bytes
    # would be cut at their first NUL before they reached the network.
    out = m.run("head -c 786432 /dev/urandom | base64 > /tmp/up && sha256sum /tmp/up "
                "&& wget -T 30 -qO- --post-file=/tmp/up http://site.test/up", timeout=120)
    sums = [w for w in out.split() if len(w) == 64 and all(c in "0123456789abcdef" for c in w)]
    check("a 1 MiB upload arrives intact", len(sums) == 2 and sums[0] == sums[1], out.strip()[-240:])

    out = m.run("wget -T 10 -qO- http://not-allowed.test/", timeout=30)
    check("a name the policy does not allow does not resolve",
          "RC=0" not in out and "bad address" in out, out.strip()[-200:])

    # The policy has a name rule, so the gateway lets the handshake finish,
    # reads the request for a name (here only the address), and resets.
    out = m.run("wget -T 10 -qO- http://93.184.216.35/", timeout=30)
    check("an address the policy refuses is reset",
          "RC=0" not in out and "reset by peer" in out.lower(), out.strip()[-200:])
finally:
    try:
        m.vm.stdin.write(b"poweroff -f\n")
        m.vm.stdin.flush()
        m.vm.wait(timeout=20)
    except Exception:
        m.vm.kill()

try:
    log, _ = gw.communicate(timeout=20)
except subprocess.TimeoutExpired:
    gw.kill()
    log, _ = gw.communicate()
print(log.strip())
lines = log.splitlines()
check("the gateway's link ended cleanly when the machine stopped",
      any(l.startswith("carried Ok(") for l in lines))
check("the gateway allowed the connection to site.test",
      any(l.startswith("decision tcp 93.184.216.34:80") and " Allow " in l for l in lines))
check("the gateway refused the name it does not allow",
      any(l.startswith("decision dns") and "not-allowed.test" in l and " Deny " in l for l in lines))
check("the gateway refused the address",
      any(l.startswith("decision tcp 93.184.216.35:80") and " Deny " in l for l in lines))
server.shutdown()
print(f"RESULT {'FAIL' if failures else 'PASS'} ({len(failures)} failed)")
sys.exit(1 if failures else 0)
