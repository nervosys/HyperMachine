# Running commands inside a guest

`execute_script` evaluates a Rhai script **on the host** against a read-only
view of a VM. It has never run anything inside a guest, and the module that
implements it now says so. This document describes the mechanism that does:
`ih2-guest-agentd`, a small program that runs in the guest and answers the host
over virtio-vsock.

## What this is made of

| Piece | Where | What it does |
| --- | --- | --- |
| `GuestQueue` | `ih2-core/src/devices/virtio_queue.rs` | Split virtqueues read out of guest memory, so a real driver and the device see the same bytes |
| `VirtioMmioTransport` | `ih2-core/src/devices/virtio_mmio.rs` | The virtio-mmio v2 register file a guest driver probes |
| `VsockDevice` | `ih2-core/src/devices/virtio_vsock.rs` | The socket device: connections, credit, packet encoding |
| `ih2-guest-agent` | `crates/ih2-guest-agent` | The wire protocol, plus the in-guest binary |
| `GuestAgent` | `ih2-agent/src/guest_agent.rs` | The host-side client |
| `AgentVM::exec_in_guest` | `ih2-agent/src/agent_vm.rs` | The operation an agent calls |

## Four things have to be true

None of them can be arranged from inside the host-side code alone, and each
fails differently on purpose:

1. **The VM has a vsock device.** `AgentVM::attach_guest_channel(cid)` or
   `VM::attach_vsock(cid)`. Without it `exec_in_guest` returns an error saying
   there is no channel — not a timeout, because "the host never attached a
   device" and "the guest never answered" send you to different places.
2. **The guest kernel was told where to look.** virtio-mmio has no
   enumeration. Put `AgentVM::guest_kernel_args()` on the kernel command line;
   it renders as `virtio_mmio.device=4K@0xd0000000:5`. Without it the window is
   mapped and no driver ever reads it.
3. **The guest is running.** The device only moves bytes when the guest driver
   kicks a queue.
4. **`ih2-guest-agentd` is running inside it.** A running guest with no agent
   looks exactly like a running guest with one, until something asks — which is
   what `AgentVM::ping_guest` is for.

## Building the guest binary

The binary is a normal Rust program that links only `libc`, so it
cross-compiles from any host with the Linux target installed:

```sh
rustup target add x86_64-unknown-linux-gnu     # once
cargo build --release -p ih2-guest-agent \
    --target x86_64-unknown-linux-gnu
# target/x86_64-unknown-linux-gnu/release/ih2-guest-agentd
```

For a guest with a different libc, or no libc at all, build against musl and
get a static binary that runs in any userspace including a bare initramfs:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release -p ih2-guest-agent \
    --target x86_64-unknown-linux-musl
```

Note the caveat the rest of this repo has learned the hard way: `cargo check`
does not link. Build, do not check, before shipping a guest image.

## Putting it in a guest image

Copy the binary in and start it from the guest's init system. Nothing in the
agent daemonises or restarts itself — an init system already knows how to do
both, and knows where its logs go.

A systemd unit:

```ini
[Unit]
Description=IronHypervisor guest agent
After=network.target

[Service]
ExecStart=/usr/local/bin/ih2-guest-agentd
Restart=always

[Install]
WantedBy=multi-user.target
```

For an initramfs with no init system, one line in the init script is enough:

```sh
/usr/local/bin/ih2-guest-agentd &
```

### As the guest's init

`ih2-guest-agentd` can also be the guest's PID 1, so an image needs no shell and no init script
(`tools/guest-image/build.sh --no-busybox --init ih2-guest-agentd`, `docs/URL_TRACING.md`). When its
process id is 1, before it serves it mounts `proc` on `/proc`, `sysfs` on `/sys`, `devtmpfs` on
`/dev` (already mounted is fine), `devpts` on `/dev/pts` and a `tmpfs` on `/tmp`, creating the mount
points if absent; creates `/etc` and, if `/etc/resolv.conf` does not exist, links it to
`/proc/net/pnp` (where the kernel writes the nameserver it got from `ip=` on the command line, in
resolv.conf's format); sets `PATH=/bin` and `HOME=/root` for what it runs; and logs
`ih2-guest-agentd: running as PID 1 (init)` to the console. Each step's failure is logged and does
not stop the others. If serving ever fails it stays alive rather than exit, because PID 1 exiting
panics the kernel. If the kernel gave it no standard streams it opens `/dev/console` once `/dev`
exists. Not done: it does not bring up `lo`, remount the root larger, or reap orphans (a
`waitpid(-1)` loop would steal the exit statuses the agent's own children report; a guest that lives
for one command can carry a few zombies). Run any other way (PID not 1) it behaves as before.

The vsock transport module is `vmw_vsock_virtio_transport`. Stock distribution
kernels load it automatically once the device is probed; a minimal kernel needs
`CONFIG_VSOCKETS=y` and `CONFIG_VIRTIO_VSOCKETS=y`.

## Filesystem operations

Five operations (and more below) let the host inspect and change a guest's files with no shell,
`mkdir`, `rm`, `stat` or `tar` in the image. They are additive: the protocol
version is still 3. Each is an `Operation` (tagged by `kind`) and, on the host,
an `AgentVM::*_in_guest` method.

| Operation | Answered with | Notes |
|---|---|---|
| `list_dir {path, limit}` | `dir_entries {entries, truncated}` | `lstat` per entry, sorted by name, no `.`/`..`; at most 10 000 entries and about 4 MiB (`limit` 0 means the cap); `truncated` when either cut it |
| `stat {path, follow}` | `file_stat {name, type, size, mode, uid, gid, mtime_secs}` | `lstat` unless `follow`; `name` is the requested path |
| `make_dir {path, parents, owner, mode}` | `acknowledged` | `mkdir -p` with `parents`; `owner` and `mode` go only to directories this call created; `mode` is exact, not masked by umask |
| `remove {path, recursive, missing_ok}` | `acknowledged` | never follows a symlink; refuses `""`, `/` and paths ending in `.` or `..`; a missing path fails unless `missing_ok` |
| `set_attr {path, owner, mode, recursive}` | `acknowledged` | `lchown` and `chmod`; a symlink's mode is left alone; recursion does not follow symlinks |

Three more, for links and signals, are added the same way (still version 3):

| Operation | Answered with | Notes |
|---|---|---|
| `read_link {path}` | `link_target {target}` | `readlink`, never following; fails if `path` is not a symlink, and refuses a target that is not UTF-8 rather than converting it lossily |
| `make_symlink {target, path, owner}` | `acknowledged` | `symlink(2)`: the target is stored verbatim; fails if anything exists at `path` (a dangling link included); the parent must exist; `owner` is applied with `lchown` and a failed `lchown` removes the link again |
| `signal_process {pid, signal}` | `acknowledged`, or `no_such_process` | `signal` is one of `stop`, `cont`, `term`, `hup`, `int` (a lowercase name, never a number; there is deliberately no `kill`). Reaches any pid, unlike the older `signal`, which takes a raw number and only a program the agent started. Refuses pid 0, pid 1 and the agent's own pid. `no_such_process` (`ESRCH`) is routine for a caller sweeping `/proc` and is reported apart from `failed`; the host method returns `Ok(false)` for it |

The host methods are `read_link_in_guest`, `make_symlink_in_guest` and
`signal_process_in_guest` (the last is not `signal_in_guest`, which sends the
older raw-number `signal`). They are used by the checkpoint reader (freeze with
`signal_process stop` on every pid in `/proc`; `.../archive` built on the host
from `stat`/`list_dir`/`read_file`/`read_link`) and by repository unpacking
(symlinks via `make_symlink`).

One more, for disks (still version 3):

| Operation | Answered with | Notes |
|---|---|---|
| `mount_block {device, target, fstype, expect_sectors, drop_caches}` | `acknowledged`, or `device_size_not_seen` | `mount(2)` with no shell. `device` must be `/dev/vd<letters>[<digits>]` (virtio) or `/dev/wd<letters>[<digits>]` (IronUnkernel's disks, in a wasm machine), `fstype` is `ext4` (the only name accepted), `target` is absolute, not `/`, with no `..` or NUL; anything else is `failed` and nothing is touched. `target` is created with parents. If `expect_sectors` is set the agent first polls `/sys/class/block/<dev>/size` every 10 ms for about 2 s and answers `device_size_not_seen` if it never matches (the host method returns `Ok(false)`); if `drop_caches` it then `sync`s and writes `1` to `/proc/sys/vm/drop_caches`, so blocks cached from a placeholder disk are not served for the real one. A failed mount is `failed` with the kernel's error text |

The host methods are `GuestAgent::mount_block` and `AgentVM::mount_block_in_guest`;
the sandbox daemon's disk attach uses them (`expect_sectors` and `drop_caches`
for a disk swapped in behind a template's placeholder) and keeps the old
busybox script only for an agent that answers `is_unsupported_op`.

One more, for trees of many files (still version 3):

| Operation | Answered with | Notes |
|---|---|---|
| `batch {ops}` | `batch {results}` | Runs the filesystem operations in `ops` in order on this one connection and answers once. Allowed inside: `stat`, `list_dir`, `read_file`, `read_link`, `make_dir`, `write_file` (its `owner` is the "as" form), `make_symlink`, `set_attr`, `remove`. Anything else (`exec`, `start`, `poll`, `signal*`, `mount_block`, a nested `batch`, ...) makes the **whole batch** `failed` before any operation runs, naming the first offender; so does more than 512 operations |

Semantics, all of which the tests pin:

- **Order and errors.** Operations run in order, and a failing one does *not* stop the rest: its
  `failed {message}` is that operation's own entry in `results`, with the message the single operation
  would have given. The caller reads the results in order and treats the first failure as the one a
  one-operation-per-connection run would have stopped at (the callers all give up there; nothing later is
  rolled back, but a caller that gives up never depends on it). Stop-on-first-error was not chosen because
  a batch of reads has no reason to stop at a path that vanished, and a writer already has the order it
  needs (a directory made before the files in it) in the list itself.
- **Reply cap.** The agent adds up the size of the results as it goes and stops running further operations
  once they reach 2 MiB (`MAX_BATCH_REPLY_BYTES`), keeping the result that crossed the line. `results` is
  then shorter than `ops`: the operations after the last result were **not run**, and the caller sends them
  again. A reply is at most 2 MiB plus one result (a `read_file` is at most 4 MiB of data, 5.4 MiB of base64),
  inside the 8 MiB frame limit. Nothing is run and then dropped, so resending cannot repeat an `append`.
- **Request size.** `write_file` carries its data inline as base64 in the operation, as ever, so a batch's
  request is bounded by the 8 MiB frame. `GuestAgent::batch` splits what it is given into requests of at
  most 512 operations and 4 MiB of JSON (`BATCH_REQUEST_BYTES`) and resends any tail the agent stopped
  short of, so callers do not size batches themselves; callers send only a file of at most 256 KiB
  (`MAX_BATCHED_WRITE`) as a batched `write_file` and write a larger one with `GuestAgent::write_file_as`
  (chunked, one connection) between batches. A single operation that is itself over a frame is an error.
- **Old agents.** An agent from before `batch` drops the connection on it, which the host reports as
  `is_unsupported_op`; nothing ran. The callers below then use one operation per connection, as before
  (logged at debug as "has no batch operation, using one op per connection").

The host methods are `GuestAgent::batch(Vec<Operation>, timeout) -> Vec<OpResult>` (one result per operation, in
order) and `AgentVM::batch_in_guest`. Used by the repository unpack (`unpack_by_agent`), a template COPY
(`copy_by_agent`, `workdir_by_agent`) and the checkpoint archive (`build_archive` prefetches the small files and
symlinks that come next in its walk: one batch of up to 256 reads for dozens of files; limits and 413s are
unchanged because the walk still applies them to each file as it reaches it).

`owner` is a user by name or number, or `@template` for the template's user,
as for `write_file`. Optional fields are omitted from the frame when unset.

A guest image built before these existed cannot answer them: its agent fails
to parse the request and drops the connection. The host reports that as
`ih2_agent::is_unsupported_op(&err)` (the message starts
`this guest agent does not support <op>`), but only after a ping on a fresh
connection is answered, so a guest that simply died is not mistaken for an old
one. A caller that must work on old images falls back to its shell path on
that error.

## Trust

The agent runs whatever the host asks, as whatever user started it, and does no
authentication of its own. The channel is the boundary: only the host can open
a connection to the guest's vsock port. That is the same trust model as a
serial console with a shell on it, and it is worth stating rather than
implying — do not run this in a guest whose host you do not trust with the
account it runs as.

## What the protocol does not do

There is no streaming. A command runs to completion and its output comes back
in one response, capped at 1 MiB per stream with a `truncated` flag when it was
cut. That is right for "run this and tell me what happened" and wrong for an
interactive shell. Saying so is deliberate: describing this as more than it is
would repeat exactly the defect it was built to fix.

A response also keeps an exit code and a terminating signal apart. A program
killed by SIGKILL did not exit 0, and an API that flattened the two would
report a crash as a success.

## Checking a guest image

`tools/vsock_probe.py` speaks the protocol to a running agent over a real
`AF_VSOCK` socket and tells the three failure modes apart — no agent, a version
mismatch, or an agent that is not answering:

```sh
sudo modprobe vsock_loopback      # only for a local run
./ih2-guest-agentd &
python3 tools/vsock_probe.py 1
```

It pings, runs a command, checks the output and exit code come back intact, and
confirms a mismatched protocol version is refused rather than misread.

## What is and is not verified

**The agent half works.** Built and run on Linux 6.18, it binds `AF_VSOCK` port
1024 (confirmed with `ss --vsock`), accepts a connection, answers a ping,
executes `/bin/sh -c` and returns stdout with the program's real exit code, and
refuses a mismatched protocol version. That is the daemon exercised through the
kernel, not through a test double.

**The device half is not.** No kernel has booted against `VsockDevice`. Its
tests lay rings out in guest memory and publish descriptors exactly as a driver
would, so what they support is "the device implements the protocol", not "a
Linux guest driver talked to it". Note that the two halves have never met: the
agent was proven over the kernel's own vsock stack, and the device was proven
against tests.

Joining them was described as needing hardware. It does not: `/dev/kvm` is
available under WSL2 with nested virtualisation, and `examples/boot_probe.rs`
now creates a KVM VM and vCPUs, loads an image into guest physical memory, runs
it, and reads back what the guest wrote to COM1. What remains is a guest kernel
built with `CONFIG_VIRTIO_VSOCKETS` and an initramfs carrying `agentd`, driven
against `VsockDevice` on the MMIO exit path.
