# A template with the development tools in it

A sandbox boots from a template, and the template IronHypervisor ships holds
little beyond the guest agent. This is a second kind: Ubuntu 24.04 with the
tools a coding agent reaches for already installed, so a sandbox can run
`git`, `python3`, `node`, `npm`, `gcc` and `make` at once, with nothing to
install first. With the network on, `git clone`, `npm install` and `apt
install` work from inside it too.

| Tool | Version in the image checked |
|---|---|
| Ubuntu | 24.04 (noble) |
| git | 2.43.0 |
| Python | 3.12.3 |
| Node.js / npm | 18.19.1 / 9.2.0 |
| gcc / make | 13.3.0 / 4.3 |
| curl, jq, less, ps, ssh | the distribution's |

Nothing is shipped as a binary. You build it, from Ubuntu's archive, with
[`tools/guest-image/build-tools-image.sh`](../tools/guest-image/build-tools-image.sh).

## Building it

```sh
sudo tools/guest-image/build-tools-image.sh -o tools.cpio.gz \
    --busybox /path/to/static/busybox \
    --agent /path/to/static/ih2-guest-agentd
```

It needs root (for `chroot` and `mount`), `debootstrap` and `ubuntu-keyring`,
and network. It uses no Docker and no container runtime, and installs nothing
on the host. `debootstrap` makes a minimal Ubuntu root filesystem, `apt`
installs the packages into it in a chroot (`--packages` changes the list),
the documentation and `apt`'s lists are removed, and
[`build.sh`](../tools/guest-image/build.sh) packs it with the agent and init.
The result was 654 MiB of files, 576 MB unpacked and 179 MB compressed.

The image is not byte-for-byte reproducible: it is whatever the archive held
the day it was built. Record the archive date, or keep the file.

### Building it in CI

The `Tools image` workflow (`.github/workflows/tools-image.yml`) runs the same
script on a GitHub runner, checks the result holds the agent, Ubuntu 24.04 and
git, Python, Node.js, npm and gcc, and keeps `ih-tools.cpio.gz` with its
`.sha256` as a workflow artifact for 30 days. Start it from the Actions tab.
Pushing a tag named `tools-image-vX.Y.Z` also attaches both files to a release
of that name. The workflow does not boot the image, but the one it built
(run 39098263037, 187,467,551 bytes) was downloaded and [booted on KVM through
the same checks](benchmarks/2026-10-18/tools-image-ci-kvm/README.md); all five
passed. No release has been tagged, so nothing is published for anyone else.

## Using it

```sh
IH2_INITRD=tools.cpio.gz ih2-sandboxd --memory-mb 1536 ...
```

That is how the check ran it. The daemon's `--template NAME=INITRAMFS` flag
(`--template tools=tools.cpio.gz`, then `templateID: "tools"` at create) keeps
the small template beside it; **that form was not run with this image.**

For the Internet, start the node with `--network` and an egress policy that
allows it (`--egress-default allow`, or per sandbox `allowInternetAccess`).

### How much memory

**At least 1536 MiB for the guest.** A sandbox's root filesystem is in
memory, and this one is 576 MB before anything runs. The kernel caps that
filesystem at about 44% of the guest's memory (660,876 kB of 1,509,068 kB at
1536 MiB), and the guest's `init` raises the cap to 90% once it is unpacked.
At **1024 MiB the guest still boots and the unpacking stops short: `npm` was
missing, and the daemon's log says nothing about it** (the guest's own
console was not read; that the cap is the cause is inferred from the sizes).
At 1536 MiB the guest sees 1.5 GB; after the whole network check, about
530 MB was still available and the root held 916 MB of 1.36 GB. If you build
a larger image, test its smallest size the same way: a tool missing from
`PATH` is how too little memory shows. Installing more with `apt` inside a
sandbox spends the same memory.

## What was checked

On real KVM in WSL, with
[`tools/check-tools-image-kvm.py`](../tools/check-tools-image-kvm.py) (results
in [the evidence](benchmarks/2026-10-16/tools-image-kvm/README.md)):

- the guest is Ubuntu 24.04, and each tool answers `--version`;
- with no network: a Python program, a C program compiled and run, a Node.js
  test run with `node --test`, and a git repository with a commit;
- with the network: `curl` over HTTPS, `git clone` of a public repository,
  `npm install` of a package and `require` of it, `apt-get update` and
  `apt-get install tree`, and files written under `/root` and `/srv`;
- a fork carries the files and the tools;
- the create and free-memory figures above.

Three runs in a row passed. The network cases need the Internet, and
`archive.ubuntu.com`, `github.com` and the npm registry, to be up.

## systemd

`build-tools-image.sh --systemd` adds `systemd`, `systemd-sysv`, `dbus` and
`iproute2` and uses [`init-systemd`](../tools/guest-image/init-systemd) as the
guest's `/init`: it mounts what systemd needs, writes the guest agent as a unit
(`ih2-agent.service`), masks the getty units, and becomes systemd. The flag may
come before or after `--packages`. The agent being a unit is what keeps creates
fast: a template is snapshotted when the agent answers, so the snapshot holds a
system that has already booted. Needs the 1536 MiB above.

Checked on KVM with [`tools/check-systemd-sandbox-kvm.py`](../tools/check-systemd-sandbox-kvm.py)
([evidence](benchmarks/2026-10-23/systemd-sandbox-kvm/README.md)): systemd is
PID 1 and `running`, a unit starts and logs to the journal, and forks and
checkpoint restores keep it. Not checked: Docker, `/dev/kvm`, other distributions.

## Docker

`build-tools-image.sh --docker docker-X.tgz` (Docker's static binaries from
download.docker.com) adds the engine, `iptables` (legacy) and a `docker.service`,
and implies `--systemd`. It needs a kernel from `build-kernel.sh --docker`, which
appends [`docker.fragment`](../tools/guest-image/docker.fragment) to the sandbox
defconfig (memory cgroups, overlayfs, veth, bridge, user namespaces, NAT); point
the node at it with `IH2_KERNEL`. The default kernel is unchanged. Give it 2048 MiB.

Checked on KVM with [`tools/check-docker-sandbox-kvm.py`](../tools/check-docker-sandbox-kvm.py)
([evidence](benchmarks/2026-10-23/docker-sandbox-kvm/README.md)): `dockerd`
runs, a container runs from an imported image, a memory limit applies, two
containers talk over a bridge, a Dockerfile builds (from `scratch`, with a `RUN`
step) and runs, a published port answers from the guest and through the node's
port proxy, a checkpoint and a fork carry the engine and a running container, and
`hello-world` is pulled and run, a Dockerfile builds `FROM busybox:1.36` pulled
from Docker Hub, and `docker compose up` runs two services that reach each other
by name with a named volume that outlives `down`, and a checkpoint and a fork
carry that running project, and `docker compose build` builds from a context. BuildKit runs `runc` from PATH and ignores the default runtime, so the no-pivot wrapper is installed as `runc` too. `--compose BIN` installs the
`docker-compose-linux-x86_64` release binary (Compose v2.40.3, sha256 checked
against the release's checksum file) as a Docker CLI plugin.

## /dev/kvm

`build-kernel.sh --kvm` appends [`kvm.fragment`](../tools/guest-image/kvm.fragment)
(KVM for AMD and Intel), and may be combined with `--docker`. Where the host passes
nested virtualization through, the sandbox has `/dev/kvm`. Checked on KVM on an AMD
host with [`tools/check-kvm-sandbox-kvm.py`](../tools/check-kvm-sandbox-kvm.py)
([evidence](benchmarks/2026-10-23/kvm-sandbox-kvm/README.md)): a program in the
guest creates a VM and runs a vCPU to an I/O exit and HLT. With both flags the
same program also runs in a container given `--device /dev/kvm`
([evidence](benchmarks/2026-10-24/docker-kvm-sandbox-kvm/README.md), run with
`check-docker-sandbox-kvm.py --nested`). Not checked: Intel, a real guest of its
own, a checkpoint or fork with a nested VM running.

## Not checked

- **The parity table's 1,000-run loop.** The checks' Node.js test is two
  assertions. A heavier workload, V8's Web Tooling Benchmark, ran in a 4 vCPU,
  8 GiB sandbox from this image: [median 12.56 runs/s on a busy host](benchmarks/2026-10-16/node-web-tooling-kvm/README.md).
  That is a different benchmark from the table's loop.
- **Machines.** This is a sandbox template. A machine boots a distribution's
  disk image and can [install tools at first boot](MACHINES.md#agents-installed-at-first-boot);
  no machine image with tools baked in was built.
- **Docker, Chrome, VS Code, other languages and the agent programs** that
  boat lists are not in it.
- **Sizes other than the template's.** [Sized templates](SANDBOX_SIZES.md)
  rebuild a template at another size; with an image this large they are
  bounded by `--sized-template-disk-gb`, and none was built from it.
- **Any other host or kernel** than the one in the evidence.
