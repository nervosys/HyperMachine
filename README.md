![IronHypervisor by Nervosys](media/image/ironhypervisor_banner_04.jpg)

**Agentic hypervisors for autonomous AI systems.**

[![CI](https://github.com/nervosys/IronHypervisor/actions/workflows/ci.yml/badge.svg)](https://github.com/nervosys/IronHypervisor/actions)
[![codecov](https://codecov.io/gh/nervosys/IronHypervisor/branch/master/graph/badge.svg)](https://codecov.io/gh/nervosys/IronHypervisor)
[![License](https://img.shields.io/badge/license-AGPL--3.0--only%20OR%20Commercial-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.95%2B-orange.svg)](https://www.rust-lang.org)

A high-performance hypervisor framework in Rust with first-class AI agent support. Type-1 bare-metal and Type-2 hosted modes.

## Features

| Category        | Capabilities                                                                 |
| --------------- | ---------------------------------------------------------------------------- |
| **Performance** | Zero-copy guest memory access, GPU passthrough (VFIO, Linux)                 |
| **Networking**  | TAP/TUN, gRPC/REST APIs, fleet & multi-agent orchestration                   |
| **GPU**         | Vulkan/WebGPU (via `wgpu`), passthrough, virtual GPU, GPU-class fleet metadata (labels like `cuda-12.4`, not a CUDA/OpenCL runtime) |
| **AI-First**    | MCP server, Rhai scriptable API, LLM tool formats (OpenAI/Anthropic/Gemini)  |
| **GUI**         | Desktop app, AI-driven automation, semantic control API                      |
| **Security**    | FIPS-approved + post-quantum crypto, capability-based access, audit logging |
| **Governance**  | Optional policy evaluation per agent tool call, digest-keyed image admission |

A few of these need more context than a table cell gives:
- **GPU passthrough** is real VFIO/IOMMU code (`crates/ih2-gpu/src/passthrough.rs`) — it opens `/dev/vfio`, binds the device, and maps BARs via real ioctls — but it is Linux-only and has never run against physical GPU/IOMMU hardware in CI (no such hardware exists there), so the ioctl path is exercised by unit tests on parsed structs, not by an end-to-end attach.
- **Virtual GPU** (`crates/ih2-gpu/src/vgpu.rs`) is a software GPU built on `wgpu`, not a hardware-virtualized GPU (SR-IOV/mediated device). There is no CUDA or OpenCL runtime anywhere in the codebase; the `cuda-12.4`-style strings that appear are fleet scheduling labels, not an implemented API.
- **Fleet & multi-agent orchestration** (`ih2-agent::orchestration`, `ih2-runtime::fleet`) coordinates VM claims, locks, and per-host rollout state in-process; it does not itself make network calls to remote hosts, so "distributed" only holds in the sense that the data model tracks per-host state, not that a control plane dispatches work across a network.
- **WASM plugins were removed from this table**: there is no WASM plugin support and no `wasmtime` dependency anywhere in the workspace (no `Cargo.toml` mentions it and `Cargo.lock` has no entry for it).
- **Guest networking** has two links: a TAP/TUN device bridged to the host's stack (needs `CAP_NET_ADMIN`), and a userspace gateway (`crates/ih2-net/src/gateway`) built on `smoltcp` that answers as the guest's router and DNS server, ends each guest TCP connection, and opens the matching host connection only if the sandbox's network policy allows it. It is a policy-enforcing gateway, not a general-purpose slirp replacement; see the module's own header for what it handles.
- **JIT compilation was removed**: nothing in the workspace implements a CPU JIT/dynamic-recompilation path.

## Benchmarks

Measured with [Criterion](https://github.com/bheisler/criterion.rs) on an
**AMD Ryzen 9 9900X** (reproduce with `cargo bench`):

| Benchmark | Median | What it measures |
| --- | ---: | --- |
| **Agent spawn — CoW clone** | **~9 ns (O(1))** | fork a sandbox from a warm baseline; **constant** at 1 / 16 / 64 baseline units (8.9 / 9.3 / 9.1 ns). A *full copy* is 206 µs → 9.3 ms and grows with size — so 64 agents cost ~one baseline, not 64. |
| CoW first-write fault | 73 ns | the per-page copy paid once, when a clone first dirties a page |
| Guest memory read / write | 27–96 ns / 9–19 ns | 64 B – 4 KiB accesses (zero-copy mapping) |
| MCP tool dispatch | 547 ns | one agent tool call (`vm.list`) end-to-end |
| MCP dispatch ×64 (concurrent) | 47 µs (~0.7 µs/call) | concurrent agent tool calls over the dispatch path |
| Snapshot — vCPU regs / 10 devices | 18 ns / 21 ns | serialize control registers + device state |
| Tool-schema projection (OpenAI) | 3.3 µs | render the MCP registry to an LLM tool format |
| AES-256-GCM (`ring`, AES-NI; measured before the move to IronCrypto, not re-measured) | ~9–10 GiB/s | crypto throughput — see [Performance](#performance) |

The defining number is **O(1) agent spawn**: a copy-on-write clone is ~9 ns
regardless of fleet size, so 100 idle agents cost roughly one baseline's memory
rather than 100 — the foundation of the agent runtime's fleet density.

### 1. Agentic-First Virtualization

IronHypervisor is the first hypervisor designed from the ground up for AI agent workloads. Every VM is an MCP-addressable resource: agents discover capabilities via ontology endpoints, invoke typed tools (`vm.create`, `vm.exec`, `gpu.attach`), and receive structured results — no shell scraping or brittle CLI wrappers. Multi-LLM tool schemas ship built-in for OpenAI, Anthropic, and Google formats.

A built-in **agent runtime** turns this into a fleet service: agents spawn in O(1) as copy-on-write clones of a warm baseline (100 idle agents cost ~one baseline, not 100), run tool-calling loops over a fast MCP dispatch path, and have their sessions and memory reclaimed automatically. It is exposed over a tenant-scoped, optionally-authenticated REST API (`/api/v1/agents`).

### 2. Dual-Mode Architecture (Type-1 + Type-2)

This repository holds two separate implementations: a **Type-2 hosted hypervisor** (`ih2-*`: KVM, WHPX, HVF) and a **Type-1 bare-metal hypervisor** (`ih1-core`: Intel VMX, AMD SVM). They do not share code: `ih1-core` depends on no `ih2` crate and has its own VM, vCPU, device, interrupt and memory models. Type-2 is the one with the agent runtime, API and sandboxes.

Of the Type-2 backends, HVF has never been run on hardware. It does not decode MMIO accesses (it reports a fixed 8-byte access) and has no vCPU kick, so it is not usable for real guests.

### 3. GPU Fabric with Topology-Aware Placement

IronHypervisor models GPU interconnect topology (NVLink, NVSwitch, PCIe) and makes placement decisions based on real bandwidth and latency. Capacity reservations with SLA tiers (best-effort/standard/premium/dedicated) prevent noisy-neighbor GPU contention. Fleet-wide GPU health monitoring tracks utilization, temperature, and ECC errors across hosts.

### 4. Post-Quantum Cryptography

Alongside classical FIPS-approved algorithms (AES-GCM, RSA, ECDSA), IronHypervisor ships ML-KEM (Kyber) for key encapsulation, ML-DSA (Dilithium) for digital signatures, and SLH-DSA (SPHINCS+) for hash-based signatures — all NIST-standardized and quantum-resistant. ML-KEM and ML-DSA are IronCrypto's, checked against NIST's ACVP vectors for every parameter set; SLH-DSA is the pure-Rust [RustCrypto](https://github.com/RustCrypto) implementation.

### 5. Pure Rust, with `unsafe` Confined to Named Places

About 438,000 lines of Rust across 24 workspace crates (plus three excluded bare-metal crates), and `cargo clippy -D warnings` clean, on Linux, macOS and Windows. The workspace test suite passes across all three in CI (see the `CI` workflow); it is split across dozens of per-crate and per-platform jobs with overlapping binaries, so a single aggregate test count is not reliably computable from CI logs and is not quoted here — treat any specific number you see elsewhere in this repo's local status notes as a stale, moment-in-time snapshot. That does not mean every module does what its name suggests: `ih2-core`'s `container` module models the OCI runtime spec in types but runs nothing — `ContainerRuntime::start` refuses rather than fabricate a process — and OS-level confinement that is actually enforced lives in `ih2-sandbox` instead (see [Agent Governance](#agent-governance) and `docs/SANDBOXES.md`).

The API, agent, jobs, runtime and CLI crates (`ih2-api`, `ih2-agent`, `ih2-jobs`, `ih2-runtime`, `ih-cli`) contain no `unsafe`. It lives where the code has to talk to the OS or hardware: the hypervisor backends in `ih2-core`, process confinement in `ih2-sandbox`, the in-guest `ih2-guest-agent`, and `ih2-sandboxd`'s 9P and volume code (`ninep.rs`, `volumes.rs`), which makes libc filesystem calls while serving requests.

Every advisory in the dependency graph is triaged in [`deny.toml`](deny.toml), and `cargo deny check` passes on advisories, bans, licenses and sources. Eight advisory IDs are ignored, each with a written justification, all unmaintained-crate notices with no known vulnerability: `bincode` 1.x (used directly for snapshot serialisation), `paste`, `smartstring` (via the scripting engine), `ttf-parser` (via the desktop GUI's font layer), three `zvariant`/`zbus_names` notices (via the Linux GUI accessibility and file-dialog stack), and `unsafe-libyaml` (via the compose-file reader). The earlier ignores for the `rsa` Marvin advisory and the `quick-xml` advisories were removed once `rsa` left the lockfile and a fixed `quick-xml` resolved. There is no `wasmtime` dependency.

### 6. Semantic GUI Automation

AI agents control the desktop GUI through a typed command API (`gui.navigate`, `gui.dialog.open`, `gui.form.set_field`) rather than pixel-based screen scraping. This is deterministic, resolution-independent, and orders of magnitude faster than vision-based approaches like screen capture automation.

### 7. Enterprise API Middleware Stack

The REST API ships with 28 composable middleware layers out of the box: rate limiting, circuit breakers, request replay protection, tenant isolation, geo-IP enrichment, W3C trace propagation, HMAC payload signing, schema validation, slow-request detection, maintenance mode, and more — all configurable, all tested.

## Architecture

```
+----------------------------------------------------------+
|                   AI Agent Interface                     |
|            (MCP Server - OpenAI/Claude/Gemini)           |
+----------------------------------------------------------+
|                    Remote API Layer                      |
|                  (gRPC - REST - WebSocket)               |
+-------------+-------------+-------------+----------------+
|     CPU     |     GPU     |   Network   |     Memory     |
|  Emulation  |   Vulkan    |   TAP/TUN   |   Management   |
+-------------+-------------+-------------+----------------+
|                   IronHypervisor Core                      |
|       IH2 (KVM/WHPX/HVF) - IH1 (VMX/SVM bare-metal)      |
+----------------------------------------------------------+
```

## Requirements

- **Rust** 1.95+ (stable) builds the workspace; the bare-metal target builds (`ih1-core` for x86_64-unknown-none, `ih1-boot`) use a pinned nightly in CI
- **Hypervisor backend** (Type-2 mode): KVM (Linux), WHPX (Windows), or HVF (macOS)
- **protoc** (Protocol Buffers compiler) for building gRPC components

## Quick Start

```bash
# Build
git clone https://github.com/nervosys/IronHypervisor && cd IronHypervisor
cargo build --release --workspace

# Create and boot a VM (Type-2 hosted mode)
ih t2 create --name myvm --cpu 4 --memory 8 \
    --kernel /boot/vmlinuz --initrd /boot/initrd.img \
    --cmdline "console=ttyS0 root=/dev/vda"
ih t2 start myvm

# Or boot a raw image (boot sector, unikernel) at 0x7C00
ih t2 create --name unikernel --cpu 1 --memory 1 --image ./kernel.bin

# Without --kernel or --image a VM is created with vCPUs and empty guest
# memory: it can be started, but there is no guest code to execute.
ih t2 create --name empty --cpu 2 --memory 4

# Start the MCP HTTP server for AI agents on loopback (127.0.0.1:8080, plain HTTP)
ih serve --rest-port 8080
```

## AI Agent Integration

IronHypervisor exposes a Model Context Protocol (MCP) server for AI agents:

```bash
# Discover available tools
curl http://localhost:8080/mcp/tools

# LLM-specific tool formats
curl http://localhost:8080/agentic/tools/openai     # GPT-4o, o1, o3
curl http://localhost:8080/agentic/tools/anthropic  # Claude 4, Sonnet
curl http://localhost:8080/agentic/tools/gemini     # Gemini 2.5

# Execute operations
curl -X POST http://localhost:8080/mcp/call \
  -H "Authorization: Bearer your-key" \
  -d '{"tool": "vm.create", "arguments": {"name": "ai-sandbox", "cpu_cores": 4}}'
```

### Agent runtime API

Spawn and operate a fleet of copy-on-write agents over HTTP. Each agent gets an
MCP session plus an O(1) sandbox cloned from a warm baseline. Requests are
tenant-scoped via `X-Tenant-Id` (an agent is owned by the tenant that spawned
it), with an optional `Authorization: Bearer <token>`. The header is the caller's word unless
their API key is bound to a tenant (then the key decides and a different header is refused),
so run without tenant-bound keys only behind a proxy that authenticates. `reap` only reaps the
caller's tenant:

```bash
# Spawn a tenant-scoped agent (O(1) CoW sandbox from the warm baseline)
curl -X POST http://localhost:8080/api/v1/agents \
  -H "X-Tenant-Id: acme" -H "Content-Type: application/json" \
  -d '{"agent_id": "researcher", "capabilities": "operator"}'

curl http://localhost:8080/api/v1/agents        -H "X-Tenant-Id: acme"  # list
curl http://localhost:8080/api/v1/agents/fleet  -H "X-Tenant-Id: acme"  # fleet memory
curl -X POST http://localhost:8080/api/v1/agents/reap -d '{"max_idle_secs": 600}'
curl -X DELETE http://localhost:8080/api/v1/agents/<session_id> -H "X-Tenant-Id: acme"
```

**Client libraries.** The repository contains `sdk/python` (a stdlib-only client for the machine API), `sdk/typescript`, and `sdk/node` (a process-sandbox wrapper), plus sample scripts in `examples/python` and `examples/typescript`. Nothing is published to PyPI or npm. The snippet below is illustrative of the intended shape, not the exact API of `sdk/python` (see its README):

```python
from ironhypervisor import IronHypervisor

ih = IronHypervisor("http://localhost:8080", api_key="your-key")
vm = ih.create_vm("sandbox", cpu=4, memory="8G", gpu=True)
vm.start()
vm.exec("echo 'Hello from AI agent'")
```

### Runnable examples

These compile and run today (`cargo run -p <crate> --example <name>`):

| Example | Crate | Shows |
| ------- | ----- | ----- |
| `agent_mcp_workflow` | `ih2-agent` | An agent driving a full VM lifecycle over the MCP tool surface (provision → boot → `guest.exec` → snapshot → resize → restore → teardown) with an audit log |
| `llm_tool_schemas`   | `ih2-agent` | The MCP tool registry projected into OpenAI / Anthropic / Gemini tool-use formats |
| `agent_vm_workflow`  | `ih-cli`    | Tool discovery + VM lifecycle through the typed `ToolExecutor` and agentic ontology |
| `multi_agent_orchestration` | `ih2-agent` | Multiple role-scoped agents coordinating: exclusive VM claims, role enforcement, inter-agent messaging |
| `agent_runtime` | `ih2-agent` | End-to-end agent runtime: 100 agents spawned from one warm baseline (O(1), ~100× memory density), kept isolated, calling tools, then reclaimed |
| `gpu_fabric_reservation` | `ih2-runtime` | Publishing a GPU VM class and reserving capacity with SLA tiers via `CapacityManager` |
| `agent_script` / `integrated` | `ih2-agent` | Rhai-scripted agent decision-making and agent↔device (serial/MMIO) interaction |

```bash
cargo run -p ih2-agent --example agent_mcp_workflow
```

## GUI Automation

IronHypervisor includes a desktop GUI with **semantic automation API** for AI agents:

```rust
use ih_gui::{AutomationHandle, GuiCommand, DialogType, FormType};

// Create automation handle
let (handle, receiver) = AutomationHandle::new();

// AI agent controls the GUI
handle.open_dialog(DialogType::CreateVm)?;
handle.set_field(FormType::CreateVm, "name", "ai-sandbox")?;
handle.set_field(FormType::CreateVm, "cpus", 4)?;
handle.set_field(FormType::CreateVm, "memory_mb", 8192)?;
handle.execute(GuiCommand::SubmitDialog(DialogType::CreateVm))?;
```

**Available GUI Tools (13 total):**

| Tool                           | Description                                             |
| ------------------------------ | ------------------------------------------------------- |
| `gui.navigate`                 | Navigate views (welcome, vm_details, console, settings) |
| `gui.dialog.open/close/submit` | Manage dialogs (create_vm, settings, about)             |
| `gui.vm.select`                | Select VM by id, name, or partial match                 |
| `gui.vm.action`                | VM operations (start, stop, pause, delete, console)     |
| `gui.form.set_field`           | Set form values programmatically                        |
| `gui.get_state`                | Query current GUI state                                 |

**LLM JSON Commands:**

```json
{"type":"OpenDialog","params":"create_vm"}
{"type":"SetFormField","params":{"form":"create_vm","field":"name","value":"my-vm"}}
{"type":"SubmitDialog","params":"create_vm"}
```

This semantic approach is **superior to screen-based automation** (like Anthropic Computer Use) because it is deterministic, fast, and layout-independent.

## Cryptography

Implementations of FIPS-approved classical algorithms plus the NIST
post-quantum schemes. Every classical primitive, ML-KEM and ML-DSA come from
IronCrypto (`ic-*` crates), each checked against published test vectors.
SLH-DSA is still [RustCrypto](https://github.com/RustCrypto)'s `slh-dsa`,
since IronCrypto has none yet. These are tested _algorithm_ implementations,
not a FIPS 140-3 _validated module_.

| Type             | Algorithms                                             |
| ---------------- | ------------------------------------------------------ |
| **Symmetric**    | AES-256-GCM, SHA-256/384/512, HMAC, HKDF               |
| **Asymmetric**   | RSA-2048/3072/4096, ECDSA P-256/P-384/P-521[^p521]     |
| **Post-Quantum** | ML-KEM (Kyber), ML-DSA (Dilithium), SLH-DSA (SPHINCS+) |

[^p521]: ECDSA P-521 works through IronCrypto's `ic-ec`. It did not under the
    earlier `ring` backend, which has no P-521.

## Agent Governance

An agent driving VMs is gated by two things out of the box: the capabilities on
its session, and VM ownership — a session cannot touch a VM it did not create,
and a probe for someone else’s VM is indistinguishable from one that does not
exist. Two further controls are available and off by default.

**Policy evaluation.** `McpServer::set_policy_set` installs a `PolicySet` that is
evaluated before every tool call. Capabilities say what kind of tool an agent may
use; a policy says whether *this* action, on *this* resource, is allowed right
now — denying deletion of one named VM, or destructive actions outside a
maintenance window. A denial is refused and written to the audit log, because an
unrecorded denial is the one an incident review needs. Note that `PolicySet`
denies by default: an installed set must name everything agents may do,
including tools added after it was written.

**Image admission.** `VM::set_image_registry` makes `VM::provision` refuse a boot
image the allowlist does not admit, keyed on the SHA-256 of the bytes about to be
loaded — so renaming or moving a kernel cannot change the verdict. The check runs
before the backend is asked for a partition, so a refusal costs no hypervisor
resources, and a digest that cannot be computed is a denial rather than a pass.
The API server shares one registry between `/api/v1/images` and the VMs it
creates when `enforce_image_admission` is set; that flag is off by default
because the registry enforces by default, so enabling it against an empty
catalogue refuses every boot image until images are registered and approved.

What is *not* enforced is worth stating plainly. `ih2-agent`’s `limits` module is
a toolkit that takes effect only where a caller consults it, and the MCP tool
path does not — per-session rate limiting comes from `McpConfig::rate_limit`
instead. `Sandbox` is a policy object, not OS-level containment: what keeps an
agent script off the network and filesystem is that the Rhai engine registers no
I/O at all. And `execute_script` evaluates on the host against a read-only view
of a VM; it does not run anything inside the guest.

## Sandboxes, Machines and the Control Plane

`ih2-sandboxd` runs agent sandboxes as microVMs on KVM. `ih2-control-plane` puts many nodes
behind one API with a shared Redis store. The scorecard against a hosted agent-VM service,
[docs/BOAT_PARITY.md](docs/BOAT_PARITY.md), links every claim to kept evidence or marks it
NOT VERIFIED. The highlights:

- **[Sandboxes](docs/SANDBOXES.md):** create, exec, files, pause and resume, checkpoints,
  forks, and named networks. Ports can be reached over HTTPS behind a
  [login](docs/PRIVATE_GUEST_URLS.md). Templates are built from images and Dockerfiles
  ([RUN_IMAGES.md](docs/RUN_IMAGES.md), [TOOLS_IMAGE.md](docs/TOOLS_IMAGE.md)). The `ih
  sandbox vm` CLI prints JSON on every successful command.
- **[Machines](docs/MACHINES.md):** full distribution VMs booted from a stock disk image,
  with systemd, Docker and coding agents installed at first boot. A machine can have a
  desktop, served by noVNC; a headless Chromium was
  [seen drawing it](docs/benchmarks/2026-11-15/desktop-browser-kvm/README.md) on KVM, with
  keys typed in the browser reaching the guest.
- **Access:** scoped, expiring API keys with presets
  ([API_KEY_ROTATION.md](docs/API_KEY_ROTATION.md)). Admins and team-admins can create, list
  and revoke keys through `POST/GET/DELETE /keys` (on once the control plane has a
  `--managed-key-secret-file`). Keys are checked on every request, so a
  revoke holds at once on every control plane. [Teams](docs/TEAMS.md) have viewer, member and
  team-admin roles and a member listing. SSO sign-in is supported.
  [Usage](docs/USAGE.md) is counted per sandbox, team, template or key.
- **[URL tracing](docs/URL_TRACING.md):** a suspicious URL is fetched one hop per throwaway
  microVM, with egress pinned to that hop's host. The node keeps its own record of what the
  guest tried on the network.

These are verified on Linux KVM, mostly under WSL2 with nested KVM. What is not yet
verified includes HVF on macOS, more than one node for most features, a real identity
provider, and a coding agent answering a prompt (no model key). See the scorecard's own
NOT VERIFIED notes.

## Deployment

### GPU Fabric API

IronHypervisor provides a GPU Fabric REST API for topology-aware GPU placement and fleet management:

```bash
# Query GPU topology
curl http://localhost:8080/api/v1/gpu-fabric/topology

# List fleet hosts
curl http://localhost:8080/api/v1/gpu-fabric/fleet

# Check capacity for GPU workloads
curl -X POST http://localhost:8080/api/v1/gpu-fabric/capacity/check \
  -H "Content-Type: application/json" \
  -d '{"gpu_count": 4, "min_vram_mb": 40960, "interconnect": "NvLink"}'

# Reserve GPU capacity
curl -X POST http://localhost:8080/api/v1/gpu-fabric/capacity/reserve \
  -H "Authorization: Bearer your-key" \
  -d '{"gpu_count": 8, "sla_tier": "Premium", "duration_secs": 3600}'
```

### Kubernetes / Terraform

```bash
# Kubernetes
helm install ironhypervisor ./deploy/helm/ironhypervisor \
  --set environment=production \
  --set replicaCount=3

# Terraform (AWS EKS)
cd deploy/terraform && terraform apply -var="environment=production"
```

## Performance

Crypto throughput from `crypto_bench` on an AMD Ryzen 9 9900X (64 KiB blocks).
These figures were measured when `ih2-core` ran AES-GCM and SHA on `ring`
(AES-NI hardware acceleration). `ih2-core` has since moved to IronCrypto's
`ic-*` crates and the table has not been re-measured, so treat it as the
old backend's numbers, not IronCrypto's:

| Operation           | Throughput  |
| ------------------- | ----------- |
| AES-256-GCM encrypt | ~9.0 GiB/s  |
| AES-256-GCM decrypt | ~10.1 GiB/s |
| SHA-256             | ~2.5 GiB/s  |
| SHA-512             | ~0.76 GiB/s |
| HMAC-SHA256         | ~2.3 GiB/s  |

```bash
cargo bench -p ih2-core --bench crypto_bench
```

> Numbers are hardware- and backend-dependent, and these predate the move to
> IronCrypto. Run the command above to measure the current backend on your own
> hardware. TLS also runs on IronCrypto now, through `ic-rustls`; there is no
> `ring` in the build. See `docs/FIPS.md`.

## Project Structure

```bash
crates/                  # 24 workspace members; ih1-boot, ih1-multiboot, ih2-unikernel are excluded
  ih-cli          # CLI + MCP HTTP server
  ih-gui          # Desktop GUI with AI automation API
  ih-tui          # Terminal dashboard for Type 2 VMs and sandbox VMs
  ih1-arm         # ARM64 EL2 hypervisor backend
  ih1-boot        # Type-1 bare-metal bootloader (nightly, excluded)
  ih1-core        # Type-1 bare-metal hypervisor core
  ih1-multiboot   # Boots ih1-core from a Multiboot loader (excluded)
  ih2-core        # Core engine (CPU, memory, devices, crypto)
  ih2-cpu         # CPU virtualization and instruction decoding
  ih2-gpu         # GPU virtualization (Vulkan/WebGPU, passthrough)
  ih2-net         # Networking (userspace gateway on smoltcp, TAP/TUN, virtio-net)
  ih2-agent       # AI agent interface (MCP, Rhai scripting)
  ih2-agent-proto # Framed message format between an agent unikernel and its host
  ih2-api         # REST/gRPC API server + GPU Fabric endpoints
  ih2-cli         # Standalone hypervisor CLI
  ih2-cluster     # Multi-node sandbox cluster: shared store, scheduler, stateless control plane
  ih2-context     # Context as an environment: addressable event log and confined runtime
  ih2-guest-agent # Protocol and in-guest binary for running commands in a VM over vsock
  ih2-infer       # A transformer forward pass over real weights, as a sandbox capability
  ih2-jobs        # Durable job queue: sandboxed batch work on the host
  ih2-runtime     # Fleet runtime, scheduler, GPU observability
  ih2-sandbox     # OS-level process sandboxes with honest capability reporting
  ih2-sandboxd    # Sandbox node daemon: E2B's API and envd for microVMs on one host
  ih2-swarm       # Hierarchical command graph for agent swarms
  ih2-tls         # Where IronHypervisor chooses its TLS crypto provider
  ih2-unikernel   # no_std Multiboot unikernel guest (excluded)
  ironhypervisor    # Frontdoor crate re-exporting the ih2 Type-2 stack
deploy/
  k8s/        # Kubernetes manifests
  helm/       # Helm charts
  terraform/  # Infrastructure as code
```

## Documentation

- **[Getting Started](GETTING_STARTED.md)** — Installation, prerequisites, first VM
- **[API Quickstart](docs/API_QUICKSTART.md)** — REST/gRPC API reference and examples
- **[Architecture](docs/architecture.md)** — System design and internals
- **[Deployment Guide](docs/DEPLOYMENT_GUIDE.md)** — Production deployment on Kubernetes/Terraform
- **[GPUs](docs/gpu.md)** — what GPU code exists (host-side VFIO, a software `wgpu` device) and what does not (no VM has a GPU)
- **[Guest Programming Guide](docs/GUEST_PROGRAMMING_GUIDE.md)** — Writing code for guest VMs
- **[Sandboxes](docs/SANDBOXES.md)**, **[Machines](docs/MACHINES.md)**, **[Teams](docs/TEAMS.md)**, **[API keys](docs/API_KEY_ROTATION.md)**: the sandbox node and control plane
- **[Parity scorecard](docs/BOAT_PARITY.md)**: each capability against a hosted agent-VM service, with its evidence
- **[open-daytona scorecard](docs/OPEN_DAYTONA_PARITY.md)**: against rootless gVisor sandboxes for agent RL on Slurm, and the gaps ranked
- **[Daytona API](docs/DAYTONA.md)**: point the official `daytona` SDKs (0.x and 2.x) at the control plane or a node, unmodified
- **[Agent guide & skills](AGENTS.md)**: contributor instructions for AI coding agents ([CLAUDE.md](CLAUDE.md)) and deploy/connect playbooks under `.agents/skills/`

## Troubleshooting

| Problem                         | Solution                                                                              |
| ------------------------------- | ------------------------------------------------------------------------------------- |
| `KVM not available`             | Enable VT-x/AMD-V in BIOS; `modprobe kvm_intel` or `kvm_amd`                          |
| `WHPX not found` (Windows)      | Enable "Windows Hypervisor Platform" in Windows Features                              |
| `protoc not found`              | Install protobuf compiler: `apt install protobuf-compiler` or `brew install protobuf` |
| Building `ih1-boot` fails on stable | `ih1-boot` needs nightly and `-Zbuild-std`; it is excluded from the workspace, so `cargo check --workspace` does not touch it. See CI's `ih1-check`/`ih1-clippy` jobs for the pinned-nightly invocation |
| Permission denied on `/dev/kvm` | Add user to kvm group: `sudo usermod -aG kvm $USER`                                   |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, coding standards, and PR process.

## License

This project is dual-licensed:

- **AGPL-3.0** (GNU Affero General Public License v3) — free and open source with strong copyleft. See [LICENSE](LICENSE).
- **Commercial License** — available for use without AGPL obligations. See [LICENSE-COMMERCIAL](LICENSE-COMMERCIAL).

For commercial licensing inquiries, contact
[licensing@nervosys.ai](mailto:licensing@nervosys.ai).
