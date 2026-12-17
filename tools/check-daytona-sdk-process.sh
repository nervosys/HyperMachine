#!/usr/bin/env bash
# Run the upstream synchronous Daytona tests on a disposable rootless node.
# Arguments: binary directory, upstream tests directory, Hello-World mirror [pytest args...].
set -euo pipefail
if [[ $# -lt 3 || $EUID == 0 ]]; then
    echo "Run as a non-root user: $0 BIN_DIR TESTS_DIR HELLO_GIT [PYTEST_ARGS...]" >&2
    exit 2
fi
bin=$(realpath "$1")
tests=$(realpath "$2")
mirror=$(realpath "$3")
shift 3
agent=${HV2_GUEST_AGENTD:-}
if [[ -z $agent ]]; then
    if [[ -x "$bin/../x86_64-unknown-linux-musl/release/hv2-guest-agentd" ]]; then
        agent=$(realpath "$bin/../x86_64-unknown-linux-musl/release/hv2-guest-agentd")
    elif [[ -x "$bin/../x86_64-unknown-linux-musl/debug/hv2-guest-agentd" ]]; then
        agent=$(realpath "$bin/../x86_64-unknown-linux-musl/debug/hv2-guest-agentd")
    else
        agent="$bin/hv2-guest-agentd"
    fi
fi
python -c 'from importlib.metadata import version; assert version("daytona") == "0.190.0"'
if curl --noproxy '*' -s -o /dev/null http://127.0.0.1:3980/; then
    echo "Port 3980 already in use" >&2
    exit 1
fi
work=$(mktemp -d)
node=
cleanup() {
    local status=$?
    if [[ -n $node ]]; then
        kill "$node" 2>/dev/null || true
        wait "$node" || true
    fi
    if ((status != 0)) && [[ -f "$work/node.log" ]]; then
        tail -n 80 "$work/node.log" >&2 || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
cd "$work"
mkdir -p image/{etc,root,tmp,home,usr/bin,usr/sbin,usr/lib,usr/lib64,usr/share,proc,sys,dev,run} process
for dir in bin sbin lib lib64; do
    ln -s "usr/$dir" "image/$dir"
done
# Populate a self-contained base rootfs so pulled/built OCI images keep their own /usr.
/usr/bin/python3 - "$work/image" <<'PY'
import os
import shutil
import subprocess
import sys

root = sys.argv[1]
bins = [
    "/bin/sh", "/bin/bash", "/usr/bin/python3", "/usr/bin/git",
    "/usr/bin/env", "/usr/bin/id", "/usr/bin/find", "/usr/bin/grep",
    "/usr/bin/sed", "/usr/bin/awk", "/usr/bin/tar", "/usr/bin/gzip",
    "/usr/bin/cat", "/usr/bin/chmod", "/usr/bin/cp", "/usr/bin/cut",
    "/usr/bin/dirname", "/usr/bin/basename", "/usr/bin/echo", "/usr/bin/false",
    "/usr/bin/head", "/usr/bin/ln", "/usr/bin/ls", "/usr/bin/mkdir",
    "/usr/bin/mktemp", "/usr/bin/mv", "/usr/bin/printf", "/usr/bin/pwd",
    "/usr/bin/rm", "/usr/bin/sleep", "/usr/bin/sort", "/usr/bin/stat",
    "/usr/bin/tail", "/usr/bin/tee", "/usr/bin/test", "/usr/bin/[",
    "/usr/bin/touch", "/usr/bin/tr", "/usr/bin/true", "/usr/bin/uname",
    "/usr/bin/wc", "/usr/bin/xargs", "/usr/bin/dd", "/usr/bin/kill",
    "/usr/bin/ps", "/usr/bin/stty", "/usr/bin/which", "/usr/bin/diff",
]

copied = set()

def dest_for(path: str) -> str:
    rel = path.lstrip("/")
    if rel.startswith(("bin/", "sbin/", "lib/", "lib64/")):
        rel = "usr/" + rel
    return os.path.join(root, rel)

def copy_one(path: str) -> None:
    if not path or path in copied or not os.path.lexists(path):
        return
    copied.add(path)
    dst = dest_for(path)
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if os.path.islink(path):
        target = os.readlink(path)
        if not os.path.lexists(dst):
            os.symlink(target, dst)
        resolved = target if os.path.isabs(target) else os.path.normpath(os.path.join(os.path.dirname(path), target))
        copy_one(resolved)
    elif os.path.isfile(path):
        if not os.path.lexists(dst):
            shutil.copy2(path, dst)

def add_ldd(paths):
    if not paths:
        return
    out = subprocess.run(["ldd", *paths], capture_output=True, text=True, check=False).stdout
    for line in out.splitlines():
        for tok in line.split():
            if tok.startswith("/") and os.path.lexists(tok):
                copy_one(tok)

elfs = []
for b in bins:
    real = shutil.which(os.path.basename(b)) or b
    if os.path.lexists(b):
        copy_one(b)
    if os.path.lexists(real):
        copy_one(real)
        elfs.append(os.path.realpath(real))

for tree in ["/usr/lib/python3", "/usr/lib/git-core", "/usr/share/git-core"]:
    if os.path.isdir(tree):
        dst = dest_for(tree)
        if not os.path.exists(dst):
            shutil.copytree(tree, dst, symlinks=True, ignore_dangling_symlinks=True)

py_ver = f"/usr/lib/python{sys.version_info.major}.{sys.version_info.minor}"
if os.path.isdir(py_ver):
    dst = dest_for(py_ver)
    if not os.path.exists(dst):
        shutil.copytree(py_ver, dst, symlinks=True, ignore_dangling_symlinks=True)
    dyn = os.path.join(py_ver, "lib-dynload")
    if os.path.isdir(dyn):
        for fn in os.listdir(dyn):
            if fn.endswith(".so"):
                elfs.append(os.path.join(dyn, fn))

if os.path.isdir("/usr/lib/git-core"):
    for fn in ("git", "git-http-fetch", "git-remote-http"):
        p = os.path.join("/usr/lib/git-core", fn)
        if os.path.isfile(p):
            elfs.append(p)

add_ldd(sorted(set(elfs)))
for ld in ("/lib64/ld-linux-x86-64.so.2", "/usr/lib64/ld-linux-x86-64.so.2"):
    if os.path.lexists(ld):
        copy_one(ld)
PY
ln -sf python3 image/usr/bin/python
echo image > image/etc/hostname
echo root:x:0:0:root:/root:/bin/bash > image/etc/passwd
echo root:x:0: > image/etc/group
# No network in runtime guests. Preserve the SDK's URL and use a read-only mirror.
git config --file image/etc/gitconfig url.file:///srv/hello.git.insteadOf \
    https://github.com/octocat/Hello-World.git
export HV2_PROCESS_BUILD_EGRESS=${HV2_PROCESS_BUILD_EGRESS:-deb.debian.org,security.debian.org,pypi.org,files.pythonhosted.org}
"$bin/hv2-sandboxd" --backend process --rootfs "$work/image" \
    --guest-agent "$agent" --process-dir "$work/process" \
    --process-bind "$mirror:/srv/hello.git" \
    --process-disk-mb 1024 --port 3980 --proxy-port 3981 >node.log 2>&1 &
node=$!
export DAYTONA_API_URL=http://127.0.0.1:3980/api DAYTONA_API_KEY=hm-test DAYTONA_TARGET=us
export NO_PROXY=127.0.0.1 no_proxy=127.0.0.1
for _ in {1..40}; do
    if curl -fs "$DAYTONA_API_URL/sandbox" >/dev/null && kill -0 "$node"; then
        test_file=${HV2_DAYTONA_TEST_FILE:-test_e2e.py}
        python -B -m pytest -p no:cacheprovider --timeout=360 -o addopts= "$tests/$test_file" "$@"
        exit 0
    fi
    kill -0 "$node" 2>/dev/null || break
    sleep 0.5
done
cat node.log >&2
exit 1
