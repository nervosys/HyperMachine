# IronHypervisor

<div class="hero">
<h2>Agentic Hypervisors for Autonomous AI Systems</h2>
</div>

[![CI](https://github.com/nervosys/IronHypervisor/actions/workflows/ci.yml/badge.svg)](https://github.com/nervosys/IronHypervisor/actions)
[![License](https://img.shields.io/badge/license-AGPL--3.0--only%20OR%20Commercial-blue.svg)](https://github.com/nervosys/IronHypervisor/blob/master/LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.95%2B-orange.svg)](https://www.rust-lang.org)

**IronHypervisor** is a high-performance hypervisor framework written in Rust with first-class AI agent support. It provides both Type-1 (bare-metal) and Type-2 (hosted) virtualization modes.

## Key Features

| Category        | Capabilities                                                                 |
| --------------- | ---------------------------------------------------------------------------- |
| **Performance** | Zero-copy memory, JIT compilation, hardware GPU virtualization               |
| **Networking**  | Full TCP/IP stack, TAP/TUN, gRPC/REST APIs, distributed orchestration        |
| **GPU**         | Vulkan/WebGPU, passthrough, virtual GPU, CUDA/OpenCL                         |
| **AI-First**    | MCP server, scriptable API, WASM plugins, LLM tool formats                   |
| **GUI**         | Desktop app, AI-driven automation, semantic control API                      |
| **Security**    | FIPS-approved algorithms (TLS validated in the `fips` build), seccomp filtering, capability-based access, audit logging |

## Why IronHypervisor?

### Built for AI Agents

IronHypervisor is designed from the ground up for AI agent orchestration:

- **Model Context Protocol (MCP)** server exposes all VM operations as tools
- **Native LLM tool formats** for OpenAI, Anthropic Claude, and Google Gemini
- **Semantic GUI automation** allows AI to control the desktop app programmatically
- **Python SDK** for easy integration with AI frameworks

### High Performance

- Written in Rust for memory safety and zero-cost abstractions
- Hardware-accelerated virtualization (KVM, WHPX, HVF)
- Zero-copy memory operations
- GPU passthrough and virtual GPU support

### Production Ready

- FIPS-approved algorithms; TLS runs on a FIPS 140-3 validated module only in the `fips` build (see docs/FIPS.md)
- Comprehensive audit logging
- Kubernetes and Terraform deployment support
- REST and gRPC APIs

## Quick Example

```bash
# Create and run a VM
ih t2 create --name ai-sandbox --cpu 4 --memory 8G --gpu
ih t2 start ai-sandbox

# Start MCP server for AI agents
ih mcp serve --api-key "your-key"
```

```python
from ironhypervisor import IronHypervisor

ih = IronHypervisor("http://localhost:8080", api_key="your-key")
vm = ih.create_vm("sandbox", cpu=4, memory="8G", gpu=True)
vm.start()
vm.exec("echo 'Hello from AI agent'")
```

## Get Started

- **[Installation](./getting-started/installation.md)** - Install IronHypervisor on your system
- **[Quick Start](./getting-started/quick-start.md)** - Create your first VM in minutes
- **[AI Integration](./ai/overview.md)** - Connect AI agents to IronHypervisor

## Architecture

```
+---------------------------------------------------------+
|                   AI Agent Interface                     |
|            (MCP Server - OpenAI/Claude/Gemini)          |
+---------------------------------------------------------+
|                    Remote API Layer                      |
|                  (gRPC - REST - WebSocket)              |
+-------------+-------------+-------------+----------------+
|     CPU     |     GPU     |   Network   |     Memory     |
|  Emulation  |   Vulkan    |   TAP/TUN   |   Management   |
+-------------+-------------+-------------+----------------+
|                     IronHypervisor Core                    |
|         IH2 (KVM/WHPX/HVF) - IH1 (VMX/SVM bare-metal)  |
+---------------------------------------------------------+
```

## License

IronHypervisor is dual-licensed under the GNU Affero General Public License v3 (AGPL-3.0) or a
commercial license (proprietary use). See [LICENSE](LICENSE) and [LICENSE-COMMERCIAL](LICENSE-COMMERCIAL).
