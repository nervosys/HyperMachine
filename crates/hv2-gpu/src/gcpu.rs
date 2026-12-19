//! GCPU standalone GPU sandbox trust-domain and host-support primitives.
//!
//! GCPU runs standalone GPU sandboxes (`libsbx_sandbox_gpu.so` /
//! `gcpu_sandbox_serve.py`) exclusively on Linux x86-64 hosts with CUDA,
//! CUDA MPS, and single-tenant or MIG hardware isolation. On Windows WDDM,
//! WSL2, or non-x86-64 hosts, host probing stays strictly passive (never
//! initializing CUDA, Vulkan, or wgpu on local display/compute GPUs) and
//! reports [`GpuError::Unsupported`].

use serde::{Deserialize, Serialize};

pub use hv2_sandbox::{
    validate_non_mig_gpu_trust_domain, GpuTrustDomainBinding, GpuTrustDomainError,
};

use crate::{GpuError, Result};

/// Minimum NVIDIA compute capability required for GCPU PTX/cubin enclave
/// and MPS arena isolation (`sm_80`, Ampere).
pub const MIN_GCPU_COMPUTE_CAPABILITY: u32 = 80;

/// Passive summary of whether the local host satisfies GCPU's runtime prerequisites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuHostSupportReport {
    /// Operating system string (`std::env::consts::OS`).
    pub os: String,
    /// CPU architecture string (`std::env::consts::ARCH`).
    pub arch: String,
    /// True when running under Windows Subsystem for Linux (WSL2/WSL1).
    pub is_wsl2: bool,
    /// True when CUDA MPS control pipe / environment markers are present.
    pub mps_available: bool,
    /// True when a local GCPU standalone GPU sandbox can execute on this host.
    pub supported: bool,
    /// Human-readable reason when `supported == false`.
    pub unsupported_reason: Option<String>,
}

/// GCPU-relevant topology and trust-domain state for one GPU or MIG slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuSandboxFabricInfo {
    /// Unique device identifier.
    pub device_id: String,
    /// PCIe BDF address of the backing physical GPU.
    pub pci_address: String,
    /// GPU model name.
    pub model: String,
    /// Total VRAM in bytes.
    pub vram_bytes: u64,
    /// CUDA compute capability (e.g., `80` for `sm_80`, `90` for `sm_90`).
    pub compute_capability: u32,
    /// Whether CUDA MPS is active for this device.
    pub mps_available: bool,
    /// Optional MIG slice identifier (`None` for a whole non-MIG GPU).
    pub mig_slice_id: Option<String>,
    /// Unreserved VRAM remaining for GCPU sandbox arenas, in MiB.
    pub sandbox_vram_free_mib: u64,
    /// Currently bound trust-domain tenant (`1 non-MIG GPU context = 1 tenant`).
    pub trust_domain_tenant_id: Option<String>,
}

impl GpuSandboxFabricInfo {
    /// Verify that a candidate tenant can safely share or acquire this device's
    /// GCPU trust domain without violating `1 non-MIG GPU context = 1 tenant`.
    pub fn validate_tenant_access(&self, requested_tenant_id: &str) -> Result<()> {
        let candidate = GpuTrustDomainBinding::new(
            self.device_id.clone(),
            self.pci_address.clone(),
            self.mig_slice_id.clone(),
            requested_tenant_id,
        );
        if let Some(existing_tenant) = &self.trust_domain_tenant_id {
            let existing = GpuTrustDomainBinding::new(
                self.device_id.clone(),
                self.pci_address.clone(),
                self.mig_slice_id.clone(),
                existing_tenant.clone(),
            );
            validate_gpu_tenant_binding(&[existing], &candidate)
        } else {
            validate_gpu_tenant_binding(&[], &candidate)
        }
    }

    /// Return `Ok(())` when this device satisfies local GCPU host prerequisites
    /// (MPS enabled, Ampere+ compute capability, and local Linux x86-64 host).
    pub fn ensure_local_gcpu_ready(&self) -> Result<()> {
        let host = detect_local_gpu_sandbox_support();
        if !host.supported {
            return Err(GpuError::Unsupported(
                host.unsupported_reason.unwrap_or_else(|| {
                    "GCPU GPU sandbox requires Linux x86-64 with CUDA MPS".to_string()
                }),
            ));
        }
        if !self.mps_available {
            return Err(GpuError::Unsupported(format!(
                "device {} does not have CUDA MPS enabled",
                self.device_id
            )));
        }
        if self.compute_capability < MIN_GCPU_COMPUTE_CAPABILITY {
            return Err(GpuError::Unsupported(format!(
                "device {} has compute capability sm_{} below required sm_{}",
                self.device_id, self.compute_capability, MIN_GCPU_COMPUTE_CAPABILITY
            )));
        }
        Ok(())
    }
}

/// Enforce GCPU's `1 non-MIG GPU context = 1 tenant` invariant across active
/// GPU trust-domain bindings, mapping conflict diagnostics into [`GpuError`].
pub fn validate_gpu_tenant_binding(
    existing_bindings: &[GpuTrustDomainBinding],
    requested: &GpuTrustDomainBinding,
) -> Result<()> {
    validate_non_mig_gpu_trust_domain(existing_bindings, requested).map_err(|err| match err {
        GpuTrustDomainError::EmptyTenant => GpuError::InvalidOperation(
            "tenant_id must not be empty when binding a GCPU GPU trust domain".to_string(),
        ),
        GpuTrustDomainError::Conflict(msg) => GpuError::TrustDomainConflict(msg),
    })
}

/// Passively inspect host OS, architecture, WSL2 markers, and CUDA MPS pipe
/// markers without initializing CUDA, Vulkan, or wgpu (safe on workstations
/// where GPUs serve other live workloads).
#[must_use]
pub fn detect_local_gpu_sandbox_support() -> GpuHostSupportReport {
    let probe = hv2_sandbox::GpuHostProbe::probe_local();
    let unsupported_reason = if probe.is_executable() {
        None
    } else {
        Some(
            probe
                .failure_reason
                .clone()
                .unwrap_or_else(|| probe.refusal_summary()),
        )
    };

    GpuHostSupportReport {
        os: probe.os,
        arch: probe.arch,
        is_wsl2: probe.is_wsl2,
        mps_available: probe.mps_available,
        supported: unsupported_reason.is_none(),
        unsupported_reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_different_tenants_on_same_non_mig_gpu() {
        let existing = [GpuTrustDomainBinding::new(
            "gpu-0000:3b:00.0",
            "0000:3b:00.0",
            None,
            "tenant-alpha",
        )];
        let conflicting =
            GpuTrustDomainBinding::new("gpu-0000:3b:00.0", "0000:3b:00.0", None, "tenant-beta");

        let err = validate_gpu_tenant_binding(&existing, &conflicting).unwrap_err();
        assert!(matches!(err, GpuError::TrustDomainConflict(_)));
        assert!(err.to_string().contains("tenant-alpha"));
        assert!(err.to_string().contains("tenant-beta"));
    }

    #[test]
    fn refuses_distinct_device_ids_sharing_non_mig_pci_address() {
        let existing = [GpuTrustDomainBinding::new(
            "gpu-0",
            "0000:86:00.0",
            None,
            "tenant-alpha",
        )];
        let second_context_same_pci =
            GpuTrustDomainBinding::new("gpu-0-ctx-2", "0000:86:00.0", None, "tenant-beta");

        let err = validate_gpu_tenant_binding(&existing, &second_context_same_pci).unwrap_err();
        assert!(matches!(err, GpuError::TrustDomainConflict(_)));
    }

    #[test]
    fn allows_same_tenant_reuse_on_same_non_mig_gpu() {
        let existing = [GpuTrustDomainBinding::new(
            "gpu-0000:3b:00.0",
            "0000:3b:00.0",
            None,
            "tenant-alpha",
        )];
        let same_tenant =
            GpuTrustDomainBinding::new("gpu-0000:3b:00.0", "0000:3b:00.0", None, "tenant-alpha");

        assert!(validate_gpu_tenant_binding(&existing, &same_tenant).is_ok());
    }

    #[test]
    fn allows_distinct_tenants_on_separate_mig_slices() {
        let existing = [GpuTrustDomainBinding::new(
            "gpu-0-mig-0",
            "0000:3b:00.0",
            Some("MIG-0000-01".to_string()),
            "tenant-alpha",
        )];
        let separate_mig = GpuTrustDomainBinding::new(
            "gpu-0-mig-1",
            "0000:3b:00.0",
            Some("MIG-0000-02".to_string()),
            "tenant-beta",
        );

        assert!(validate_gpu_tenant_binding(&existing, &separate_mig).is_ok());
    }

    #[test]
    fn refuses_different_tenants_on_same_mig_slice() {
        let existing = [GpuTrustDomainBinding::new(
            "gpu-0-mig-0",
            "0000:3b:00.0",
            Some("MIG-0000-01".to_string()),
            "tenant-alpha",
        )];
        let same_mig = GpuTrustDomainBinding::new(
            "gpu-0-mig-0-dup",
            "0000:3b:00.0",
            Some("MIG-0000-01".to_string()),
            "tenant-beta",
        );

        let err = validate_gpu_tenant_binding(&existing, &same_mig).unwrap_err();
        assert!(matches!(err, GpuError::TrustDomainConflict(_)));
    }

    #[test]
    fn refuses_empty_tenant_id() {
        let req = GpuTrustDomainBinding::new("gpu-0", "0000:3b:00.0", None, "   ");
        let err = validate_gpu_tenant_binding(&[], &req).unwrap_err();
        assert!(matches!(err, GpuError::InvalidOperation(_)));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_host_probe_reports_unsupported_passively() {
        let report = detect_local_gpu_sandbox_support();
        assert!(!report.supported);
        assert_eq!(report.os, "windows");
        assert!(report.unsupported_reason.is_some());

        let device = GpuSandboxFabricInfo {
            device_id: "gpu-mock-0".to_string(),
            pci_address: "0000:3b:00.0".to_string(),
            model: "Mock-H100".to_string(),
            vram_bytes: 80 * 1024 * 1024 * 1024,
            compute_capability: 90,
            mps_available: true,
            mig_slice_id: None,
            sandbox_vram_free_mib: 64 * 1024,
            trust_domain_tenant_id: None,
        };
        assert!(matches!(
            device.ensure_local_gcpu_ready(),
            Err(GpuError::Unsupported(_))
        ));
    }
}
