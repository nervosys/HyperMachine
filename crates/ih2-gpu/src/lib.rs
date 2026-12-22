//! GPU virtualization for IronHypervisor

#![allow(dead_code)]

pub mod gcpu;
pub mod passthrough;

#[cfg(feature = "wgpu-backend")]
pub mod vgpu;

use thiserror::Error;

pub use gcpu::{
    detect_local_gpu_sandbox_support, validate_gpu_tenant_binding, GpuHostSupportReport,
    GpuSandboxFabricInfo, GpuTrustDomainBinding,
};

#[derive(Error, Debug)]
pub enum GpuError {
    #[error("GPU not available: {0}")]
    NotAvailable(String),

    #[error("GPU initialization failed: {0}")]
    InitFailed(String),

    #[error("Unsupported operation: {0}")]
    Unsupported(String),

    #[error("Invalid operation: {0}")]
    InvalidOperation(String),

    #[error("Trust-domain conflict: {0}")]
    TrustDomainConflict(String),

    #[error("I/O error: {0}")]
    IoError(String),
}

pub type Result<T> = std::result::Result<T, GpuError>;
