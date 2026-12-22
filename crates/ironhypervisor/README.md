# ironhypervisor

The frontdoor crate for [**IronHypervisor**](https://github.com/nervosys/IronHypervisor) —
a high-performance hypervisor framework with first-class AI-agent support.

This crate re-exports the Type-2 (hosted) `ih2` stack under stable module paths, so
you can depend on one crate instead of wiring up each component:

```toml
[dependencies]
ironhypervisor = "1.1"
```

```rust
use ironhypervisor::{core, agent, runtime, api};
```

| Module | Crate | Role |
|---|---|---|
| `core`    | [`ih2-core`](https://crates.io/crates/ih2-core)       | VM lifecycle, memory, hypervisor backends (KVM / WHPX / HVF) |
| `cpu`     | [`ih2-cpu`](https://crates.io/crates/ih2-cpu)         | vCPU execution and exit handling |
| `gpu`     | [`ih2-gpu`](https://crates.io/crates/ih2-gpu)         | GPU acceleration (WGPU compute, virtio-gpu, passthrough) |
| `net`     | [`ih2-net`](https://crates.io/crates/ih2-net)         | Virtual networking |
| `agent`   | [`ih2-agent`](https://crates.io/crates/ih2-agent)     | MCP tool registry and agent control plane |
| `runtime` | [`ih2-runtime`](https://crates.io/crates/ih2-runtime) | Orchestration |
| `api`     | [`ih2-api`](https://crates.io/crates/ih2-api)         | Agentic HTTP/gRPC API and tool ontology |

The bare-metal Type-1 (`ih1-*`) crates and the `ih-cli` / `ih2-cli` binaries are
published separately and are not part of this facade.

## License

Licensed `AGPL-3.0-only OR LicenseRef-Commercial` — AGPLv3 for open-source use, with
a commercial license available. See the [repository](https://github.com/nervosys/IronHypervisor).
