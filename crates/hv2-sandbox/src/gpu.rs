//! GPU sandbox backend fronting GCPU's standalone sandbox runtime
//! (`libsbx_sandbox_gpu.so` / `gcpu_sandbox_serve.py`).
//!
//! # Core Invariant (Same Rule as the Rest of `hv2-sandbox`)
//!
//! **Never silently drop a control or fabricate Linux namespace controls on a
//! GPU backend.** [`GpuSandbox`] probes for Linux x86-64 + NVIDIA CUDA + CUDA
//! MPS + GCPU standalone worker + single-tenant/MIG trust domain at runtime
//! (or verifies an explicitly configured authenticated Linux GCPU worker) and
//! returns [`SandboxError::Unsupported`] verbatim on Windows WDDM, WSL2,
//! non-x86-64 hosts, or when CUDA MPS / GCPU is unavailable.
//!
//! On Windows, probing is purely passive (`cfg!(windows)`) and never opens or
//! queries any local GPU device, preserving live inference / desktop GPUs.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::{
    Control, Controls, OutputStream, RunIo, Sandbox, SandboxCommand, SandboxError, SandboxOutput,
    SandboxSpec,
};

/// Maximum HTTP response payload accepted from a GCPU worker (16 MiB).
const MAX_HTTP_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(60);

/// How HyperMachine reaches GCPU's standalone sandbox server
/// (`gcpu_sandbox_serve.py` / `libsbx_sandbox_gpu.so`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GcpuTransportConfig {
    /// Local Unix domain socket on Linux (`GCPU_SANDBOX_SOCKET`).
    UnixSocket {
        path: PathBuf,
        bearer_token: Option<String>,
    },
    /// Loopback HTTP (`127.0.0.1` / `[::1]`) for local worker or tests.
    LoopbackHttp {
        addr: SocketAddr,
        bearer_token: Option<String>,
    },
    /// Verified remote Linux GCPU worker over authenticated TLS.
    RemoteHttps {
        host: String,
        port: u16,
        bearer_token: String,
        ca_pem: Option<Vec<u8>>,
    },
}

impl GcpuTransportConfig {
    /// Parse an endpoint specification into a validated transport config.
    ///
    /// Refuses unauthenticated non-loopback HTTP endpoints rather than allowing
    /// unencrypted remote GPU sandbox execution.
    pub fn from_endpoint_str(
        endpoint: &str,
        bearer_token: Option<String>,
    ) -> Result<Self, SandboxError> {
        let trimmed = endpoint.trim();
        if trimmed.is_empty() {
            return Err(SandboxError::InvalidSpec(
                "GCPU endpoint must not be empty".to_string(),
            ));
        }

        if let Some(sock) = trimmed.strip_prefix("unix://") {
            if sock.is_empty() {
                return Err(SandboxError::InvalidSpec(
                    "unix:// endpoint must name a socket path".to_string(),
                ));
            }
            return Ok(Self::UnixSocket {
                path: PathBuf::from(sock),
                bearer_token,
            });
        }

        if trimmed.starts_with('/') {
            return Ok(Self::UnixSocket {
                path: PathBuf::from(trimmed),
                bearer_token,
            });
        }

        if let Some(rest) = trimmed.strip_prefix("http://") {
            let host_port = rest.split('/').next().unwrap_or(rest);
            let addr = resolve_loopback_addr(host_port)?;
            return Ok(Self::LoopbackHttp { addr, bearer_token });
        }

        if let Some(rest) = trimmed.strip_prefix("https://") {
            let host_port = rest.split('/').next().unwrap_or(rest);
            let (host, port) = split_host_port(host_port, 443)?;
            let token = bearer_token
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| {
                    SandboxError::InvalidSpec(
                        "remote HTTPS GCPU worker requires a non-empty bearer token".to_string(),
                    )
                })?;
            return Ok(Self::RemoteHttps {
                host,
                port,
                bearer_token: token,
                ca_pem: None,
            });
        }

        Err(SandboxError::InvalidSpec(format!(
            "unsupported GCPU endpoint {endpoint:?}; expected unix://PATH, http://127.0.0.1:PORT, or https://HOST:PORT"
        )))
    }
}

fn split_host_port(host_port: &str, default_port: u16) -> Result<(String, u16), SandboxError> {
    if host_port.is_empty() {
        return Err(SandboxError::InvalidSpec(
            "endpoint host must not be empty".to_string(),
        ));
    }
    if let Some(bracketed) = host_port.strip_prefix('[') {
        let Some((host, rest)) = bracketed.split_once(']') else {
            return Err(SandboxError::InvalidSpec(format!(
                "malformed IPv6 host in {host_port:?}"
            )));
        };
        let port = if let Some(p) = rest.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| SandboxError::InvalidSpec(format!("invalid port in {host_port:?}")))?
        } else if rest.is_empty() {
            default_port
        } else {
            return Err(SandboxError::InvalidSpec(format!(
                "unexpected suffix in {host_port:?}"
            )));
        };
        return Ok((host.to_string(), port));
    }
    if let Some((host, port_str)) = host_port.rsplit_once(':') {
        let port = port_str
            .parse::<u16>()
            .map_err(|_| SandboxError::InvalidSpec(format!("invalid port in {host_port:?}")))?;
        if host.is_empty() {
            return Err(SandboxError::InvalidSpec(format!(
                "missing host in {host_port:?}"
            )));
        }
        return Ok((host.to_string(), port));
    }
    Ok((host_port.to_string(), default_port))
}

fn resolve_loopback_addr(host_port: &str) -> Result<SocketAddr, SandboxError> {
    let (host, port) = split_host_port(host_port, 80)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !ip.is_loopback() {
            return Err(SandboxError::InvalidSpec(format!(
                "plaintext http:// GCPU transport is restricted to loopback addresses; use https:// with bearer authentication for {host}"
            )));
        }
        return Ok(SocketAddr::new(ip, port));
    }
    if host.eq_ignore_ascii_case("localhost") {
        let resolved = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|e| SandboxError::Runtime(format!("resolving {host}:{port}: {e}")))?
            .find(|a| a.ip().is_loopback())
            .ok_or_else(|| {
                SandboxError::InvalidSpec(format!(
                    "host {host:?} did not resolve to a loopback address"
                ))
            })?;
        return Ok(resolved);
    }
    Err(SandboxError::InvalidSpec(format!(
        "plaintext http:// GCPU transport is restricted to loopback addresses; use https:// with bearer authentication for {host}"
    )))
}

/// GPU device metadata reported by a probed GCPU worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuDeviceInfo {
    /// Device identifier (e.g. `"gpu-0"` or `"GPU-..."`).
    pub device_id: String,
    /// GPU model name (e.g. `"NVIDIA A100-SXM4-80GB"`).
    pub model: String,
    /// Target SM architecture (e.g. `"sm_80"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// NVIDIA driver version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_version: Option<String>,
    /// CUDA toolkit / runtime version (e.g. `"12.8"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cuda_version: Option<String>,
    /// Optional MIG slice identifier when GPU is MIG-partitioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mig_slice_id: Option<String>,
    /// Total VRAM on the device/slice in MiB.
    #[serde(default)]
    pub vram_total_mib: u64,
    /// Free sandbox VRAM in MiB.
    #[serde(default)]
    pub sandbox_vram_free_mib: u64,
    /// Whether CUDA MPS is active on this device.
    #[serde(default)]
    pub mps_available: bool,
    /// Active tenant principal bound to this GPU trust domain (`X-Tenant-Id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_domain_tenant_id: Option<String>,
}

/// Runtime capability probe result for [`GpuSandbox`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuHostProbe {
    /// Target OS reported by the probe (must be `"linux"` for native GCPU).
    pub os: String,
    /// Target CPU architecture reported by the probe (must be `"x86_64"`).
    pub arch: String,
    /// Whether the Linux host is running inside WSL2 (which lacks CUDA MPS).
    pub is_wsl2: bool,
    /// Whether an NVIDIA CUDA driver >= 12.8 was detected.
    pub cuda_driver_available: bool,
    /// Detected CUDA version string, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cuda_version: Option<String>,
    /// Whether `nvidia-cuda-mps-control` / MPS pipe is active.
    pub mps_available: bool,
    /// Whether GCPU (`libsbx_sandbox_gpu.so` / `gcpu_sandbox_serve.py`) is reachable.
    pub gcpu_runtime_available: bool,
    /// Whether GCPU `--cc-explicit` HBM-only enclave (`/v1/cc/*`) is supported.
    pub cc_explicit_available: bool,
    /// Whether 1-tenant-per-context / MIG trust-domain isolation is active.
    pub trust_domain_isolated: bool,
    /// Active trust-domain conflict message if another tenant holds this non-MIG GPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_domain_conflict: Option<String>,
    /// Probed device metadata, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<GpuDeviceInfo>,
    /// True when validated against a verified remote Linux x86-64 GCPU worker.
    pub remote_verified: bool,
    /// Explicit refusal reason when the platform or runtime cannot run GCPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

impl GpuHostProbe {
    /// Probe the local host passively for GCPU sandbox support.
    #[must_use]
    pub fn probe_local() -> Self {
        probe_local_host().0
    }

    /// Whether the probed host/worker is Linux x86-64 without WSL2.
    #[must_use]
    pub fn platform_supported(&self) -> bool {
        self.os == "linux" && self.arch == "x86_64" && !self.is_wsl2
    }

    /// Whether all core prerequisites to execute a GCPU GPU sandbox hold.
    #[must_use]
    pub fn is_executable(&self) -> bool {
        self.platform_supported()
            && self.cuda_driver_available
            && self.mps_available
            && self.gcpu_runtime_available
    }

    /// Actionable reason why GPU sandbox execution is unsupported here.
    #[must_use]
    pub fn refusal_summary(&self) -> String {
        if let Some(reason) = &self.failure_reason {
            return reason.clone();
        }
        if self.os == "windows" {
            return "GCPU CUDA MPS sandboxing is unsupported on Windows WDDM: requires bare-metal Linux x86-64 with CUDA 12.8+, POSIX /dev/shm, SIGSTOP, and nvidia-cuda-mps-control (or connect to a verified remote Linux GCPU worker)"
                .to_string();
        }
        if self.is_wsl2 {
            return "GCPU CUDA MPS sandboxing is unsupported under WSL2: WSL2 does not support NVIDIA CUDA MPS; requires bare-metal Linux x86-64 or a HyperMachine Linux VM with VFIO GPU passthrough"
                .to_string();
        }
        if !self.platform_supported() {
            return format!(
                "GCPU CUDA MPS sandboxing requires Linux x86-64, not {} / {}",
                self.os, self.arch
            );
        }
        if !self.cuda_driver_available {
            return "NVIDIA CUDA 12.8+ driver (/dev/nvidiactl) is not available on this host"
                .to_string();
        }
        if !self.mps_available {
            return "NVIDIA CUDA MPS is not active on this host (missing nvidia-cuda-mps-control / CUDA_MPS_PIPE_DIRECTORY)"
                .to_string();
        }
        if !self.gcpu_runtime_available {
            return "GCPU standalone GPU sandbox server (gcpu_sandbox_serve.py / libsbx_sandbox_gpu.so) is not configured or reachable"
                .to_string();
        }
        "GPU sandbox backend is unavailable".to_string()
    }
}

/// Capabilities payload returned by GCPU's `GET /v1/sandbox/capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuCapabilitiesResponse {
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub is_wsl2: bool,
    #[serde(default)]
    pub cuda_driver_available: bool,
    #[serde(default)]
    pub cuda_version: Option<String>,
    #[serde(default)]
    pub mps_available: bool,
    #[serde(default)]
    pub cc_explicit_available: bool,
    #[serde(default)]
    pub trust_domain_isolated: bool,
    #[serde(default)]
    pub trust_domain_conflict: Option<String>,
    #[serde(default)]
    pub device: Option<GpuDeviceInfo>,
}

/// Request to O(1) CoW fork a GPU VRAM sandbox (`POST /v1/sandbox/fork`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuForkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_arena_bytes: Option<u64>,
    #[serde(default)]
    pub no_host_network: bool,
    #[serde(default)]
    pub encrypted_enclave: bool,
}

/// Result from `POST /v1/sandbox/fork`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuForkResult {
    pub sandbox_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub cow_overlay_bytes: u64,
    #[serde(default)]
    pub fork_latency_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<GpuDeviceInfo>,
}

/// Request to execute a command inside a GPU sandbox (`POST /v1/sandbox/exec`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuExecRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_arena_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default)]
    pub no_host_network: bool,
    #[serde(default)]
    pub encrypted_enclave: bool,
    #[serde(default)]
    pub trust_domain_isolated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
}

/// Request to launch an assembled `.cubin` kernel (`POST /v1/sandbox/cubin`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuCubinExecRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    pub cubin_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cubin_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    pub grid: [u32; 3],
    pub block: [u32; 3],
    #[serde(default)]
    pub shared_mem_bytes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_arena_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default)]
    pub no_host_network: bool,
    #[serde(default)]
    pub encrypted_enclave: bool,
    #[serde(default)]
    pub trust_domain_isolated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
}

/// Result returned by GCPU `/v1/sandbox/exec` and `/v1/sandbox/cubin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuExecResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    #[serde(default)]
    pub killed_by: Option<String>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub stdout_b64: Option<String>,
    #[serde(default)]
    pub stderr_b64: Option<String>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<GpuDeviceInfo>,
}

/// Request for host-git-free CoW VRAM VFS diff (`POST /v1/sandbox/diff`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuDiffRequest {
    pub sandbox_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sandbox_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default = "default_true")]
    pub include_patch: bool,
}

fn default_true() -> bool {
    true
}

/// Result from `POST /v1/sandbox/diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuDiffResult {
    pub sandbox_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sandbox_id: Option<String>,
    #[serde(default)]
    pub added: Vec<String>,
    #[serde(default)]
    pub modified: Vec<String>,
    #[serde(default)]
    pub deleted: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    #[serde(default)]
    pub diff_latency_ms: u64,
}

/// Request to seal plaintext inside GCPU's HBM-only `--cc-explicit` enclave
/// (`POST /v1/cc/seal`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuEnclaveSealRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    pub plaintext_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aad_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
}

/// Sealed ciphertext envelope returned by `POST /v1/cc/seal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuEnclaveSealResult {
    pub key_id: String,
    pub nonce: String,
    pub ciphertext_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_b64: Option<String>,
    #[serde(default = "default_enclave_alg")]
    pub algorithm: String,
    #[serde(default)]
    pub hbm_zero_host_plaintext: bool,
}

fn default_enclave_alg() -> String {
    "X25519+HKDF-SHA256+ChaCha20-Poly1305".to_string()
}

/// Request to unseal an envelope inside GCPU's `--cc-explicit` enclave
/// (`POST /v1/cc/unseal`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuEnclaveUnsealRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    pub key_id: String,
    pub nonce: String,
    pub ciphertext_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aad_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
}

/// Unsealed plaintext returned by `POST /v1/cc/unseal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpuEnclaveUnsealResult {
    pub plaintext_b64: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub hbm_zero_host_plaintext: bool,
}

/// Telemetry captured from the latest [`GpuSandbox::run`] / [`GpuSandbox::run_with`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuSandboxRunTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<GpuDeviceInfo>,
}

/// Synchronous HTTP/1.1 client for GCPU's standalone server
/// (`gcpu_sandbox_serve.py` / `libsbx_sandbox_gpu.so`).
#[derive(Debug, Clone)]
pub struct GcpuClient {
    transport: GcpuTransportConfig,
}

impl GcpuClient {
    /// Create a client targeting `transport`.
    pub fn new(transport: GcpuTransportConfig) -> Result<Self, SandboxError> {
        match &transport {
            GcpuTransportConfig::LoopbackHttp { addr, .. } if !addr.ip().is_loopback() => {
                return Err(SandboxError::InvalidSpec(format!(
                    "plaintext http:// GCPU transport requires a loopback address, got {addr}"
                )));
            }
            GcpuTransportConfig::RemoteHttps {
                host, bearer_token, ..
            } => {
                if host.trim().is_empty() {
                    return Err(SandboxError::InvalidSpec(
                        "remote HTTPS host must not be empty".to_string(),
                    ));
                }
                if bearer_token.trim().is_empty() {
                    return Err(SandboxError::InvalidSpec(
                        "remote HTTPS GCPU transport requires a non-empty bearer token".to_string(),
                    ));
                }
            }
            _ => {}
        }
        Ok(Self { transport })
    }

    /// The configured transport.
    pub fn transport(&self) -> &GcpuTransportConfig {
        &self.transport
    }

    /// Probe `/v1/sandbox/capabilities`.
    pub fn capabilities(&self) -> Result<GcpuCapabilitiesResponse, SandboxError> {
        self.request_json("GET", "/v1/sandbox/capabilities", None, None)
    }

    /// O(1) CoW fork (`POST /v1/sandbox/fork`).
    pub fn fork(&self, req: &GcpuForkRequest) -> Result<GcpuForkResult, SandboxError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| SandboxError::Runtime(format!("serialize GCPU fork request: {e}")))?;
        self.request_json(
            "POST",
            "/v1/sandbox/fork",
            Some(&body),
            req.tenant_id.as_deref(),
        )
    }

    /// Execute a program inside a GPU sandbox (`POST /v1/sandbox/exec`).
    pub fn exec(&self, req: &GcpuExecRequest) -> Result<GcpuExecResult, SandboxError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| SandboxError::Runtime(format!("serialize GCPU exec request: {e}")))?;
        self.request_json(
            "POST",
            "/v1/sandbox/exec",
            Some(&body),
            req.tenant_id.as_deref(),
        )
    }

    /// Execute an assembled `.cubin` kernel (`POST /v1/sandbox/cubin`).
    pub fn exec_cubin(&self, req: &GcpuCubinExecRequest) -> Result<GcpuExecResult, SandboxError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| SandboxError::Runtime(format!("serialize GCPU cubin request: {e}")))?;
        self.request_json(
            "POST",
            "/v1/sandbox/cubin",
            Some(&body),
            req.tenant_id.as_deref(),
        )
    }

    /// Compute a host-git-free CoW VRAM VFS diff (`POST /v1/sandbox/diff`).
    pub fn diff(&self, req: &GcpuDiffRequest) -> Result<GcpuDiffResult, SandboxError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| SandboxError::Runtime(format!("serialize GCPU diff request: {e}")))?;
        self.request_json(
            "POST",
            "/v1/sandbox/diff",
            Some(&body),
            req.tenant_id.as_deref(),
        )
    }

    /// Seal plaintext inside GCPU's HBM-only `--cc-explicit` enclave (`POST /v1/cc/seal`).
    pub fn enclave_seal(
        &self,
        req: &GcpuEnclaveSealRequest,
    ) -> Result<GcpuEnclaveSealResult, SandboxError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| SandboxError::Runtime(format!("serialize GCPU enclave seal: {e}")))?;
        self.request_json("POST", "/v1/cc/seal", Some(&body), req.tenant_id.as_deref())
    }

    /// Unseal ciphertext inside GCPU's HBM-only `--cc-explicit` enclave (`POST /v1/cc/unseal`).
    pub fn enclave_unseal(
        &self,
        req: &GcpuEnclaveUnsealRequest,
    ) -> Result<GcpuEnclaveUnsealResult, SandboxError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| SandboxError::Runtime(format!("serialize GCPU enclave unseal: {e}")))?;
        self.request_json(
            "POST",
            "/v1/cc/unseal",
            Some(&body),
            req.tenant_id.as_deref(),
        )
    }

    /// Destroy a GCPU CoW sandbox (`DELETE /v1/sandbox/{id}`).
    pub fn destroy(&self, sandbox_id: &str, tenant_id: Option<&str>) -> Result<(), SandboxError> {
        // Part of the path: an id that could add a segment (`/`, `..`) or
        // end the request line would reach another sandbox.
        if sandbox_id.is_empty()
            || sandbox_id == "."
            || sandbox_id == ".."
            || !sandbox_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(SandboxError::InvalidSpec(format!(
                "GCPU sandbox id {sandbox_id:?}: letters, digits, `-`, `_` and `.` only"
            )));
        }
        let path = format!("/v1/sandbox/{sandbox_id}");
        let _: serde_json::Value = self.request_json("DELETE", &path, None, tenant_id)?;
        Ok(())
    }

    fn request_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        tenant_id: Option<&str>,
    ) -> Result<T, SandboxError> {
        let (host_header, bearer) = match &self.transport {
            GcpuTransportConfig::UnixSocket { bearer_token, .. } => {
                ("localhost".to_string(), bearer_token.as_deref())
            }
            GcpuTransportConfig::LoopbackHttp { addr, bearer_token } => {
                (addr.to_string(), bearer_token.as_deref())
            }
            GcpuTransportConfig::RemoteHttps {
                host,
                port,
                bearer_token,
                ..
            } => (format!("{host}:{port}"), Some(bearer_token.as_str())),
        };

        // Each goes into the request's head: a CR or LF in one would end its
        // line and let it add headers (a second `X-Tenant-Id`, say) or a
        // request of its own.
        for (what, value) in [
            ("path", Some(path)),
            ("bearer token", bearer),
            ("tenant id", tenant_id),
            ("host", Some(host_header.as_str())),
        ] {
            if value.is_some_and(|v| v.bytes().any(|b| b.is_ascii_control())) {
                return Err(SandboxError::InvalidSpec(format!(
                    "GCPU request {what} holds a control character"
                )));
            }
        }

        let payload = body.unwrap_or(&[]);
        let mut req_bytes = Vec::with_capacity(256 + payload.len());
        write!(
            req_bytes,
            "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n"
        )
        .map_err(|e| SandboxError::Runtime(format!("format HTTP request: {e}")))?;
        if let Some(token) = bearer.filter(|t| !t.trim().is_empty()) {
            write!(req_bytes, "Authorization: Bearer {token}\r\n")
                .map_err(|e| SandboxError::Runtime(format!("format auth header: {e}")))?;
        }
        if let Some(tenant) = tenant_id.filter(|t| !t.trim().is_empty()) {
            write!(req_bytes, "X-Tenant-Id: {tenant}\r\n")
                .map_err(|e| SandboxError::Runtime(format!("format tenant header: {e}")))?;
        }
        if body.is_some() {
            write!(
                req_bytes,
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            )
            .map_err(|e| SandboxError::Runtime(format!("format body headers: {e}")))?;
        }
        req_bytes.extend_from_slice(b"\r\n");
        req_bytes.extend_from_slice(payload);

        let raw_response = self.exchange(&req_bytes)?;
        let (status, resp_body) = parse_http_response(&raw_response)?;

        if !(200..300).contains(&status) {
            return Err(map_gcpu_http_error(status, &resp_body));
        }

        serde_json::from_slice(&resp_body).map_err(|e| {
            SandboxError::Runtime(format!("invalid JSON from GCPU worker ({status}): {e}"))
        })
    }

    fn exchange(&self, req_bytes: &[u8]) -> Result<Vec<u8>, SandboxError> {
        match &self.transport {
            GcpuTransportConfig::UnixSocket { path, .. } => {
                #[cfg(unix)]
                {
                    use std::os::unix::net::UnixStream;
                    let mut stream = UnixStream::connect(path).map_err(|e| {
                        SandboxError::Runtime(format!(
                            "connecting to GCPU Unix socket {}: {e}",
                            path.display()
                        ))
                    })?;
                    let _ = stream.set_read_timeout(Some(DEFAULT_IO_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(DEFAULT_CONNECT_TIMEOUT));
                    send_and_read(&mut stream, req_bytes)
                }
                #[cfg(not(unix))]
                {
                    Err(SandboxError::Unsupported {
                        controls: vec![format!(
                            "Unix domain socket GCPU transport ({}) is unavailable on {}",
                            path.display(),
                            std::env::consts::OS
                        )],
                    })
                }
            }
            GcpuTransportConfig::LoopbackHttp { addr, .. } => {
                let mut stream = TcpStream::connect_timeout(addr, DEFAULT_CONNECT_TIMEOUT)
                    .map_err(|e| {
                        SandboxError::Runtime(format!("connecting to GCPU worker at {addr}: {e}"))
                    })?;
                let _ = stream.set_read_timeout(Some(DEFAULT_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(DEFAULT_CONNECT_TIMEOUT));
                send_and_read(&mut stream, req_bytes)
            }
            GcpuTransportConfig::RemoteHttps {
                host, port, ca_pem, ..
            } => {
                let addrs: Vec<SocketAddr> = (host.as_str(), *port)
                    .to_socket_addrs()
                    .map_err(|e| {
                        SandboxError::Runtime(format!("resolving GCPU worker {host}:{port}: {e}"))
                    })?
                    .collect();
                let addr = addrs.first().copied().ok_or_else(|| {
                    SandboxError::Runtime(format!("no addresses resolved for {host}:{port}"))
                })?;
                let tcp =
                    TcpStream::connect_timeout(&addr, DEFAULT_CONNECT_TIMEOUT).map_err(|e| {
                        SandboxError::Runtime(format!(
                            "connecting to GCPU worker at {host}:{port}: {e}"
                        ))
                    })?;
                let _ = tcp.set_read_timeout(Some(DEFAULT_IO_TIMEOUT));
                let _ = tcp.set_write_timeout(Some(DEFAULT_CONNECT_TIMEOUT));

                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                if let Some(pem) = ca_pem {
                    use rustls::pki_types::{pem::PemObject, CertificateDer};
                    for cert in CertificateDer::pem_slice_iter(pem) {
                        let cert = cert.map_err(|e| {
                            SandboxError::InvalidSpec(format!("invalid GCPU CA certificate: {e}"))
                        })?;
                        roots.add(cert).map_err(|e| {
                            SandboxError::InvalidSpec(format!("adding GCPU CA certificate: {e}"))
                        })?;
                    }
                }
                let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .map_err(|e| SandboxError::Runtime(format!("TLS config: {e}")))?
                .with_root_certificates(roots)
                .with_no_client_auth();
                let server_name =
                    rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| {
                        SandboxError::InvalidSpec(format!("TLS server name {host:?}: {e}"))
                    })?;
                let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
                    .map_err(|e| SandboxError::Runtime(format!("TLS handshake init: {e}")))?;
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                send_and_read(&mut tls, req_bytes)
            }
        }
    }
}

fn send_and_read(
    stream: &mut (impl Read + Write),
    req_bytes: &[u8],
) -> Result<Vec<u8>, SandboxError> {
    stream
        .write_all(req_bytes)
        .map_err(|e| SandboxError::Runtime(format!("writing GCPU request: {e}")))?;
    stream
        .flush()
        .map_err(|e| SandboxError::Runtime(format!("flushing GCPU request: {e}")))?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > MAX_HTTP_RESPONSE_BYTES {
                    return Err(SandboxError::Runtime(format!(
                        "GCPU worker response exceeded {MAX_HTTP_RESPONSE_BYTES} byte limit"
                    )));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(SandboxError::Runtime(format!("reading GCPU response: {e}")));
            }
        }
    }
    Ok(buf)
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), SandboxError> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| SandboxError::Runtime("malformed HTTP response from GCPU worker".into()))?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|e| SandboxError::Runtime(format!("non-UTF8 HTTP headers from GCPU: {e}")))?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| SandboxError::Runtime("empty HTTP response from GCPU".into()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| {
            SandboxError::Runtime(format!(
                "invalid HTTP status line from GCPU: {status_line:?}"
            ))
        })?;

    let mut is_chunked = false;
    let mut content_length = None;
    for line in lines {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            is_chunked = true;
        } else if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = Some(value.trim().parse::<usize>().map_err(|_| {
                SandboxError::Runtime(format!("invalid Content-Length from GCPU: {line:?}"))
            })?);
        }
    }

    let body = &raw[header_end + 4..];
    if !is_chunked {
        // The connection is closed after one response, so a body shorter
        // than it said was cut off: refused rather than read as whole.
        return match content_length {
            Some(len) if body.len() < len => Err(SandboxError::Runtime(format!(
                "truncated HTTP body from GCPU ({} of {len} bytes)",
                body.len()
            ))),
            Some(len) => Ok((status, body[..len].to_vec())),
            None => Ok((status, body.to_vec())),
        };
    }
    decode_chunked_body(body).map(|b| (status, b))
}

/// A chunked body, whole: one that ends before its zero-length last chunk
/// is refused as truncated, never returned as if it were complete.
fn decode_chunked_body(mut data: &[u8]) -> Result<Vec<u8>, SandboxError> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else {
            return Err(SandboxError::Runtime(
                "truncated chunked HTTP body from GCPU (no last chunk)".into(),
            ));
        };
        let size_line = std::str::from_utf8(&data[..pos])
            .map_err(|e| SandboxError::Runtime(format!("malformed chunked response: {e}")))?;
        let hex_len = size_line.split(';').next().unwrap_or(size_line).trim();
        let len = usize::from_str_radix(hex_len, 16)
            .map_err(|e| SandboxError::Runtime(format!("malformed chunk size {hex_len:?}: {e}")))?;
        data = &data[pos + 2..];
        if len == 0 {
            break;
        }
        if data.len() < len {
            return Err(SandboxError::Runtime(
                "truncated chunked HTTP body from GCPU".into(),
            ));
        }
        out.extend_from_slice(&data[..len]);
        data = &data[len..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct GcpuErrorBody {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

fn map_gcpu_http_error(status: u16, body: &[u8]) -> SandboxError {
    if let Ok(parsed) = serde_json::from_slice::<GcpuErrorBody>(body) {
        let (kind, msg) = if let Some(serde_json::Value::Object(obj)) = parsed.error {
            (
                obj.get("kind").and_then(|v| v.as_str()).map(str::to_string),
                obj.get("message")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            )
        } else {
            let msg = parsed
                .message
                .or_else(|| parsed.error.and_then(|v| v.as_str().map(str::to_string)));
            (parsed.kind, msg)
        };
        let message = msg.unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
        return match kind.as_deref() {
            Some("unsupported") => SandboxError::Unsupported {
                controls: vec![message],
            },
            Some("invalid") => SandboxError::InvalidSpec(message),
            Some("spawn") => SandboxError::Spawn {
                program: "gcpu".to_string(),
                source: std::io::Error::other(message),
            },
            _ if status == 409 || status == 403 => SandboxError::Unsupported {
                controls: vec![message],
            },
            _ => SandboxError::Runtime(format!("GCPU worker HTTP {status}: {message}")),
        };
    }
    let text = String::from_utf8_lossy(body);
    SandboxError::Runtime(format!("GCPU worker HTTP {status}: {}", text.trim()))
}

/// GPU-native sandbox backend fronting GCPU's standalone sandbox server
/// (`libsbx_sandbox_gpu.so` / `gcpu_sandbox_serve.py`).
#[derive(Debug, Clone)]
pub struct GpuSandbox {
    probe: GpuHostProbe,
    controls: Controls,
    client: Option<GcpuClient>,
    last_telemetry: Arc<Mutex<Option<GpuSandboxRunTelemetry>>>,
}

impl GpuSandbox {
    /// Probe this host at runtime without assuming capabilities.
    ///
    /// On Windows WDDM and WSL2 this returns immediately with all controls marked
    /// unavailable (never touching GPU 0 or GPU 1).
    pub fn new() -> Self {
        let (probe, transport) = probe_local_host();
        Self::with_probe(probe, transport)
    }

    /// Connect to a local or authenticated remote Linux GCPU standalone worker
    /// (`gcpu_sandbox_serve.py`) and verify its runtime capabilities.
    ///
    /// Refuses if the worker is not Linux x86-64 (non-WSL2) with CUDA and
    /// active CUDA MPS.
    pub fn connect(transport: GcpuTransportConfig) -> Result<Self, SandboxError> {
        let client = GcpuClient::new(transport.clone())?;
        let caps = client.capabilities()?;
        let is_remote = matches!(transport, GcpuTransportConfig::RemoteHttps { .. });
        let probe = GpuHostProbe {
            os: caps.os,
            arch: caps.arch,
            is_wsl2: caps.is_wsl2,
            cuda_driver_available: caps.cuda_driver_available,
            cuda_version: caps.cuda_version,
            mps_available: caps.mps_available,
            gcpu_runtime_available: true,
            cc_explicit_available: caps.cc_explicit_available,
            trust_domain_isolated: caps.trust_domain_isolated,
            trust_domain_conflict: caps.trust_domain_conflict,
            device: caps.device,
            remote_verified: is_remote,
            failure_reason: None,
        };
        if !probe.is_executable() {
            return Err(SandboxError::Unsupported {
                controls: vec![probe.refusal_summary()],
            });
        }
        Ok(Self::with_probe(probe, Some(transport)))
    }

    /// Construct from an explicit [`GpuHostProbe`] and optional transport.
    ///
    /// Intended for tests and callers that have already probed or connected.
    pub fn with_probe(probe: GpuHostProbe, transport: Option<GcpuTransportConfig>) -> Self {
        let controls = build_controls(&probe);
        let client = transport.and_then(|t| GcpuClient::new(t).ok());
        Self {
            probe,
            controls,
            client,
            last_telemetry: Arc::new(Mutex::new(None)),
        }
    }

    /// Return the runtime probe details for diagnostics and JSON reports.
    pub fn probe(&self) -> &GpuHostProbe {
        &self.probe
    }

    /// Return the configured GCPU standalone HTTP/UDS client, if executable.
    pub fn client(&self) -> Result<&GcpuClient, SandboxError> {
        if !self.probe.is_executable() {
            return Err(SandboxError::Unsupported {
                controls: vec![self.probe.refusal_summary()],
            });
        }
        self.client
            .as_ref()
            .ok_or_else(|| SandboxError::Unsupported {
                controls: vec![self.probe.refusal_summary()],
            })
    }

    /// Telemetry from the most recent [`Sandbox::run`] / [`Sandbox::run_with`].
    pub fn last_telemetry(&self) -> Option<GpuSandboxRunTelemetry> {
        self.last_telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Default for GpuSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Sandbox for GpuSandbox {
    fn name(&self) -> &str {
        "gpu"
    }

    fn controls(&self) -> Controls {
        self.controls.clone()
    }

    fn run(
        &self,
        command: &SandboxCommand,
        spec: &SandboxSpec,
    ) -> Result<SandboxOutput, SandboxError> {
        self.run_with(command, spec, &RunIo::default())
    }

    fn run_with(
        &self,
        command: &SandboxCommand,
        spec: &SandboxSpec,
        io: &RunIo,
    ) -> Result<SandboxOutput, SandboxError> {
        let gpu_spec = spec.gpu.as_ref();
        let cubin = gpu_spec.and_then(|g| g.cubin.as_ref());

        if cubin.is_none() && command.program.trim().is_empty() {
            return Err(SandboxError::InvalidSpec(
                "no program or .cubin kernel to run".to_string(),
            ));
        }

        if let Some(gpu) = gpu_spec {
            if gpu.vram_arena_bytes == Some(0) {
                return Err(SandboxError::InvalidSpec(
                    "GPU VRAM arena limit must be greater than zero".to_string(),
                ));
            }
            if gpu.wall_clock == Some(Duration::ZERO) {
                return Err(SandboxError::InvalidSpec(
                    "GPU wall-clock deadline must be greater than zero".to_string(),
                ));
            }
            if let Some(cubin) = &gpu.cubin {
                if cubin.path.as_os_str().is_empty() {
                    return Err(SandboxError::InvalidSpec(
                        "cubin path must not be empty".to_string(),
                    ));
                }
                if cubin.grid.contains(&0) || cubin.block.contains(&0) {
                    return Err(SandboxError::InvalidSpec(
                        "cubin grid and block dimensions must all be >= 1".to_string(),
                    ));
                }
                if let Some(arch) = &cubin.arch {
                    if !arch.starts_with("sm_") {
                        return Err(SandboxError::InvalidSpec(format!(
                            "GpuSandbox executes NVIDIA CUDA cubin targets (sm_80+), not {arch:?}"
                        )));
                    }
                }
            }
        }

        // Core invariant: refuse any control this backend cannot enforce
        // (including Linux FilesystemIsolation/ProcessIsolation/NetworkIsolation
        // or missing GPU controls on Windows/WSL2/missing MPS).
        let unenforced = spec.reconcile(&self.controls)?;

        // Even for `best_effort` or `SandboxSpec::unconfined()`, refuse on
        // Windows/WSL2 or missing MPS when no verified GCPU worker exists —
        // never silently drop into a fake host process.
        let client = self.client()?;

        let effective = spec.without_controls(&unenforced);
        let eff_gpu = effective.gpu.as_ref();
        let deadline_ms = eff_gpu
            .and_then(|g| g.wall_clock)
            .map(|d| d.as_millis().max(1) as u64);

        if io
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(SandboxError::Runtime(
                "cancelled before execution".to_string(),
            ));
        }

        let exec_result = if let Some(cubin) = eff_gpu.and_then(|g| g.cubin.as_ref()) {
            let bytes = std::fs::read(&cubin.path).map_err(|e| SandboxError::Spawn {
                program: cubin.path.display().to_string(),
                source: e,
            })?;
            let cubin_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            client.exec_cubin(&GcpuCubinExecRequest {
                sandbox_id: eff_gpu.and_then(|g| g.sandbox_id.clone()),
                cubin_b64,
                cubin_path: Some(cubin.path.display().to_string()),
                entry: cubin.entry.clone(),
                arch: cubin.arch.clone(),
                grid: cubin.grid,
                block: cubin.block,
                shared_mem_bytes: cubin.shared_mem_bytes,
                params_json: cubin.params_json.clone(),
                vram_arena_bytes: eff_gpu.and_then(|g| g.vram_arena_bytes),
                deadline_ms,
                no_host_network: eff_gpu.is_some_and(|g| g.no_host_network),
                encrypted_enclave: eff_gpu.is_some_and(|g| g.encrypted_enclave),
                trust_domain_isolated: eff_gpu.is_some_and(|g| g.trust_domain_isolated),
                tenant_id: eff_gpu.and_then(|g| g.tenant_id.clone()),
            })?
        } else {
            let stdin_b64 = command
                .stdin
                .as_ref()
                .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes));
            client.exec(&GcpuExecRequest {
                sandbox_id: eff_gpu.and_then(|g| g.sandbox_id.clone()),
                program: command.program.clone(),
                args: command.args.clone(),
                env: command.env.clone(),
                working_dir: command
                    .working_dir
                    .as_ref()
                    .map(|p| p.display().to_string()),
                stdin_b64,
                vram_arena_bytes: eff_gpu.and_then(|g| g.vram_arena_bytes),
                deadline_ms,
                no_host_network: eff_gpu.is_some_and(|g| g.no_host_network),
                encrypted_enclave: eff_gpu.is_some_and(|g| g.encrypted_enclave),
                trust_domain_isolated: eff_gpu.is_some_and(|g| g.trust_domain_isolated),
                tenant_id: eff_gpu.and_then(|g| g.tenant_id.clone()),
            })?
        };

        let stdout = decode_stream_bytes(exec_result.stdout_b64.as_deref(), &exec_result.stdout);
        let stderr = decode_stream_bytes(exec_result.stderr_b64.as_deref(), &exec_result.stderr);

        let killed_by = match exec_result.killed_by.as_deref() {
            Some("deadline" | "gpu_wall_clock_deadline" | "GPU wall-clock deadline") => {
                Some(Control::GpuWallClockDeadline)
            }
            Some("vram_arena" | "gpu_vram_arena" | "GPU VRAM arena") => Some(Control::GpuVramArena),
            _ => None,
        };

        let telemetry = GpuSandboxRunTelemetry {
            sandbox_id: exec_result.sandbox_id.clone(),
            deadline_ms: exec_result.deadline_ms.or(deadline_ms),
            elapsed_ms: exec_result.elapsed_ms,
            device: exec_result
                .device
                .clone()
                .or_else(|| self.probe.device.clone()),
        };
        *self
            .last_telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(telemetry);

        let mut out = SandboxOutput {
            exit_code: exec_result.exit_code,
            signal: exec_result.signal,
            stdout,
            stderr,
            killed_by,
            unenforced,
        };
        if let Some(sink) = &io.on_output {
            sink(OutputStream::Stdout, &std::mem::take(&mut out.stdout));
            sink(OutputStream::Stderr, &std::mem::take(&mut out.stderr));
        }
        Ok(out)
    }
}

fn decode_stream_bytes(b64: Option<&str>, text: &str) -> Vec<u8> {
    if let Some(encoded) = b64 {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) {
            return bytes;
        }
    }
    text.as_bytes().to_vec()
}

fn cpu_control_reason(control: Control) -> &'static str {
    match control {
        Control::FilesystemIsolation => {
            "GpuSandbox uses GCPU's CoW VRAM VFS (sbx_vfs.h), not Linux mount namespaces / pivot_root; use ProcessSandbox or MicroVmSandbox for host FilesystemIsolation"
        }
        Control::ProcessIsolation => {
            "GpuSandbox runs inside an isolated CUDA MPS context, not a Linux CLONE_NEWPID/CLONE_NEWIPC namespace; use ProcessSandbox or MicroVmSandbox for host ProcessIsolation"
        }
        Control::NetworkIsolation => {
            "GpuSandbox isolates egress via GCPU --gpu-only (Control::GpuNoHostNetwork), not a host OS CLONE_NEWNET or AppContainer"
        }
        Control::Memory => {
            "GpuSandbox enforces VRAM arena ceilings (Control::GpuVramArena), not host cgroup v2 memory.max"
        }
        Control::WallClock => {
            "GpuSandbox enforces GPU execution deadlines (Control::GpuWallClockDeadline), not a host OS process-tree kill"
        }
        _ => "GpuSandbox enforces GPU-native CUDA MPS controls via GCPU, not host OS CPU/process controls",
    }
}

/// Build an honest [`Controls`] report purely from [`GpuHostProbe`].
///
/// CPU/Linux namespace controls are ALWAYS unavailable with explicit reasons,
/// and GPU controls are enforced ONLY when the probe confirms Linux x86-64
/// (non-WSL2) + CUDA + active MPS + GCPU runtime.
pub(crate) fn build_controls(probe: &GpuHostProbe) -> Controls {
    let mut controls = Controls::none();
    for control in Control::CPU_ALL {
        controls = controls.without(control, cpu_control_reason(control));
    }

    if !probe.platform_supported()
        || !probe.cuda_driver_available
        || !probe.mps_available
        || !probe.gcpu_runtime_available
    {
        let reason = probe.refusal_summary();
        for control in Control::GPU_ALL {
            controls = controls.without(control, reason.clone());
        }
        return controls;
    }

    controls = controls
        .with(Control::GpuVramArena)
        .with(Control::GpuWallClockDeadline)
        .with(Control::GpuNoHostNetwork);

    controls = if probe.trust_domain_isolated && probe.trust_domain_conflict.is_none() {
        controls.with(Control::GpuTrustDomainIsolated)
    } else {
        controls.without(
            Control::GpuTrustDomainIsolated,
            probe.trust_domain_conflict.clone().unwrap_or_else(|| {
                "GPU trust-domain isolation (1 non-MIG CUDA context = 1 tenant) is not active"
                    .to_string()
            }),
        )
    };

    if probe.cc_explicit_available {
        controls.with(Control::GpuEncryptedEnclave)
    } else {
        controls.without(
            Control::GpuEncryptedEnclave,
            "GCPU confidential computing enclave (--cc-explicit) is not enabled on this GPU worker",
        )
    }
}

/// Probe the local host passively without touching Windows WDDM GPU 0/1.
fn probe_local_host() -> (GpuHostProbe, Option<GcpuTransportConfig>) {
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let mut probe = GpuHostProbe {
            os,
            arch,
            is_wsl2: false,
            cuda_driver_available: false,
            cuda_version: None,
            mps_available: false,
            gcpu_runtime_available: false,
            cc_explicit_available: false,
            trust_domain_isolated: false,
            trust_domain_conflict: None,
            device: None,
            remote_verified: false,
            failure_reason: None,
        };
        probe.failure_reason = Some(probe.refusal_summary());
        (probe, None)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let is_wsl2 = detect_wsl2();
        if is_wsl2 {
            let mut probe = GpuHostProbe {
                os,
                arch,
                is_wsl2: true,
                cuda_driver_available: false,
                cuda_version: None,
                mps_available: false,
                gcpu_runtime_available: false,
                cc_explicit_available: false,
                trust_domain_isolated: false,
                trust_domain_conflict: None,
                device: None,
                remote_verified: false,
                failure_reason: None,
            };
            probe.failure_reason = Some(probe.refusal_summary());
            return (probe, None);
        }

        let cuda_driver_available = std::path::Path::new("/dev/nvidiactl").exists();
        let cuda_version = read_linux_cuda_version();
        let mps_available = detect_linux_mps();
        let endpoint = std::env::var("GCPU_SANDBOX_SOCKET")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("GCPU_SANDBOX_URL")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let token = std::env::var("GCPU_AUTH_TOKEN").ok();
        let transport = endpoint
            .as_deref()
            .and_then(|ep| GcpuTransportConfig::from_endpoint_str(ep, token).ok());

        let (
            gcpu_runtime_available,
            cc_explicit_available,
            trust_domain_isolated,
            trust_conflict,
            device,
        ) = if let Some(ref t) = transport {
            match GcpuClient::new(t.clone()).and_then(|c| c.capabilities()) {
                Ok(caps) => (
                    true,
                    caps.cc_explicit_available,
                    caps.trust_domain_isolated,
                    caps.trust_domain_conflict,
                    caps.device,
                ),
                Err(e) => {
                    let mut probe = GpuHostProbe {
                        os,
                        arch,
                        is_wsl2: false,
                        cuda_driver_available,
                        cuda_version,
                        mps_available,
                        gcpu_runtime_available: false,
                        cc_explicit_available: false,
                        trust_domain_isolated: false,
                        trust_domain_conflict: None,
                        device: None,
                        remote_verified: false,
                        failure_reason: Some(format!(
                            "GCPU standalone server configured but unreachable: {e}"
                        )),
                    };
                    if !cuda_driver_available || !mps_available {
                        probe.failure_reason = Some(probe.refusal_summary());
                    }
                    return (probe, None);
                }
            }
        } else {
            (false, false, false, None, None)
        };

        let mut probe = GpuHostProbe {
            os,
            arch,
            is_wsl2: false,
            cuda_driver_available,
            cuda_version,
            mps_available,
            gcpu_runtime_available,
            cc_explicit_available,
            trust_domain_isolated,
            trust_domain_conflict: trust_conflict,
            device,
            remote_verified: false,
            failure_reason: None,
        };
        if !probe.is_executable() {
            probe.failure_reason = Some(probe.refusal_summary());
        }
        (probe, transport)
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn detect_wsl2() -> bool {
    if std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some() {
        return true;
    }
    for path in ["/proc/sys/kernel/osrelease", "/proc/version"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("microsoft") || lower.contains("wsl") {
                return true;
            }
        }
    }
    false
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn read_linux_cuda_version() -> Option<String> {
    let text = std::fs::read_to_string("/proc/driver/nvidia/version").ok()?;
    text.lines().next().map(str::trim).map(str::to_string)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn detect_linux_mps() -> bool {
    let pipe_dir =
        std::env::var("CUDA_MPS_PIPE_DIRECTORY").unwrap_or_else(|_| "/tmp/nvidia-mps".to_string());
    let control = PathBuf::from(pipe_dir).join("control");
    control.exists()
}

/// Active tenant trust-domain binding recorded against a physical GPU or
/// hardware MIG slice (`1 non-MIG GPU context = 1 tenant`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuTrustDomainBinding {
    /// Logical GPU device identifier (e.g., `"gpu-0"` or `"gpu-0000:3b:00.0"`).
    pub device_id: String,
    /// PCIe Bus/Device/Function address of the backing physical GPU.
    pub pci_address: String,
    /// Optional NVIDIA MIG slice identifier (`None` = whole non-MIG GPU).
    pub mig_slice_id: Option<String>,
    /// Authenticated tenant identifier (`X-Tenant-Id`) owning the domain.
    pub tenant_id: String,
}

impl GpuTrustDomainBinding {
    /// Construct a binding for a physical GPU or MIG slice.
    #[must_use]
    pub fn new(
        device_id: impl Into<String>,
        pci_address: impl Into<String>,
        mig_slice_id: Option<String>,
        tenant_id: impl Into<String>,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            pci_address: pci_address.into(),
            mig_slice_id,
            tenant_id: tenant_id.into(),
        }
    }
}

/// Error returned when a requested GPU tenant binding violates GCPU's
/// `1 non-MIG GPU context = 1 tenant` invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuTrustDomainError {
    /// Caller omitted or supplied a whitespace-only tenant identifier.
    EmptyTenant,
    /// Another tenant already owns the backing non-MIG GPU or MIG slice.
    Conflict(String),
}

fn normalized_mig(mig: Option<&str>) -> Option<&str> {
    mig.map(str::trim).filter(|s| !s.is_empty())
}

fn same_physical_gpu(a: &GpuTrustDomainBinding, b: &GpuTrustDomainBinding) -> bool {
    let same_pci = !a.pci_address.is_empty()
        && !b.pci_address.is_empty()
        && a.pci_address.eq_ignore_ascii_case(&b.pci_address);
    same_pci || a.device_id == b.device_id
}

/// Enforce GCPU's `1 non-MIG GPU context = 1 tenant` invariant across active
/// GPU trust-domain bindings.
pub fn validate_non_mig_gpu_trust_domain(
    existing_bindings: &[GpuTrustDomainBinding],
    requested: &GpuTrustDomainBinding,
) -> Result<(), GpuTrustDomainError> {
    let req_tenant = requested.tenant_id.trim();
    if req_tenant.is_empty() {
        return Err(GpuTrustDomainError::EmptyTenant);
    }

    let req_mig = normalized_mig(requested.mig_slice_id.as_deref());

    for existing in existing_bindings {
        if !same_physical_gpu(existing, requested) {
            continue;
        }

        let existing_mig = normalized_mig(existing.mig_slice_id.as_deref());
        // Separate hardware MIG slices on the same physical GPU are distinct
        // trust domains and may host different tenants concurrently.
        if let (Some(a), Some(b)) = (existing_mig, req_mig) {
            if a != b {
                continue;
            }
        }

        let existing_tenant = existing.tenant_id.trim();
        if existing_tenant != req_tenant {
            let domain_label = match (existing_mig, req_mig) {
                (None, None) => format!(
                    "non-MIG physical GPU {} (pci {})",
                    existing.device_id, existing.pci_address
                ),
                (Some(mig), Some(_)) => format!(
                    "MIG slice {mig} on GPU {} (pci {})",
                    existing.device_id, existing.pci_address
                ),
                _ => format!(
                    "physical GPU {} (pci {}) mixing non-MIG and MIG contexts",
                    existing.device_id, existing.pci_address
                ),
            };
            return Err(GpuTrustDomainError::Conflict(format!(
                "GCPU 1-tenant-per-non-MIG-GPU invariant violated on {domain_label}: \
                 already bound to tenant '{existing_tenant}', refusing tenant '{req_tenant}'"
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    /// A client for a port nothing listens on: a request it refuses before
    /// connecting says so; one it sends fails to connect.
    fn unconnected_client() -> GcpuClient {
        GcpuClient::new(GcpuTransportConfig::LoopbackHttp {
            addr: "127.0.0.1:9".parse().unwrap(),
            bearer_token: None,
        })
        .unwrap()
    }

    #[test]
    fn a_line_break_in_a_tenant_or_sandbox_id_never_reaches_the_request() {
        let client = unconnected_client();
        for tenant in ["a\r\nX-Tenant-Id: b", "a\nb", "a\0b"] {
            let err = client.destroy("sbx-1", Some(tenant)).unwrap_err();
            assert!(
                matches!(err, SandboxError::InvalidSpec(ref m) if m.contains("tenant id")),
                "{tenant:?}: {err}"
            );
        }
        for id in ["", ".", "..", "a/b", "../x", "a b", "a\r\nb", "a?x=1"] {
            let err = client.destroy(id, Some("t")).unwrap_err();
            assert!(
                matches!(err, SandboxError::InvalidSpec(ref m) if m.contains("sandbox id")),
                "{id:?}: {err}"
            );
        }
        // A good id gets as far as connecting.
        let err = client.destroy("sbx-1.a_b", Some("t")).unwrap_err();
        assert!(matches!(err, SandboxError::Runtime(_)), "{err}");
    }

    #[test]
    fn a_body_cut_short_is_refused_not_read_as_whole() {
        // Chunked, with no last chunk.
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n";
        assert!(parse_http_response(raw).is_err());
        // The same, finished.
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(raw).unwrap(), (200, b"{}".to_vec()));
        // Shorter than its Content-Length.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{\"a\":";
        assert!(parse_http_response(raw).is_err());
        // Exactly it, and anything after it ignored.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}junk";
        assert_eq!(parse_http_response(raw).unwrap(), (200, b"{}".to_vec()));
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n{}";
        assert!(parse_http_response(raw).is_err());
    }

    fn linux_capable_probe() -> GpuHostProbe {
        GpuHostProbe {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            is_wsl2: false,
            cuda_driver_available: true,
            cuda_version: Some("12.8".to_string()),
            mps_available: true,
            gcpu_runtime_available: true,
            cc_explicit_available: true,
            trust_domain_isolated: true,
            trust_domain_conflict: None,
            device: Some(GpuDeviceInfo {
                device_id: "gpu-0".to_string(),
                model: "NVIDIA A100-SXM4-80GB".to_string(),
                arch: Some("sm_80".to_string()),
                driver_version: Some("570.86".to_string()),
                cuda_version: Some("12.8".to_string()),
                mig_slice_id: None,
                vram_total_mib: 81920,
                sandbox_vram_free_mib: 79872,
                mps_available: true,
                trust_domain_tenant_id: Some("tenant-a".to_string()),
            }),
            remote_verified: false,
            failure_reason: None,
        }
    }

    fn spawn_mock_gcpu(
        handler: impl Fn(&str, &str, Option<&str>, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock GCPU");
        let addr = listener.local_addr().expect("local addr");
        let handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let h = Arc::clone(&handler);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_string();
                    let path = parts.next().unwrap_or("/").to_string();

                    let mut content_len = 0usize;
                    let mut tenant_id = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty()
                        {
                            break;
                        }
                        let lower = line.to_ascii_lowercase();
                        if let Some(v) = lower.strip_prefix("content-length:") {
                            content_len = v.trim().parse().unwrap_or(0);
                        } else if lower.starts_with("x-tenant-id:") {
                            tenant_id = line.split_once(':').map(|(_, v)| v.trim().to_string());
                        }
                    }

                    let mut body = vec![0u8; content_len];
                    if content_len > 0 && reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let body_str = String::from_utf8_lossy(&body).into_owned();
                    let (status, resp_json) = h(&method, &path, tenant_id.as_deref(), &body_str);
                    let mut stream = stream;
                    let reason = match status {
                        200 => "OK",
                        403 => "Forbidden",
                        409 => "Conflict",
                        422 => "Unprocessable Entity",
                        _ => "Error",
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_json.len(),
                        resp_json
                    );
                    let _ = stream.flush();
                });
            }
        });
        (addr, handle)
    }

    #[test]
    fn windows_host_probe_refuses_explicitly_with_unsupported() {
        let sandbox = GpuSandbox::new();
        let controls = sandbox.controls();

        // Every control in Control::ALL must either be enforced or explained.
        for control in Control::ALL {
            assert!(
                controls.enforces(control) || controls.reason(control).is_some(),
                "{control} must be enforced or explained"
            );
        }

        if cfg!(windows) {
            for control in Control::GPU_ALL {
                assert!(
                    !controls.enforces(control),
                    "Windows WDDM must never claim {control}"
                );
            }
            let spec = SandboxSpec::gpu_isolated(128 * 1024 * 1024, Duration::from_secs(5));
            let err = sandbox
                .run(&SandboxCommand::new("python3"), &spec)
                .expect_err("Windows must refuse GpuSandbox verbatim");
            assert!(
                matches!(err, SandboxError::Unsupported { .. }),
                "expected SandboxError::Unsupported, got {err:?}"
            );
            assert!(
                err.to_string().contains("Windows WDDM"),
                "refusal should name Windows WDDM: {err}"
            );

            // Even best_effort or unconfined must never succeed silently on Windows WDDM.
            let best_effort_err = sandbox
                .run(&SandboxCommand::new("python3"), &spec.best_effort())
                .expect_err("best_effort on Windows WDDM must still refuse GpuSandbox");
            assert!(matches!(best_effort_err, SandboxError::Unsupported { .. }));
        }
    }

    #[test]
    fn wsl2_and_missing_mps_refuse_with_sandbox_error_unsupported() {
        let mut wsl2 = linux_capable_probe();
        wsl2.is_wsl2 = true;
        let wsl2_sbx = GpuSandbox::with_probe(wsl2, None);
        let spec = SandboxSpec::gpu_isolated(64 * 1024 * 1024, Duration::from_secs(5));
        let err = wsl2_sbx
            .run(&SandboxCommand::new("python3"), &spec)
            .expect_err("WSL2 must refuse");
        assert!(matches!(err, SandboxError::Unsupported { .. }));
        assert!(err.to_string().contains("WSL2"), "got: {err}");

        let mut no_mps = linux_capable_probe();
        no_mps.mps_available = false;
        let no_mps_sbx = GpuSandbox::with_probe(no_mps, None);
        let err = no_mps_sbx
            .run(&SandboxCommand::new("python3"), &spec)
            .expect_err("missing MPS must refuse");
        assert!(matches!(err, SandboxError::Unsupported { .. }));
        assert!(err.to_string().contains("MPS"), "got: {err}");
    }

    #[test]
    fn gpu_sandbox_never_claims_linux_filesystem_or_process_isolation() {
        let sandbox = GpuSandbox::with_probe(linux_capable_probe(), None);
        let controls = sandbox.controls();

        for gpu_ctrl in Control::GPU_ALL {
            assert!(controls.enforces(gpu_ctrl), "expected {gpu_ctrl} enforced");
        }
        for cpu_ctrl in Control::CPU_ALL {
            assert!(
                !controls.enforces(cpu_ctrl),
                "GpuSandbox must NEVER claim CPU/Linux control {cpu_ctrl}"
            );
            assert!(controls.reason(cpu_ctrl).is_some());
        }

        // Asking for Linux ProcessIsolation / FilesystemIsolation must refuse.
        let mut bad = SandboxSpec::gpu_isolated(64 * 1024 * 1024, Duration::from_secs(5));
        bad.isolate_processes = true;
        bad.filesystem = crate::FilesystemPolicy::Isolated {
            root: PathBuf::from("/tmp/root"),
            read_only: vec![],
        };
        let err = sandbox
            .run(&SandboxCommand::new("python3"), &bad)
            .expect_err("Linux namespace controls must be refused by GpuSandbox");
        let msg = err.to_string();
        assert!(matches!(err, SandboxError::Unsupported { .. }));
        assert!(
            msg.contains("filesystem isolation") && msg.contains("process isolation"),
            "{msg}"
        );
    }

    #[test]
    fn unauthenticated_or_non_loopback_plaintext_remote_is_refused() {
        assert!(matches!(
            GcpuTransportConfig::from_endpoint_str("http://10.0.0.5:8080", None),
            Err(SandboxError::InvalidSpec(_))
        ));
        assert!(matches!(
            GcpuTransportConfig::from_endpoint_str("https://gpu.example.internal:8443", None),
            Err(SandboxError::InvalidSpec(_))
        ));
        assert!(GcpuTransportConfig::from_endpoint_str("http://127.0.0.1:8080", None).is_ok());
        assert!(GcpuTransportConfig::from_endpoint_str(
            "https://gpu.example.internal:8443",
            Some("secret-token".to_string())
        )
        .is_ok());
    }

    #[test]
    fn mock_gcpu_server_round_trip_cow_fork_exec_cubin_diff_and_enclave() {
        let (addr, _server) = spawn_mock_gcpu(|method, path, tenant, body| match (method, path) {
            ("GET", "/v1/sandbox/capabilities") => (
                200,
                serde_json::json!({
                    "os": "linux",
                    "arch": "x86_64",
                    "isWsl2": false,
                    "cudaDriverAvailable": true,
                    "cudaVersion": "12.8",
                    "mpsAvailable": true,
                    "ccExplicitAvailable": true,
                    "trustDomainIsolated": true,
                    "device": {
                        "deviceId": "gpu-1",
                        "model": "NVIDIA A100-SXM4-80GB",
                        "arch": "sm_80",
                        "driverVersion": "570.86",
                        "cudaVersion": "12.8",
                        "vramTotalMib": 81920,
                        "sandboxVramFreeMib": 79872,
                        "mpsAvailable": true,
                        "trustDomainTenantId": tenant
                    }
                })
                .to_string(),
            ),
            ("POST", "/v1/sandbox/fork") => (
                200,
                serde_json::json!({
                    "sandboxId": "sbx-cow-1",
                    "parentId": "base",
                    "cowOverlayBytes": 30,
                    "forkLatencyUs": 15,
                    "tenantId": tenant
                })
                .to_string(),
            ),
            ("POST", "/v1/sandbox/exec") => {
                let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                let prog = parsed["program"].as_str().unwrap_or("");
                (
                    200,
                    serde_json::json!({
                        "sandboxId": parsed["sandboxId"].as_str().unwrap_or("sbx-cow-1"),
                        "exitCode": 0,
                        "stdout": format!("ran:{prog}:tenant={}", tenant.unwrap_or("none")),
                        "stderr": "",
                        "elapsedMs": 4,
                        "deadlineMs": parsed["deadlineMs"],
                        "device": {
                            "deviceId": "gpu-1",
                            "model": "NVIDIA A100-SXM4-80GB",
                            "arch": "sm_80",
                            "mpsAvailable": true
                        }
                    })
                    .to_string(),
                )
            }
            ("POST", "/v1/sandbox/cubin") => {
                let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                (
                    200,
                    serde_json::json!({
                        "sandboxId": "sbx-cubin-1",
                        "exitCode": 0,
                        "stdout": format!("cubin:{}:{}", parsed["arch"].as_str().unwrap_or(""), parsed["entry"].as_str().unwrap_or("")),
                        "stderr": "",
                        "elapsedMs": 2,
                        "deadlineMs": parsed["deadlineMs"]
                    })
                    .to_string(),
                )
            }
            ("POST", "/v1/sandbox/diff") => (
                200,
                serde_json::json!({
                    "sandboxId": "sbx-cow-1",
                    "baseSandboxId": "base",
                    "added": ["out.txt"],
                    "modified": [],
                    "deleted": [],
                    "patch": "+hello gpu\n",
                    "diffLatencyMs": 4
                })
                .to_string(),
            ),
            ("POST", "/v1/cc/seal") => {
                let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                (
                    200,
                    serde_json::json!({
                        "keyId": "enclave-k1",
                        "nonce": "00112233445566778899aabb",
                        "ciphertextB64": parsed["plaintextB64"],
                        "tagB64": "dGFn",
                        "algorithm": "X25519+HKDF-SHA256+ChaCha20-Poly1305",
                        "hbmZeroHostPlaintext": true
                    })
                    .to_string(),
                )
            }
            ("POST", "/v1/cc/unseal") => {
                let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                (
                    200,
                    serde_json::json!({
                        "plaintextB64": parsed["ciphertextB64"],
                        "verified": true,
                        "hbmZeroHostPlaintext": true
                    })
                    .to_string(),
                )
            }
            _ => (404, r#"{"error":"not found"}"#.to_string()),
        });

        let transport = GcpuTransportConfig::LoopbackHttp {
            addr,
            bearer_token: Some("test-tok".to_string()),
        };
        let sandbox = GpuSandbox::connect(transport).expect("connect mock GCPU");
        let client = sandbox.client().expect("client");

        // 1. CoW fork -> exec -> diff -> enclave seal/unseal round-trip
        let forked = client
            .fork(&GcpuForkRequest {
                tenant_id: Some("tenant-alpha".to_string()),
                vram_arena_bytes: Some(128 * 1024 * 1024),
                no_host_network: true,
                ..Default::default()
            })
            .expect("fork");
        assert_eq!(forked.sandbox_id, "sbx-cow-1");
        assert_eq!(forked.cow_overlay_bytes, 30);

        let mut spec = SandboxSpec::gpu_isolated(128 * 1024 * 1024, Duration::from_secs(5));
        if let Some(gpu) = &mut spec.gpu {
            gpu.tenant_id = Some("tenant-alpha".to_string());
            gpu.sandbox_id = Some(forked.sandbox_id.clone());
            gpu.encrypted_enclave = true;
        }
        let out = sandbox
            .run(&SandboxCommand::new("python3"), &spec)
            .expect("exec");
        assert!(out.succeeded());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "ran:python3:tenant=tenant-alpha"
        );
        assert!(out.unenforced.is_empty());

        let diff = client
            .diff(&GcpuDiffRequest {
                sandbox_id: forked.sandbox_id.clone(),
                base_sandbox_id: Some("base".to_string()),
                tenant_id: Some("tenant-alpha".to_string()),
                include_patch: true,
            })
            .expect("diff");
        assert_eq!(diff.added, vec!["out.txt"]);

        let plain_b64 = base64::engine::general_purpose::STANDARD.encode(b"secret-hbm-payload");
        let sealed = client
            .enclave_seal(&GcpuEnclaveSealRequest {
                sandbox_id: Some(forked.sandbox_id.clone()),
                plaintext_b64: plain_b64.clone(),
                aad_b64: None,
                tenant_id: Some("tenant-alpha".to_string()),
            })
            .expect("seal");
        assert!(sealed.hbm_zero_host_plaintext);

        let unsealed = client
            .enclave_unseal(&GcpuEnclaveUnsealRequest {
                sandbox_id: Some(forked.sandbox_id),
                key_id: sealed.key_id,
                nonce: sealed.nonce,
                ciphertext_b64: sealed.ciphertext_b64,
                tag_b64: sealed.tag_b64,
                aad_b64: None,
                tenant_id: Some("tenant-alpha".to_string()),
            })
            .expect("unseal");
        assert!(unsealed.verified);
        assert_eq!(unsealed.plaintext_b64, plain_b64);

        // 2. .cubin launch round-trip for AbInitio ptx-nvidia-tile
        let temp_cubin =
            std::env::temp_dir().join(format!("hv2-test-{}.cubin", std::process::id()));
        std::fs::write(&temp_cubin, b"\x7fELFcubin-stub").expect("write stub cubin");
        let mut cubin_spec = SandboxSpec::gpu_isolated(64 * 1024 * 1024, Duration::from_secs(2));
        if let Some(gpu) = &mut cubin_spec.gpu {
            gpu.cubin = Some(crate::GpuCubinLaunch {
                path: temp_cubin.clone(),
                entry: Some("tile_map_kernel".to_string()),
                arch: Some("sm_80".to_string()),
                grid: [4, 1, 1],
                block: [128, 1, 1],
                shared_mem_bytes: 0,
                params_json: None,
            });
        }
        let cubin_out = sandbox
            .run(&SandboxCommand::new(""), &cubin_spec)
            .expect("cubin exec");
        let _ = std::fs::remove_file(&temp_cubin);
        assert!(cubin_out.succeeded());
        assert_eq!(
            String::from_utf8_lossy(&cubin_out.stdout),
            "cubin:sm_80:tile_map_kernel"
        );
        assert_eq!(
            sandbox.last_telemetry().and_then(|t| t.deadline_ms),
            Some(2000)
        );
    }
}
