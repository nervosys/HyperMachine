# The wasm backend: sandboxes with no VM, no KVM, no root and no namespaces

`hv2-sandboxd --backend wasm` serves the same E2B and Daytona APIs as the
default microVM backend. Each sandbox is a wasm machine: a Linux kernel
compiled to WebAssembly (unkernel's `unkernel.wasm`, run unmodified) in a host
process, IronUnkernel's `iu`, with `hv2-guest-agentd` inside it. It is for
hosts that give a user neither `/dev/kvm` nor root nor unprivileged user
namespaces. It is a weaker boundary than a microVM; see
[The boundary](#the-boundary).

```text
hv2-sandboxd --backend wasm \
    --wasm-iu /path/to/iu \                       # or HV2_IU
    --wasm-kernel /path/to/unkernel.wasm \        # or HV2_WASM_KERNEL; --template NAME=FILE too
    --guest-agent /path/to/hv2-guest-agentd \     # or HV2_WASM_AGENTD; built for aarch64
    [--process-dir DIR]                           # sockets, compiled kernels
```

Linux only for now (`iu` runs on x86-64 Linux and macOS: Wasmtime's stack
switching). The agent must be built for the guest, which runs aarch64 Linux
programs whatever the host is; the node refuses to start with any other ELF:

```text
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=yes" \
cargo build --release --target aarch64-unknown-linux-musl -p hv2-guest-agent
```

## What a sandbox is

- **The machine.** `iu run KERNEL --vsock SOCKET --initrd-append agent.cpio
  --cmdline "console=hvc0 rdinit=/hv2/init"`. The archive holds the agent and
  a short init that starts it once the guest's own `/init` has mounted
  `/proc`, then runs that `/init`; none of the guest's files are replaced.
- **The agent.** It listens on vsock port 1024, as in a microVM. The daemon
  reaches it through `iu`'s Unix socket by Firecracker's convention (write
  `CONNECT 1024`, read `OK <port>`), in an owner-only run directory.
- **Templates.** A template is a kernel `.wasm`, which bundles its initrd.
  Compiled kernels are cached under `--process-dir`, so every machine of a
  kernel shares one compile: a machine's agent answers in about half a second.
- **Sizes.** One vCPU. Memory as requested.
- **Lifecycle.** Its root is in its memory. Stopping or deleting a sandbox
  ends the machine and keeps nothing.

## What is refused

Pausing (and so autoPause, idleTimeout and `--idle-pause-after`), standby,
memory snapshots, fork, checkpoints (`--auto-checkpoint-every`), templates
from OCI images, Dockerfile builds, machines, 9P volumes, block disks and
`--network`. Each needs a part of IronUnkernel that is not built yet: snapshots
(the guest's parking protocol), a block device, a network device.

## The boundary

The workload's system calls reach the guest's Linux kernel, inside the wasm
machine, never the host's: unlike the process backend, a host kernel bug is
not reachable from the sandbox. But the isolation is software:

- Wasmtime's validator and its Cranelift compiler are the boundary. A bug in
  either lets guest code out of its linear memory, into the `iu` process.
- `iu` runs as the daemon's own uid, with that uid's reach, and one `iu` per
  sandbox. Nothing confines it further yet.
- The node trusts `iu`, the kernel files and the agent it was given. Give
  them from paths only the operator can write.

Use the microVM backend for mutually untrusted tenants. The guardrail
`wasm-backend-is-software-isolation` in the ontology says the same to agents.
