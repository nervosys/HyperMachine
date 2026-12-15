# The process backend: sandboxes with no VM, no KVM and no root

`hv2-sandboxd --backend process` serves the same E2B and Daytona APIs as the
default microVM backend. Each sandbox is a set of Linux namespaces with
`hv2-guest-agentd` as PID 1, not a VM. It is for hosts that give a user neither
`/dev/kvm` nor root, such as HPC compute nodes and many CI runners. It is a
weaker boundary than a microVM; see [The boundary](#the-boundary) before
offering it to anyone you do not trust with the host kernel.

```text
hv2-sandboxd --backend process \
    --guest-agent /path/to/hv2-guest-agentd \
    --rootfs /srv/rootfs/ubuntu            # or --template NAME=DIR, repeatable
    [--process-dir DIR]                    # images, sandboxes, sockets
    [--process-bind HOST:INSIDE ...]       # extra read-only binds
    [--process-disk-mb N]                  # each sandbox's disk
    [--process-disk-fuse auto|off]         # hold it with hv2-quotafs (auto)
    [--process-scope auto|off]             # find a delegated cgroup (auto)
```

Linux only. At startup it checks that the host enforces filesystem, process
and network isolation and `no_new_privs` for an unprivileged user (user
namespaces and overlayfs), and refuses to start otherwise. It copies the
guest agent to `<process-dir>/agent/` and runs that copy: inside a sandbox's
user namespace only the daemon's uid is mapped, so even a root daemon could
not reach an agent behind another user's closed directory (a `0750` home).

## What a sandbox is

- **Namespaces.** Its own user, mount, PID, IPC and network namespaces. In
  the user namespace the daemon's own uid appears as root, and inside uids
  and gids 1 to N are the range `/etc/subuid` and `/etc/subgid` give the
  daemon's user, where they give one (see [Users](#users)); otherwise root
  is the only user.
- **Filesystem.** The image directory, shared read-only by every sandbox
  made from it, under an overlayfs whose writable layer is the sandbox's
  `changes/` directory, entered with `pivot_root`. Each sandbox also gets a
  `/dev` of its own. `--process-bind` adds read-only host paths.
- **Images.** A template is a root filesystem directory (`--rootfs`,
  `--template`). An OCI image named at create is pulled and unpacked once
  into `images/`, and every sandbox from it shares that copy. The unpacker
  resolves links in memory, never writes through a link (including one an
  earlier layer left on disk), and strips setuid and setgid bits.
- **Lifecycle.** Pausing or stopping a sandbox ends all of its processes and
  keeps `changes/`. Resuming starts the agent again over the same
  directories: files and shell sessions come back, running processes do not.
  Deleting it removes `changes/`, `work/` and its socket directory.
- **The agent.** The daemon talks to the agent over a Unix socket in an
  owner-only run directory. The agent serves the same toolbox (exec,
  files, sessions) as in a microVM. As PID 1 it reaps orphans and
  passes stop signals on.

## What it refuses

Things that need a VM's memory or devices answer an error rather than
pretending:

| Request | Answer |
|---|---|
| `memory=true` on pause, resume or connect (keep or restore running processes) | 400 |
| Create from a VM snapshot, 9P `volumeMounts`, block `diskMount`, `autoCheckpoint` | 400 |
| Fork, standby, checkpoints, snapshots, machines, step builds | 501 |
| `--network`, `--require-template`, `--warm-pool`, `--disk-slot`, `--template-size`, `--idle-standby-after` at startup | refused, daemon does not start |

## The boundary

A process sandbox shares the host's kernel. Every system call it makes is
served by that kernel, so a kernel bug reachable from an unprivileged user
namespace is a way out of every sandbox on the host at once. A microVM puts a
guest kernel and the hypervisor in between, and gVisor (open-daytona) puts a
user-space kernel in between. Neither is in the path here.

What stands in the way:

- the namespaces above, and `pivot_root` into the overlay;
- no capabilities in the host's user namespace, and `no_new_privs`. Inside
  its own, root holds none either, except with a range of users, when it
  keeps Docker's default set (see [Users](#users));
- no network: the network namespace has loopback only, always. There is no
  egress policy to configure because there is no egress;
- a seccomp filter, on every process in the sandbox, that fails with `EPERM`
  the calls by which a process holding capabilities in a user namespace (one
  it makes needs no privilege) reaches kernel code a host user does not, and
  interfaces with a record of container escapes:
  - the mount API: `mount`, `umount2`, `pivot_root`, `fsopen`, `fsconfig`,
    `fsmount`, `move_mount`, `open_tree`;
  - namespaces: `unshare`, `setns`;
  - `io_uring_setup`, `io_uring_enter`, `io_uring_register`;
  - `bpf`, `perf_event_open`, `userfaultfd`, `fanotify_init`;
  - key rings: `add_key`, `keyctl`, `request_key`;
  - file handles: `name_to_handle_at`, `open_by_handle_at`;
  - calls the user namespace refuses anyway: `init_module`, `finit_module`,
    `delete_module`, `kexec_load`, `reboot`, `swapon`, `syslog`, `quotactl`,
    `clock_settime`.

  It also kills a process that calls under a 32-bit ABI, so 32-bit x86
  programs do not run. Programs that nest a sandbox of their own (`bwrap`,
  a browser's sandbox, a container runtime) fail as in a default Docker
  container. The daemon refuses to start on a host that cannot install the
  filter (Linux 5.5 or later). The list is `DENIED_SYSCALLS` in
  `crates/hv2-agent/src/process_guest.rs`;
- a cgroup v2 memory limit (`memory.max`, swap 0) and CPU limit (`cpu.max`,
  the sandbox's `cpuCount` cores), each only where this user has a delegated
  cgroup with that controller. See [Cgroups](#cgroups): the daemon finds one
  itself wherever systemd runs a manager for its user. Without one, both
  are measured instead and held softly (see [Cgroups](#cgroups)).

What it does not have, all of which a microVM sandbox does:

- **Only a short syscall deny list.** Everything not listed above reaches
  the host's kernel. The sandbox's root holds no capabilities (or, with a
  range of users, Docker's default set; see [Users](#users)), but a `clone`
  with namespace flags is not refused: a process can make a user and network
  namespace of its own and administer that network stack (netlink, nftables),
  long a source of kernel bugs. It cannot mount anything there.
- **Only measured CPU and memory caps without a cgroup delegated to it,**
  softer than the kernel's. The kernel's need either a systemd manager for
  the daemon's user or a cgroup handed to it some other way (a container
  runtime, a service with `Delegate=yes`).
- **A disk cap without root costs small-file speed.** Without
  `--process-disk-mb`, `changes/` grows until the host's filesystem is full.
  With it, an unprivileged daemon serves each sandbox's writable layer
  itself through FUSE, which makes creating many small files several times
  slower; see [Disk](#disk). Where FUSE cannot be mounted, or with
  `--process-disk-fuse off`, it measures instead, and a fast writer can go
  over between checks.
- **One range of users for every sandbox.** A sandbox's users beyond root
  are the same host ids in every sandbox of a daemon, and root in each is
  the daemon's own uid. The sandboxes are kept apart by namespaces, not by
  uids.

Offer it where the tenants could already run code as that user on that host,
for example one user's own jobs on an HPC allocation. For mutually untrusted
tenants, use the microVM backend.

## Users

Software that changes user needs more than one: `apt` drops to `_apt`,
services run as `nobody`, `chown` gives a file away. Where `/etc/subuid` and
`/etc/subgid` give the daemon's user a range (the arrangement rootless
podman uses; `usermod --add-subuids`), `--process-ids auto`, the default,
maps it into every sandbox: inside uids and gids 1 to N are host ids from
the start of the range, and root is still the daemon's uid. The setuid
`newuidmap` and `newgidmap` write the maps (package `uidmap`); a daemon
running as root writes them itself, from a `root` entry. At startup the
daemon makes a sandbox, has its root give a directory to uid 1 and write in
it, and removes it; the log says which way it went.

With a range, root inside keeps Docker's default capabilities, without
which the other users cannot be reached: `CHOWN`, `DAC_OVERRIDE`, `FOWNER`,
`FSETID`, `KILL`, `SETGID`, `SETUID`, `SETPCAP`, `NET_BIND_SERVICE` and
`SYS_CHROOT`. Never `SYS_ADMIN` or `NET_ADMIN`: mounts and the network stay
out of reach. Each holds only in the sandbox's user namespace, over what is
owned by ids mapped there. `setgroups` stays allowed, as `apt` needs, so a
workload can leave the daemon's supplementary groups. Without a range root
keeps none, as before.

What another user made, the daemon's uid cannot remove (a directory uid
1000 made, mode `0700`). Deleting a sandbox removes its files as root in a
user namespace with the same range, as `podman unshare` does.
`--process-ids off` keeps root alone.

## Disk

`--process-disk-mb N` caps the disk each sandbox may use, its `changes/`
directory. At startup the daemon tries each way below, best first, by doing
it once, and says in its log which one holds the cap.

**As root, the kernel holds it.** Each sandbox's `changes/` and overlayfs
`work/` live on an ext4 filesystem of its own: a sparse image of exactly N
MiB (`sandboxes/<id>/disk.ext4`), made on its first start and loop-mounted
`nosuid,nodev` at `sandboxes/<id>/disk`. A write past it fails with
`ENOSPC` inside the sandbox at once, as on a full disk, and nothing is
paused. ext4's own metadata (journal, inode tables) comes out of the N MiB:
measured, 6.6 MiB of an 8 MiB cap is usable, 230 MiB of 256 MiB, 957 MiB of
1 GiB. The layout is fixed (1 KiB blocks below 256 MiB, 4 KiB above, an
inode per 16 KiB) rather than left to the distribution's `mke2fs.conf`. A paused sandbox stays mounted; a deleted one is unmounted, then
removed. At startup the daemon makes, mounts and removes a 16 MiB image to
check it can (it needs `mkfs.ext4`, `mount` and loop devices), and says in
its log which way the cap is held.

**Otherwise, a file system served by the daemon holds it.** An unprivileged
daemon cannot loop-mount an image, and project quotas need root too, but a
user namespace may mount FUSE. Each sandbox's process mounts
`hv2-quotafs` (`crates/hv2-quotafs`) in its own mount namespace, before the
overlay, and hands the `/dev/fuse` descriptor back to the daemon, whose
threads serve it; overlayfs's `changes` and `work` are on it. Its files live
in `sandboxes/<id>/quota/`, every one owned by the daemon, with what the
sandbox sees as their owner and mode kept in an extended attribute, so a
sandbox's users beyond root work without the daemon owning their ids.

- A write that does not fit fails with `ENOSPC` at once, a write that
  partly fits is cut short, and nothing is paused. `df` inside shows the
  cap. What the tree holds is counted again on each start.
- Files are capped too, one per 16 KiB of the cap (as ext4's inode ratio
  above), since empty files take no blocks but each takes an inode of the
  host's.
- The sandbox cannot reach the server or its records: they are in the
  daemon, and the names and attributes it keeps for itself are refused.
- Creating a file costs about eight round trips to the daemon, all but
  unavoidable under overlayfs: measured on WSL, 500 small files took about
  0.7 s against 0.05 s on plain disk. Large reads and writes go at near disk
  speed. `--process-disk-fuse off` trades the hard cap for that speed.

**Otherwise, it is measured.** Where FUSE cannot be mounted in a user
namespace (no `/dev/fuse`, or a kernel before 5.11), or with
`--process-disk-fuse off`:

- Every 5 seconds the daemon adds up the space each running sandbox's
  `changes/` takes on disk: allocated blocks, so a sparse file counts what
  it holds, and a file with several names counts once. A sandbox over its
  cap is **paused**: its processes end and its files stay, as with a pause by
  request, and the log says why.
- It can be resumed (`connect`), so its owner can delete files. If it is
  still over at the next check, it is paused again.
- A directory the daemon cannot read counts as over: a workload cannot hide
  what it wrote behind `chmod 000`.
- No single file may grow past the cap: the agent and everything it runs
  have `RLIMIT_FSIZE` set to it, and a write past it fails with `EFBIG`
  (`SIGXFSZ` is ignored, so the writer is not killed).

It is soft. Between two checks a fast writer can go over by about its write
speed times 5 seconds, and the workload is paused rather than shown
`ENOSPC`. Leave that much free under `--process-dir` beyond the sum of the
caps.

## Cgroups

Memory, process-count and CPU limits are written to cgroup v2 files, which
the kernel lets an ordinary user write only in a cgroup delegated to it. A
login shell is usually not in one (`/user.slice/user-1000.slice/session-2.scope`
belongs to root). systemd will delegate one to any user it runs a manager
for, so by default (`--process-scope auto`) a daemon that finds none
re-executes itself in a transient scope with `Delegate=yes`:

```text
systemd-run [--user] --scope -p Delegate=yes -- hv2-sandboxd ...
```

`--scope` keeps the daemon's pid, arguments, environment and descriptors,
so a supervisor sees the same process. It first asks for a scope with
`true`, so a host without a manager (no systemd, or no session and no
`loginctl enable-linger`) gets a warning and runs as before, uncapped,
rather than an exec that fails. Root asks the system manager, everyone else
their own. `--process-scope off` keeps the daemon where it was started.

A daemon already in a delegated cgroup (a container runtime's, a service
with `Delegate=yes`, a CI job's) is left where it is.

With no delegated cgroup at all (in a container that delegates none, on a
host without systemd, or with `--process-scope off`), memory is measured,
as open-daytona measures it: every 250 ms the daemon adds up the anonymous
and shared-memory resident pages (`RssAnon` + `RssShmem`) of every process
descending from each sandbox's agent, and in a sandbox over its size kills
the process holding the most with `SIGKILL`. The sandbox lives on; the
agent is never the one killed; the log says what was killed and why. It is
softer than `memory.max`: a fast allocator can go over by what it touches
in 250 ms. The startup log says the watch is running.

CPU is measured too, the way `cpulimit` holds a process: every 100 ms the
daemon adds up the CPU time of each sandbox's processes (`utime + stime`,
and the same for the children each has reaped) and keeps a running debt
against its cores. While a sandbox owes time, every process in it but the
agent is stopped with `SIGSTOP`, and once it has paid back they go on with
`SIGCONT`; idle time is not saved up beyond one tick. A parent that waits
on a child does not see the stops (`waitpid` reports them only with
`WUNTRACED`, which `sh -c` does not ask for), and exec and file calls are
answered meanwhile, since the agent runs on. Two busy loops in a one-core
sandbox for three seconds get 3.0 s of CPU this way, as under `cpu.max`,
against 6.0 s with no cap. Softer than `cpu.max`: a sandbox runs over by up
to a tick before it is stopped.

## Checks

- `crates/hv2-sandboxd/tests/process_backend.rs` drives a real daemon through
  the E2B, envd and Daytona APIs (create, exec, files, pause and resume keeping
  files, Daytona sessions that persist, delete). It is run as root and as an
  unprivileged user.
- `crates/hv2-sandboxd/tests/process_backend.rs` has a sandbox's root give
  uid 1000 a `0700` home that uid 1000 writes in, then deletes the sandbox
  and checks nothing is left. CI gives the runner a range and requires it;
  run as root without one, it checks uid 1000 is refused. The
  `hv2-sandbox` test checks root's capabilities are exactly Docker's set,
  that the host sees the range's ids, that the daemon's uid cannot remove
  what they made, and that `remove_mapped_tree` can.
- `crates/hv2-agent/tests/process_guest.rs` checks that `mount` and
  `unshare` fail inside a sandbox and that every process there has the
  filter, and that the same calls succeed with the deny list cleared, so the
  refusal is the filter's and not the namespace's.
- `crates/hv2-sandboxd/tests/process_backend.rs` also runs a daemon with
  `--process-disk-mb 8`, once as it is and once with
  `--process-disk-fuse off`. Held by an image (root) or by `hv2-quotafs`
  (not): a 12 MiB write fails with `ENOSPC` short of 8 MiB, the sandbox
  keeps running, its files survive a pause, and its disk is gone on delete.
  Measured: one file stops at 8 MiB, three 4 MiB files get the sandbox
  paused, and after a resume and a delete it stays running. CI runs both as
  root and not, and requires `hv2-quotafs` unprivileged. `disk_image.rs`
  unit tests check the image refuses a write past its size (as root).
- `crates/hv2-quotafs/tests/overlay.rs` mounts `hv2-quotafs` under
  overlayfs in a user namespace, as a sandbox does: files, links, renames,
  whiteouts and attributes behave as on a disk; the cap holds with `ENOSPC`
  and freed space is usable again; empty files count; other users own files
  (as root, which can map them) while the backing tree stays the daemon's;
  and the server's own names and attributes are out of reach.
  `disk_cap.rs` unit tests cover the measurement: hard links once, links
  not followed, sparse files by what they hold, an unreadable directory
  failing it.
- `crates/hv2-sandboxd/tests/process_backend.rs` gives a sandbox 256 MiB:
  a 64 MiB process is left alone, a 1 GiB one is killed, and the sandbox
  runs on. CI runs it without a delegated cgroup (the watch); as root it
  runs under `memory.max` (the kernel). `memory_watch.rs` unit tests cover
  what is counted and which process is chosen.
- The same file runs two busy loops for three seconds in a one-core
  sandbox and reads what they used from the shell's `times`: less than
  3.9 s, held by `cpu.max` as root and by the watch without a delegated
  cgroup, whose log must say it paused the sandbox.
- `crates/hv2-sandboxd/tests/process_backend.rs` starts a daemon with no
  delegated cgroup: it moves into a scope and its sandbox's `memory.max` and
  `cpu.max` are numbers; with `--process-scope off` it stays put and
  `memory.max` is not one. CI runs it with a systemd user manager made by
  `loginctl enable-linger`.
- `process_backend.rs` unit tests cover the unpacker: setuid stripping,
  entries that resolve onto one path, and an image that tries to write
  through a link it left on disk.
