//! The seam between the `sandbox.gpu.*` MCP tools and [`GpuSandbox`].
//!
//! Fronts GCPU's standalone GPU sandbox server (`gcpu_sandbox_serve.py` /
//! `libsbx_sandbox_gpu.so`) over [`ih2_sandbox::GpuSandbox`], enforcing:
//! 1. **Fail-closed hardware probing**: never drops GPU controls or pretends
//!    Windows WDDM / WSL2 / missing CUDA MPS supports GCPU.
//! 2. **1 non-MIG GPU context = 1 tenant**: refuses colliding tenants targeting
//!    the same physical non-MIG GPU (or same MIG slice), while permitting
//!    same-tenant CoW forks and distinct hardware MIG slices.
//! 3. **Optional IronCrypto ML-DSA-65 PQC attestation** over `--cc-explicit`
//!    enclave seal/unseal envelopes.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use ih2_core::crypto::fips::{FipsCrypto, FipsMode};
use ih2_core::crypto::pqc::{MlDsaParameterSet, MlDsaPublicKey, MlDsaSecretKey, MlDsaSignature};
use ih2_sandbox::{
    validate_non_mig_gpu_trust_domain, Control, GcpuDiffRequest, GcpuDiffResult,
    GcpuEnclaveSealRequest, GcpuEnclaveSealResult, GcpuEnclaveUnsealRequest,
    GcpuEnclaveUnsealResult, GcpuForkRequest, GcpuForkResult, GcpuTransportConfig, GpuCubinLaunch,
    GpuDeviceInfo, GpuSandbox, GpuSandboxRunTelemetry, GpuSpec, GpuTrustDomainBinding,
    GpuTrustDomainError, Sandbox, SandboxCommand, SandboxSpec,
};

/// Default VRAM arena ceiling when caller omits `vram_arena_bytes` (512 MiB).
const DEFAULT_VRAM_ARENA_BYTES: u64 = 512 * 1024 * 1024;
/// Default GPU wall-clock deadline in milliseconds (30 seconds).
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Maximum GPU wall-clock deadline permitted over MCP (10 minutes).
const MAX_TIMEOUT_MS: u64 = 600_000;

/// IronCrypto FIPS 204 (ML-DSA-65) signature attesting a GCPU `--cc-explicit`
/// enclave seal transcript or CoW sandbox fork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuPqcAttestation {
    /// Post-quantum signature algorithm identifier (`"ML-DSA-65"`).
    pub algorithm: String,
    /// SHA-256 hex digest of the canonical transcript.
    pub digest_hex: String,
    /// Base64-encoded ML-DSA-65 public key.
    pub public_key_b64: String,
    /// Base64-encoded ML-DSA-65 signature over the canonical transcript bytes.
    pub signature_b64: String,
}

/// Request parameters for `sandbox.gpu.fork`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuForkToolRequest {
    /// Mandatory tenant principal (`X-Tenant-Id`) owning the forked trust domain.
    pub tenant_id: String,
    #[serde(default)]
    pub base_sandbox_id: Option<String>,
    #[serde(default)]
    pub vram_arena_bytes: Option<u64>,
    #[serde(default)]
    pub no_host_network: Option<bool>,
    #[serde(default)]
    pub encrypted_enclave: bool,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub pci_address: Option<String>,
    #[serde(default)]
    pub mig_slice_id: Option<String>,
}

/// Response payload from `sandbox.gpu.fork`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuForkToolResponse {
    pub sandbox_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub cow_overlay_bytes: u64,
    pub fork_latency_us: u64,
    pub tenant_id: String,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mig_slice_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<GpuDeviceInfo>,
}

/// Request parameters for `sandbox.gpu.exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuExecToolRequest {
    /// Mandatory tenant principal (`X-Tenant-Id`).
    pub tenant_id: String,
    #[serde(default)]
    pub sandbox_id: Option<String>,
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub stdin: Option<String>,
    #[serde(default)]
    pub cubin_path: Option<String>,
    #[serde(default)]
    pub cubin_entry: Option<String>,
    #[serde(default)]
    pub cubin_arch: Option<String>,
    #[serde(default)]
    pub cubin_grid: Option<[u32; 3]>,
    #[serde(default)]
    pub cubin_block: Option<[u32; 3]>,
    #[serde(default)]
    pub cubin_shared_mem_bytes: u32,
    #[serde(default)]
    pub cubin_params_json: Option<String>,
    #[serde(default)]
    pub vram_arena_bytes: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub allow_host_network: bool,
    #[serde(default)]
    pub encrypted_enclave: bool,
    #[serde(default)]
    pub best_effort: bool,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub pci_address: Option<String>,
    #[serde(default)]
    pub mig_slice_id: Option<String>,
}

impl GpuExecToolRequest {
    fn build(&self) -> Result<(SandboxCommand, SandboxSpec), String> {
        let has_cubin = self
            .cubin_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty());
        let program = self.program.as_deref().unwrap_or("");
        if !has_cubin && program.trim().is_empty() {
            return Err("either `program` or `cubin_path` must be supplied".to_string());
        }

        let deadline_ms = match self.timeout_ms {
            None => DEFAULT_TIMEOUT_MS,
            Some(0) => {
                return Err("timeout_ms must be at least 1; zero is not a deadline".to_string())
            }
            Some(ms) => ms.min(MAX_TIMEOUT_MS),
        };
        if let Some(0) = self.vram_arena_bytes {
            return Err("vram_arena_bytes must be at least 1".to_string());
        }

        let mut command = SandboxCommand::new(program).args(self.args.clone());
        command.env = self.env.clone();
        if let Some(dir) = &self.working_dir {
            command = command.working_dir(dir);
        }
        if let Some(stdin) = &self.stdin {
            command = command.stdin(stdin.as_bytes().to_vec());
        }

        let cubin = self.cubin_path.as_ref().and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(GpuCubinLaunch {
                    path: trimmed.into(),
                    entry: self.cubin_entry.clone(),
                    arch: self.cubin_arch.clone(),
                    grid: self.cubin_grid.unwrap_or([1, 1, 1]),
                    block: self.cubin_block.unwrap_or([1, 1, 1]),
                    shared_mem_bytes: self.cubin_shared_mem_bytes,
                    params_json: self.cubin_params_json.clone(),
                })
            }
        });

        let mut spec = SandboxSpec::gpu_isolated(
            self.vram_arena_bytes.unwrap_or(DEFAULT_VRAM_ARENA_BYTES),
            Duration::from_millis(deadline_ms),
        );
        spec.gpu = Some(GpuSpec {
            vram_arena_bytes: Some(self.vram_arena_bytes.unwrap_or(DEFAULT_VRAM_ARENA_BYTES)),
            wall_clock: Some(Duration::from_millis(deadline_ms)),
            no_host_network: !self.allow_host_network,
            encrypted_enclave: self.encrypted_enclave,
            trust_domain_isolated: true,
            tenant_id: Some(self.tenant_id.trim().to_string()),
            sandbox_id: self.sandbox_id.clone(),
            cubin,
        });
        if self.best_effort {
            spec = spec.best_effort();
        }
        Ok((command, spec))
    }
}

/// Response payload from `sandbox.gpu.exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuExecToolResponse {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub killed_by: Option<String>,
    pub unenforced: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<GpuSandboxRunTelemetry>,
}

/// Request parameters for `sandbox.gpu.diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuDiffToolRequest {
    pub tenant_id: String,
    pub sandbox_id: String,
    #[serde(default)]
    pub base_sandbox_id: Option<String>,
    #[serde(default = "default_true")]
    pub include_patch: bool,
}

fn default_true() -> bool {
    true
}

/// Request parameters for `sandbox.gpu.enclave_seal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuEnclaveSealToolRequest {
    pub tenant_id: String,
    #[serde(default)]
    pub sandbox_id: Option<String>,
    pub plaintext_b64: String,
    #[serde(default)]
    pub aad_b64: Option<String>,
}

/// Sealed enclave envelope augmented with IronHypervisor's ML-DSA-65 attestation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuEnclaveSealToolResponse {
    #[serde(flatten)]
    pub envelope: GcpuEnclaveSealResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pqc_attestation: Option<GpuPqcAttestation>,
}

/// Request parameters for `sandbox.gpu.enclave_unseal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuEnclaveUnsealToolRequest {
    pub tenant_id: String,
    #[serde(default)]
    pub sandbox_id: Option<String>,
    pub key_id: String,
    pub nonce: String,
    pub ciphertext_b64: String,
    #[serde(default)]
    pub tag_b64: Option<String>,
    #[serde(default)]
    pub aad_b64: Option<String>,
    #[serde(default)]
    pub pqc_attestation: Option<GpuPqcAttestation>,
}

/// Unsealed enclave response augmented with PQC verification status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuEnclaveUnsealToolResponse {
    #[serde(flatten)]
    pub unsealed: GcpuEnclaveUnsealResult,
    pub pqc_verified: bool,
}

/// Capability report returned by `sandbox.gpu.capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuSandboxCapabilities {
    pub backend: String,
    pub os: String,
    pub arch: String,
    pub is_wsl2: bool,
    pub cuda_driver_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cuda_version: Option<String>,
    pub mps_available: bool,
    pub gcpu_runtime_available: bool,
    pub cc_explicit_available: bool,
    pub trust_domain_isolated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<GpuDeviceInfo>,
    pub enforced: Vec<String>,
    pub unavailable: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pqc_attestation_algorithm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pqc_public_key_b64: Option<String>,
}

/// Host surface driving `sandbox.gpu.*` MCP tools.
#[async_trait]
pub trait GpuSandboxHost: Send + Sync {
    /// Report what GPU-native controls and GCPU runtime capabilities hold here.
    async fn capabilities(&self) -> GpuSandboxCapabilities;

    /// O(1) CoW fork of a GCPU VRAM workspace bound to a tenant trust domain.
    async fn fork(&self, request: GpuForkToolRequest) -> Result<GpuForkToolResponse, String>;

    /// Execute a workload or `.cubin` kernel inside GCPU GPU confinement.
    async fn exec(&self, request: GpuExecToolRequest) -> Result<GpuExecToolResponse, String>;

    /// Compute a host-git-free CoW VRAM VFS diff between forked checkpoints.
    async fn diff(&self, request: GpuDiffToolRequest) -> Result<GcpuDiffResult, String>;

    /// Seal plaintext inside GCPU's `--cc-explicit` HBM-only enclave with PQC attestation.
    async fn enclave_seal(
        &self,
        request: GpuEnclaveSealToolRequest,
    ) -> Result<GpuEnclaveSealToolResponse, String>;

    /// Unseal ciphertext inside GCPU's `--cc-explicit` enclave after verifying
    /// any attached ML-DSA-65 attestation.
    async fn enclave_unseal(
        &self,
        request: GpuEnclaveUnsealToolRequest,
    ) -> Result<GpuEnclaveUnsealToolResponse, String>;
}

struct PqcAttestor {
    crypto: FipsCrypto,
    secret_key: MlDsaSecretKey,
}

impl PqcAttestor {
    fn new() -> Result<Self, String> {
        let crypto = FipsCrypto::new(FipsMode::Enabled)
            .map_err(|e| format!("FIPS IronCrypto init failed: {e}"))?;
        let secret_key = crypto
            .ml_dsa_keygen(MlDsaParameterSet::MlDsa65)
            .map_err(|e| format!("ML-DSA-65 keygen failed: {e}"))?;
        Ok(Self { crypto, secret_key })
    }

    fn public_key_b64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.secret_key.public.data)
    }

    fn sign_seal_transcript(
        &self,
        tenant_id: &str,
        sandbox_id: Option<&str>,
        sealed: &GcpuEnclaveSealResult,
    ) -> Result<GpuPqcAttestation, String> {
        let transcript = seal_transcript_bytes(
            tenant_id,
            sandbox_id,
            &sealed.key_id,
            &sealed.nonce,
            &sealed.ciphertext_b64,
            sealed.tag_b64.as_deref(),
            sealed.hbm_zero_host_plaintext,
        );
        let digest = self
            .crypto
            .sha256(&transcript)
            .map_err(|e| format!("SHA-256 transcript digest failed: {e}"))?;
        let sig = self
            .crypto
            .ml_dsa_sign(&self.secret_key, &transcript)
            .map_err(|e| format!("ML-DSA-65 sign failed: {e}"))?;
        Ok(GpuPqcAttestation {
            algorithm: "ML-DSA-65".to_string(),
            digest_hex: hex_encode(&digest),
            public_key_b64: self.public_key_b64(),
            signature_b64: base64::engine::general_purpose::STANDARD.encode(&sig.data),
        })
    }

    fn verify_unseal_transcript(
        &self,
        tenant_id: &str,
        sandbox_id: Option<&str>,
        key_id: &str,
        nonce: &str,
        ciphertext_b64: &str,
        tag_b64: Option<&str>,
        att: &GpuPqcAttestation,
    ) -> Result<(), String> {
        if att.algorithm != "ML-DSA-65" {
            return Err(format!(
                "unsupported PQC attestation algorithm {:?}; expected ML-DSA-65",
                att.algorithm
            ));
        }
        let transcript = seal_transcript_bytes(
            tenant_id,
            sandbox_id,
            key_id,
            nonce,
            ciphertext_b64,
            tag_b64,
            true,
        );
        let digest = self
            .crypto
            .sha256(&transcript)
            .map_err(|e| format!("SHA-256 verification failed: {e}"))?;
        let expected_hex = hex_encode(&digest);
        if expected_hex != att.digest_hex {
            return Err(
                "enclave PQC attestation transcript digest mismatch (tampered envelope or tenant)"
                    .to_string(),
            );
        }

        let pk_bytes = base64::engine::general_purpose::STANDARD
            .decode(&att.public_key_b64)
            .map_err(|e| format!("invalid attestation public key base64: {e}"))?;
        // Verify against this host's key, never the one the envelope carries:
        // anyone can sign a transcript with a key of their own and attach it.
        if pk_bytes != self.secret_key.public.data {
            return Err(
                "enclave PQC attestation was not signed by this host's attestation key \
                 (forged, or sealed by another process: the key lives as long as the host)"
                    .to_string(),
            );
        }
        let sig_bytes = base64::engine::general_purpose::STANDARD
            .decode(&att.signature_b64)
            .map_err(|e| format!("invalid attestation signature base64: {e}"))?;

        let pk = MlDsaPublicKey {
            data: self.secret_key.public.data.clone(),
            parameter_set: MlDsaParameterSet::MlDsa65,
        };
        let sig = MlDsaSignature {
            data: sig_bytes,
            parameter_set: MlDsaParameterSet::MlDsa65,
        };
        let ok = self
            .crypto
            .ml_dsa_verify(&pk, &transcript, &sig)
            .map_err(|e| format!("ML-DSA-65 verification error: {e}"))?;
        if !ok {
            return Err("ML-DSA-65 signature verification failed for enclave envelope".to_string());
        }
        Ok(())
    }
}

fn seal_transcript_bytes(
    tenant_id: &str,
    sandbox_id: Option<&str>,
    key_id: &str,
    nonce: &str,
    ciphertext_b64: &str,
    tag_b64: Option<&str>,
    hbm_zero_host_plaintext: bool,
) -> Vec<u8> {
    format!(
        "ih2-gcpu-enclave-v1|tenant={}|sbx={}|key={}|nonce={}|ct={}|tag={}|hbm_zero={}",
        tenant_id.trim(),
        sandbox_id.unwrap_or(""),
        key_id,
        nonce,
        ciphertext_b64,
        tag_b64.unwrap_or(""),
        hbm_zero_host_plaintext
    )
    .into_bytes()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[derive(Debug, Clone)]
struct ActiveForkLease {
    binding: GpuTrustDomainBinding,
}

/// A [`GpuSandboxHost`] backed by [`GpuSandbox`], enforcing GCPU's
/// `1 non-MIG GPU context = 1 tenant` rule and IronCrypto ML-DSA-65 PQC
/// enclave attestations.
pub struct LocalGpuSandboxHost {
    sandbox: Arc<GpuSandbox>,
    fork_leases: RwLock<HashMap<String, ActiveForkLease>>,
    ephemeral_leases: RwLock<Vec<GpuTrustDomainBinding>>,
    pqc_attestor: Option<PqcAttestor>,
}

impl LocalGpuSandboxHost {
    /// Probe the local host passively (Windows/WSL2 will fail closed with
    /// `SandboxError::Unsupported` on any execution/fork/enclave call).
    pub fn new() -> Self {
        Self::with_sandbox(Arc::new(GpuSandbox::new()))
    }

    /// Connect to a local or authenticated remote Linux GCPU worker.
    pub fn connect(transport: GcpuTransportConfig) -> Result<Self, String> {
        let sandbox = GpuSandbox::connect(transport).map_err(|e| e.to_string())?;
        Ok(Self::with_sandbox(Arc::new(sandbox)))
    }

    /// Wrap an already-probed [`GpuSandbox`].
    pub fn with_sandbox(sandbox: Arc<GpuSandbox>) -> Self {
        let pqc_attestor = PqcAttestor::new().ok();
        Self {
            sandbox,
            fork_leases: RwLock::new(HashMap::new()),
            ephemeral_leases: RwLock::new(Vec::new()),
            pqc_attestor,
        }
    }

    /// Release a tracked CoW fork lease for `tenant_id`, freeing its GPU
    /// trust-domain slot once no other leases remain for that tenant.
    pub fn release_sandbox(&self, tenant_id: &str, sandbox_id: &str) -> Result<(), String> {
        let req_tenant = tenant_id.trim();
        let mut leases = self.fork_leases.write();
        if let Some(existing) = leases.get(sandbox_id) {
            if existing.binding.tenant_id != req_tenant {
                return Err(format!(
                    "trust-domain conflict: sandbox '{sandbox_id}' belongs to tenant '{}', refusing release by '{req_tenant}'",
                    existing.binding.tenant_id
                ));
            }
            leases.remove(sandbox_id);
        }
        Ok(())
    }

    fn resolved_binding(
        &self,
        tenant_id: &str,
        device_id: Option<&str>,
        pci_address: Option<&str>,
        mig_slice_id: Option<&str>,
    ) -> GpuTrustDomainBinding {
        let probe_dev = self.sandbox.probe().device.as_ref();
        let resolved_dev = device_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| probe_dev.map(|d| d.device_id.clone()))
            .unwrap_or_else(|| "gpu-0".to_string());
        let resolved_pci = pci_address
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("pci::{resolved_dev}"));
        let resolved_mig = mig_slice_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| probe_dev.and_then(|d| d.mig_slice_id.clone()));
        GpuTrustDomainBinding::new(resolved_dev, resolved_pci, resolved_mig, tenant_id.trim())
    }

    fn check_and_record_trust_domain(
        &self,
        tenant_id: &str,
        sandbox_id: Option<&str>,
        device_id: Option<&str>,
        pci_address: Option<&str>,
        mig_slice_id: Option<&str>,
        persist_ephemeral: bool,
    ) -> Result<GpuTrustDomainBinding, String> {
        let req_tenant = tenant_id.trim();
        if req_tenant.is_empty() {
            return Err("tenant_id must not be empty".to_string());
        }

        // First verify sandbox_id ownership if referenced.
        let leases = self.fork_leases.read();
        if let Some(sbx_id) = sandbox_id {
            if let Some(existing) = leases.get(sbx_id) {
                if existing.binding.tenant_id != req_tenant {
                    return Err(format!(
                        "GCPU trust-domain conflict: sandbox '{sbx_id}' is bound to tenant '{}', refusing tenant '{req_tenant}'",
                        existing.binding.tenant_id
                    ));
                }
            }
        }

        let candidate = self.resolved_binding(req_tenant, device_id, pci_address, mig_slice_id);
        let mut active: Vec<GpuTrustDomainBinding> =
            leases.values().map(|l| l.binding.clone()).collect();
        drop(leases);

        let mut ephemeral = self.ephemeral_leases.write();
        active.extend(ephemeral.iter().cloned());

        // Also check whether the GCPU probe itself already reported another tenant
        // holding this non-MIG device.
        if let Some(ref probe_dev) = self.sandbox.probe().device {
            if let Some(ref probe_tenant) = probe_dev.trust_domain_tenant_id {
                active.push(GpuTrustDomainBinding::new(
                    probe_dev.device_id.clone(),
                    format!("pci::{}", probe_dev.device_id),
                    probe_dev.mig_slice_id.clone(),
                    probe_tenant.clone(),
                ));
            }
        }

        validate_non_mig_gpu_trust_domain(&active, &candidate).map_err(|err| match err {
            GpuTrustDomainError::EmptyTenant => "tenant_id must not be empty".to_string(),
            GpuTrustDomainError::Conflict(msg) => msg,
        })?;

        if persist_ephemeral {
            ephemeral.push(candidate.clone());
        }
        Ok(candidate)
    }

    fn verify_sandbox_ownership(&self, tenant_id: &str, sandbox_id: &str) -> Result<(), String> {
        let req_tenant = tenant_id.trim();
        if req_tenant.is_empty() {
            return Err("tenant_id must not be empty".to_string());
        }
        let leases = self.fork_leases.read();
        if let Some(existing) = leases.get(sandbox_id) {
            if existing.binding.tenant_id != req_tenant {
                return Err(format!(
                    "GCPU trust-domain conflict: sandbox '{sandbox_id}' is bound to tenant '{}', refusing tenant '{req_tenant}'",
                    existing.binding.tenant_id
                ));
            }
        }
        Ok(())
    }
}

impl Default for LocalGpuSandboxHost {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl GpuSandboxHost for LocalGpuSandboxHost {
    async fn capabilities(&self) -> GpuSandboxCapabilities {
        let probe = self.sandbox.probe().clone();
        let controls = self.sandbox.controls();
        let mut unavailable = BTreeMap::new();
        for control in Control::GPU_ALL {
            if !controls.enforces(control) {
                unavailable.insert(
                    control.to_string(),
                    controls
                        .reason(control)
                        .unwrap_or("unavailable on this GPU host")
                        .to_string(),
                );
            }
        }
        GpuSandboxCapabilities {
            backend: self.sandbox.name().to_string(),
            os: probe.os.clone(),
            arch: probe.arch.clone(),
            is_wsl2: probe.is_wsl2,
            cuda_driver_available: probe.cuda_driver_available,
            cuda_version: probe.cuda_version.clone(),
            mps_available: probe.mps_available,
            gcpu_runtime_available: probe.gcpu_runtime_available,
            cc_explicit_available: probe.cc_explicit_available,
            trust_domain_isolated: probe.trust_domain_isolated,
            device: probe.device.clone(),
            enforced: controls.enforced().iter().map(|c| c.to_string()).collect(),
            unavailable,
            failure_reason: probe.failure_reason.clone(),
            pqc_attestation_algorithm: self.pqc_attestor.as_ref().map(|_| "ML-DSA-65".to_string()),
            pqc_public_key_b64: self.pqc_attestor.as_ref().map(PqcAttestor::public_key_b64),
        }
    }

    async fn fork(&self, request: GpuForkToolRequest) -> Result<GpuForkToolResponse, String> {
        let binding = self.check_and_record_trust_domain(
            &request.tenant_id,
            request.base_sandbox_id.as_deref(),
            request.device_id.as_deref(),
            request.pci_address.as_deref(),
            request.mig_slice_id.as_deref(),
            false,
        )?;

        let sandbox = Arc::clone(&self.sandbox);
        let fork_req = GcpuForkRequest {
            parent_id: request.base_sandbox_id.clone(),
            tenant_id: Some(binding.tenant_id.clone()),
            vram_arena_bytes: Some(request.vram_arena_bytes.unwrap_or(DEFAULT_VRAM_ARENA_BYTES)),
            no_host_network: request.no_host_network.unwrap_or(true),
            encrypted_enclave: request.encrypted_enclave,
        };

        let forked: GcpuForkResult = tokio::task::spawn_blocking(move || {
            let client = sandbox.client().map_err(|e| e.to_string())?;
            client.fork(&fork_req).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("GPU sandbox fork task failed: {e}"))??;

        let mut recorded_binding = binding.clone();
        if let Some(ref dev) = forked.device {
            recorded_binding.device_id = dev.device_id.clone();
            if dev.mig_slice_id.is_some() {
                recorded_binding.mig_slice_id = dev.mig_slice_id.clone();
            }
        }
        self.fork_leases.write().insert(
            forked.sandbox_id.clone(),
            ActiveForkLease {
                binding: recorded_binding.clone(),
            },
        );

        Ok(GpuForkToolResponse {
            sandbox_id: forked.sandbox_id,
            parent_id: forked.parent_id,
            cow_overlay_bytes: forked.cow_overlay_bytes,
            fork_latency_us: forked.fork_latency_us,
            tenant_id: recorded_binding.tenant_id,
            device_id: recorded_binding.device_id,
            mig_slice_id: recorded_binding.mig_slice_id,
            device: forked.device,
        })
    }

    async fn exec(&self, request: GpuExecToolRequest) -> Result<GpuExecToolResponse, String> {
        let _binding = self.check_and_record_trust_domain(
            &request.tenant_id,
            request.sandbox_id.as_deref(),
            request.device_id.as_deref(),
            request.pci_address.as_deref(),
            request.mig_slice_id.as_deref(),
            true,
        )?;
        let (command, spec) = request.build()?;
        let sandbox = Arc::clone(&self.sandbox);

        let (output, telemetry) = tokio::task::spawn_blocking(move || {
            let out = sandbox.run(&command, &spec).map_err(|e| e.to_string())?;
            let telem = sandbox.last_telemetry();
            Ok::<_, String>((out, telem))
        })
        .await
        .map_err(|e| format!("GPU sandbox exec task failed: {e}"))??;

        Ok(GpuExecToolResponse {
            exit_code: output.exit_code,
            signal: output.signal,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            killed_by: output.killed_by.map(|c| c.to_string()),
            unenforced: output.unenforced.iter().map(|c| c.to_string()).collect(),
            telemetry,
        })
    }

    async fn diff(&self, request: GpuDiffToolRequest) -> Result<GcpuDiffResult, String> {
        self.verify_sandbox_ownership(&request.tenant_id, &request.sandbox_id)?;
        let sandbox = Arc::clone(&self.sandbox);
        let diff_req = GcpuDiffRequest {
            sandbox_id: request.sandbox_id,
            base_sandbox_id: request.base_sandbox_id,
            tenant_id: Some(request.tenant_id.trim().to_string()),
            include_patch: request.include_patch,
        };
        tokio::task::spawn_blocking(move || {
            let client = sandbox.client().map_err(|e| e.to_string())?;
            client.diff(&diff_req).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("GPU sandbox diff task failed: {e}"))?
    }

    async fn enclave_seal(
        &self,
        request: GpuEnclaveSealToolRequest,
    ) -> Result<GpuEnclaveSealToolResponse, String> {
        let tenant = request.tenant_id.trim().to_string();
        if tenant.is_empty() {
            return Err("tenant_id must not be empty".to_string());
        }
        if let Some(ref sbx_id) = request.sandbox_id {
            self.verify_sandbox_ownership(&tenant, sbx_id)?;
        }

        let sandbox = Arc::clone(&self.sandbox);
        let sandbox_id_copy = request.sandbox_id.clone();
        let seal_req = GcpuEnclaveSealRequest {
            sandbox_id: request.sandbox_id,
            plaintext_b64: request.plaintext_b64,
            aad_b64: request.aad_b64,
            tenant_id: Some(tenant.clone()),
        };

        let envelope = tokio::task::spawn_blocking(move || {
            let client = sandbox.client().map_err(|e| e.to_string())?;
            client.enclave_seal(&seal_req).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("GPU enclave seal task failed: {e}"))??;

        let pqc_attestation = self
            .pqc_attestor
            .as_ref()
            .map(|att| att.sign_seal_transcript(&tenant, sandbox_id_copy.as_deref(), &envelope))
            .transpose()?;

        Ok(GpuEnclaveSealToolResponse {
            envelope,
            pqc_attestation,
        })
    }

    async fn enclave_unseal(
        &self,
        request: GpuEnclaveUnsealToolRequest,
    ) -> Result<GpuEnclaveUnsealToolResponse, String> {
        let tenant = request.tenant_id.trim().to_string();
        if tenant.is_empty() {
            return Err("tenant_id must not be empty".to_string());
        }
        if let Some(ref sbx_id) = request.sandbox_id {
            self.verify_sandbox_ownership(&tenant, sbx_id)?;
        }

        let mut pqc_verified = false;
        if let Some(ref att) = request.pqc_attestation {
            let Some(ref attestor) = self.pqc_attestor else {
                return Err("PQC attestor unavailable to verify ML-DSA-65 attestation".to_string());
            };
            attestor.verify_unseal_transcript(
                &tenant,
                request.sandbox_id.as_deref(),
                &request.key_id,
                &request.nonce,
                &request.ciphertext_b64,
                request.tag_b64.as_deref(),
                att,
            )?;
            pqc_verified = true;
        }

        let sandbox = Arc::clone(&self.sandbox);
        let unseal_req = GcpuEnclaveUnsealRequest {
            sandbox_id: request.sandbox_id,
            key_id: request.key_id,
            nonce: request.nonce,
            ciphertext_b64: request.ciphertext_b64,
            tag_b64: request.tag_b64,
            aad_b64: request.aad_b64,
            tenant_id: Some(tenant),
        };
        let unsealed = tokio::task::spawn_blocking(move || {
            let client = sandbox.client().map_err(|e| e.to_string())?;
            client
                .enclave_unseal(&unseal_req)
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("GPU enclave unseal task failed: {e}"))??;

        Ok(GpuEnclaveUnsealToolResponse {
            unsealed,
            pqc_verified,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealed() -> GcpuEnclaveSealResult {
        GcpuEnclaveSealResult {
            key_id: "k1".to_string(),
            nonce: "n1".to_string(),
            ciphertext_b64: "Y2lwaGVy".to_string(),
            tag_b64: Some("dGFn".to_string()),
            algorithm: default_alg_for_tests(),
            hbm_zero_host_plaintext: true,
        }
    }

    fn default_alg_for_tests() -> String {
        "X25519+HKDF-SHA256+ChaCha20-Poly1305".to_string()
    }

    fn verify(by: &PqcAttestor, att: &GpuPqcAttestation) -> Result<(), String> {
        let s = sealed();
        by.verify_unseal_transcript(
            "tenant-a",
            Some("sbx-1"),
            &s.key_id,
            &s.nonce,
            &s.ciphertext_b64,
            s.tag_b64.as_deref(),
            att,
        )
    }

    #[test]
    fn an_attestation_signed_with_another_key_is_refused() {
        let host = PqcAttestor::new().expect("host attestor");
        let forger = PqcAttestor::new().expect("forger attestor");

        let genuine = host
            .sign_seal_transcript("tenant-a", Some("sbx-1"), &sealed())
            .unwrap();
        verify(&host, &genuine).expect("the host's own attestation verifies");

        // A self-consistent forgery: signed and keyed by someone else.
        let forged = forger
            .sign_seal_transcript("tenant-a", Some("sbx-1"), &sealed())
            .unwrap();
        let err = verify(&host, &forged).expect_err("a forged key must not verify");
        assert!(err.contains("not signed by this host"), "got: {err}");

        // The host's key with a signature it did not make.
        let mut spliced = forged.clone();
        spliced.public_key_b64 = genuine.public_key_b64.clone();
        let err = verify(&host, &spliced).expect_err("a spliced signature must not verify");
        assert!(err.contains("verification failed"), "got: {err}");
    }
}
