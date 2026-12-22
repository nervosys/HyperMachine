//! # IronHypervisor
//!
//! The frontdoor crate for the [IronHypervisor](https://github.com/nervosys/IronHypervisor)
//! hypervisor framework — a high-performance hypervisor with first-class AI-agent
//! support. It re-exports the Type-2 (hosted) `ih2` stack under stable module
//! paths so you can depend on a single crate instead of wiring up each component:
//!
//! ```toml
//! [dependencies]
//! ironhypervisor = "1.1"
//! ```
//!
//! ## Layout
//!
//! | Module | Crate | Role |
//! |---|---|---|
//! | [`core`]    | `ih2-core`    | VM lifecycle, memory, and the hypervisor backend abstraction (KVM / WHPX / HVF) |
//! | [`cpu`]     | `ih2-cpu`     | vCPU execution and instruction/exit handling |
//! | [`gpu`]     | `ih2-gpu`     | GPU acceleration (WGPU compute, virtio-gpu, passthrough) |
//! | [`net`]     | `ih2-net`     | Virtual networking |
//! | [`agent`]   | `ih2-agent`   | MCP tool registry and the agent control plane |
//! | [`runtime`] | `ih2-runtime` | Orchestration tying the stack together |
//! | [`api`]     | `ih2-api`     | The agentic HTTP/gRPC API and tool ontology |
//!
//! Each module is the corresponding crate re-exported verbatim; see that crate's
//! own documentation for details. The bare-metal Type-1 (`ih1-*`) crates and the
//! `ih-cli` / `ih2-cli` binaries are published separately and are not part of this
//! facade.

#![forbid(unsafe_code)]

pub use ih2_agent as agent;
pub use ih2_api as api;
pub use ih2_core as core;
pub use ih2_cpu as cpu;
pub use ih2_gpu as gpu;
pub use ih2_net as net;
pub use ih2_runtime as runtime;

/// The IronHypervisor framework version (matches the workspace release).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
