//! Capacity Reservations and SLA-Aligned VM Classes
//!
//! Provides reserved capacity blocks, committed-use contracts, and
//! SLA tiers that map to scheduling guarantees. Operators can define
//! VM classes (e.g., "secure-gpu-premium") with guaranteed resource
//! allocation, priority scheduling, and uptime SLAs.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use crate::topology::{
    GpuDevice, GpuPlacement, GpuRequirements, GpuSandboxPlacementRequest, GpuTopologyMap,
    TopologyError,
};
use hv2_gpu::{validate_gpu_tenant_binding, GpuError, GpuTrustDomainBinding};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

/// Capacity operation result
pub type CapacityResult<T> = Result<T, CapacityError>;

/// Capacity errors
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CapacityError {
    /// Reservation not found
    #[error("Reservation not found: {0}")]
    ReservationNotFound(String),

    /// Insufficient capacity to fulfil reservation
    #[error("Insufficient capacity: need {needed}, available {available} ({resource})")]
    InsufficientCapacity {
        resource: String,
        needed: u64,
        available: u64,
    },

    /// VM class not found
    #[error("VM class not found: {0}")]
    VmClassNotFound(String),

    /// Reservation expired
    #[error("Reservation expired: {0}")]
    Expired(String),

    /// Duplicate name
    #[error("Duplicate: {0}")]
    Duplicate(String),

    /// Invalid configuration
    #[error("Invalid config: {0}")]
    InvalidConfig(String),

    /// GCPU non-MIG single-tenant trust-domain collision
    #[error(
        "GPU trust-domain conflict on {device_id}: bound to tenant '{existing_tenant}', refusing tenant '{requested_tenant}'"
    )]
    TrustDomainConflict {
        device_id: String,
        existing_tenant: String,
        requested_tenant: String,
    },
}

/// SLA tier with uptime guarantees
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SlaTier {
    /// Best-effort, no guarantees (preemptible)
    BestEffort,
    /// Standard SLA (99.9% availability)
    Standard,
    /// Premium SLA (99.95% availability, priority scheduling)
    Premium,
    /// Dedicated SLA (99.99% availability, dedicated hosts)
    Dedicated,
}

impl SlaTier {
    /// Target availability percentage
    pub fn target_availability(&self) -> f64 {
        match self {
            Self::BestEffort => 0.0,
            Self::Standard => 99.9,
            Self::Premium => 99.95,
            Self::Dedicated => 99.99,
        }
    }

    /// Scheduling priority boost (added to workload priority)
    pub fn priority_boost(&self) -> u32 {
        match self {
            Self::BestEffort => 0,
            Self::Standard => 10,
            Self::Premium => 50,
            Self::Dedicated => 100,
        }
    }

    /// Whether workloads in this tier can be preempted
    pub fn preemptible(&self) -> bool {
        matches!(self, Self::BestEffort)
    }
}

/// VM class definition
///
/// Represents a named, pre-configured VM shape with guaranteed
/// resource allocation and SLA properties. Operators define these
/// as product SKUs for tenants.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmClass {
    /// Class name (e.g., "gpu-a100-4x-premium")
    pub name: String,
    /// Human-readable description
    pub description: String,
    /// Guaranteed vCPUs
    pub vcpus: u32,
    /// Guaranteed memory in bytes
    pub memory_bytes: u64,
    /// Number of GPUs
    pub gpu_count: u32,
    /// GPU model requirement (empty = any)
    pub gpu_model: String,
    /// Minimum VRAM per GPU in bytes (0 = any). Drives topology placement.
    #[serde(default)]
    pub gpu_min_vram_bytes: u64,
    /// Minimum GPU compute capability (e.g. 80 = A100, 90 = H100; 0 = any).
    #[serde(default)]
    pub gpu_min_compute_capability: u32,
    /// Require NVLink/NVSwitch between all GPUs in the placement.
    #[serde(default)]
    pub gpu_require_nvlink: bool,
    /// Require all GPUs on the same NUMA node.
    #[serde(default)]
    pub gpu_same_numa: bool,
    /// Minimum aggregate interconnect bandwidth in GB/s (0 = any).
    #[serde(default)]
    pub gpu_min_bandwidth_gbps: f64,
    /// SLA tier
    pub sla_tier: SlaTier,
    /// Whether this class requires dedicated (non-shared) hosts
    pub dedicated_host: bool,
    /// Rate per hour in USD
    pub rate_per_hour: f64,
    /// Maximum instances of this class across the fleet
    pub max_instances: u32,
    /// Currently active instances
    pub active_instances: u32,
}

impl VmClass {
    /// Create a new VM class
    pub fn new(name: impl Into<String>, sla_tier: SlaTier) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            vcpus: 2,
            memory_bytes: 4 * 1024 * 1024 * 1024,
            gpu_count: 0,
            gpu_model: String::new(),
            gpu_min_vram_bytes: 0,
            gpu_min_compute_capability: 0,
            gpu_require_nvlink: false,
            gpu_same_numa: false,
            gpu_min_bandwidth_gbps: 0.0,
            sla_tier,
            dedicated_host: false,
            rate_per_hour: 0.0,
            max_instances: u32::MAX,
            active_instances: 0,
        }
    }

    /// Builder: set description
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = desc.into();
        self
    }

    /// Builder: set vCPUs
    pub fn vcpus(mut self, n: u32) -> Self {
        self.vcpus = n;
        self
    }

    /// Builder: set memory
    pub fn memory(mut self, bytes: u64) -> Self {
        self.memory_bytes = bytes;
        self
    }

    /// Builder: set GPU count and model
    pub fn gpus(mut self, count: u32, model: impl Into<String>) -> Self {
        self.gpu_count = count;
        self.gpu_model = model.into();
        self
    }

    /// Builder: minimum VRAM per GPU in bytes.
    pub fn gpu_min_vram(mut self, bytes: u64) -> Self {
        self.gpu_min_vram_bytes = bytes;
        self
    }

    /// Builder: minimum GPU compute capability (e.g. 80 = A100, 90 = H100).
    pub fn gpu_compute_capability(mut self, cc: u32) -> Self {
        self.gpu_min_compute_capability = cc;
        self
    }

    /// Builder: require NVLink/NVSwitch between all GPUs.
    pub fn gpu_nvlink(mut self) -> Self {
        self.gpu_require_nvlink = true;
        self
    }

    /// Builder: require all GPUs on the same NUMA node.
    pub fn gpu_same_numa_node(mut self) -> Self {
        self.gpu_same_numa = true;
        self
    }

    /// Builder: minimum aggregate interconnect bandwidth in GB/s.
    pub fn gpu_min_bandwidth(mut self, gbps: f64) -> Self {
        self.gpu_min_bandwidth_gbps = gbps;
        self
    }

    /// Translate this class's GPU attributes into topology [`GpuRequirements`].
    ///
    /// Returns `None` for CPU-only classes (`gpu_count == 0`). This is the bridge
    /// from a billed VM SKU to the bandwidth/NUMA/NVLink-aware placement engine:
    /// the result feeds [`GpuTopologyMap::find_placement`], so a reservation can
    /// be validated against real hardware instead of an opaque model string.
    pub fn gpu_requirements(&self) -> Option<GpuRequirements> {
        if self.gpu_count == 0 {
            return None;
        }
        Some(GpuRequirements {
            gpu_count: self.gpu_count,
            min_vram_bytes: self.gpu_min_vram_bytes,
            min_compute_capability: self.gpu_min_compute_capability,
            same_numa: self.gpu_same_numa,
            require_nvlink: self.gpu_require_nvlink,
            prefer_colocated: true,
            min_bandwidth_gbps: self.gpu_min_bandwidth_gbps,
        })
    }

    /// Builder: set hourly rate
    pub fn rate(mut self, usd_per_hour: f64) -> Self {
        self.rate_per_hour = usd_per_hour;
        self
    }

    /// Builder: set max instances
    pub fn max(mut self, n: u32) -> Self {
        self.max_instances = n;
        self
    }

    /// Builder: require dedicated hosts
    pub fn dedicated(mut self) -> Self {
        self.dedicated_host = true;
        self
    }

    /// Check if another instance can be launched
    pub fn has_capacity(&self) -> bool {
        self.active_instances < self.max_instances
    }
}

/// Reservation state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReservationState {
    /// Reservation is active
    Active,
    /// Reservation is fully consumed (all slots in use)
    FullyUtilized,
    /// Reservation has expired
    Expired,
    /// Reservation was cancelled
    Cancelled,
}

/// A capacity reservation
///
/// Guarantees a block of resources for a tenant over a time window.
/// Resources reserved are not available to best-effort workloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reservation {
    /// Unique reservation ID
    pub id: String,
    /// Tenant or account that owns the reservation
    pub tenant_id: String,
    /// VM class reserved
    pub vm_class: String,
    /// Number of instances reserved
    pub instance_count: u32,
    /// Instances currently in use
    pub instances_used: u32,
    /// Reservation start time
    pub starts_at: SystemTime,
    /// Reservation end time
    pub expires_at: SystemTime,
    /// Current state
    pub state: ReservationState,
    /// Created timestamp
    pub created_at: SystemTime,
}

impl Reservation {
    /// Available (unused) instance count
    pub fn available(&self) -> u32 {
        self.instance_count.saturating_sub(self.instances_used)
    }

    /// Whether the reservation has unused capacity
    pub fn has_available(&self) -> bool {
        self.available() > 0 && self.state == ReservationState::Active
    }

    /// Check if the reservation covers the current time
    pub fn is_current(&self) -> bool {
        let now = SystemTime::now();
        now >= self.starts_at && now < self.expires_at
    }
}

#[derive(Debug, Clone)]
struct GpuTrustLease {
    binding: GpuTrustDomainBinding,
    leases: u32,
    reserved_vram_mib: u64,
}

/// Capacity manager
///
/// Manages VM class definitions and capacity reservations. The scheduler
/// queries this to honor reservations and enforce SLA guarantees.
pub struct CapacityManager {
    /// VM class catalog
    classes: RwLock<HashMap<String, VmClass>>,
    /// Active reservations (reservation_id -> Reservation)
    reservations: RwLock<HashMap<String, Reservation>>,
    /// Active GCPU GPU trust-domain leases keyed by `device_id`.
    gpu_trust_domains: RwLock<HashMap<String, GpuTrustLease>>,
    /// Reservation counter
    counter: std::sync::atomic::AtomicU64,
}

impl CapacityManager {
    /// Create a new capacity manager
    pub fn new() -> Self {
        Self {
            classes: RwLock::new(HashMap::new()),
            reservations: RwLock::new(HashMap::new()),
            gpu_trust_domains: RwLock::new(HashMap::new()),
            counter: std::sync::atomic::AtomicU64::new(1),
        }
    }

    // ── VM Classes ────────────────────────────────────────────────────

    /// Register a VM class
    pub fn register_class(&self, class: VmClass) -> CapacityResult<()> {
        let mut classes = self.classes.write();
        if classes.contains_key(&class.name) {
            return Err(CapacityError::Duplicate(class.name.clone()));
        }
        classes.insert(class.name.clone(), class);
        Ok(())
    }

    /// Get a VM class by name
    pub fn get_class(&self, name: &str) -> Option<VmClass> {
        self.classes.read().get(name).cloned()
    }

    /// Find a topology-valid GPU placement for a registered class.
    ///
    /// Returns `Ok(None)` for CPU-only classes, `Ok(Some(placement))` when the
    /// topology can satisfy the class's GPU spec, or an error when the class is
    /// unknown or no placement exists — so a GPU reservation can be validated
    /// against the real fabric before it is granted.
    pub fn place_class(
        &self,
        class_name: &str,
        topology: &GpuTopologyMap,
    ) -> CapacityResult<Option<GpuPlacement>> {
        let class = self
            .get_class(class_name)
            .ok_or_else(|| CapacityError::VmClassNotFound(class_name.to_string()))?;
        match class.gpu_requirements() {
            None => Ok(None),
            Some(req) => topology.find_placement(&req).map(Some).map_err(|e| {
                CapacityError::InvalidConfig(format!(
                    "class '{class_name}' has no valid GPU placement: {e}"
                ))
            }),
        }
    }

    /// Bind a GPU trust-domain lease for `tenant_id` in `CapacityManager`,
    /// enforcing GCPU's `1 non-MIG GPU context = 1 tenant` rule across all active
    /// capacity leases and `device`'s own trust-domain metadata.
    pub fn bind_gpu_tenant(
        &self,
        device: &GpuDevice,
        tenant_id: &str,
        reserve_vram_mib: u64,
    ) -> CapacityResult<()> {
        let req_tenant = tenant_id.trim();
        let candidate = GpuTrustDomainBinding::new(
            device.id.clone(),
            device.pci_address.clone(),
            device.mig_slice_id.clone(),
            req_tenant,
        );

        let mut leases = self.gpu_trust_domains.write();
        let mut active: Vec<GpuTrustDomainBinding> =
            leases.values().map(|l| l.binding.clone()).collect();
        if let Some(dev_binding) = device.trust_domain_binding() {
            active.push(dev_binding);
        }

        validate_gpu_tenant_binding(&active, &candidate).map_err(|err| match err {
            GpuError::TrustDomainConflict(_) => {
                let existing_tenant = active
                    .iter()
                    .find(|b| {
                        (b.device_id == device.id
                            || (!b.pci_address.is_empty()
                                && !device.pci_address.is_empty()
                                && b.pci_address.eq_ignore_ascii_case(&device.pci_address)))
                            && b.tenant_id.trim() != req_tenant
                    })
                    .map(|b| b.tenant_id.clone())
                    .unwrap_or_default();
                CapacityError::TrustDomainConflict {
                    device_id: device.id.clone(),
                    existing_tenant,
                    requested_tenant: req_tenant.to_string(),
                }
            }
            other => CapacityError::InvalidConfig(other.to_string()),
        })?;

        let total_vram_mib = device.vram_bytes / (1024 * 1024);
        let already_reserved = leases
            .get(&device.id)
            .map(|l| l.reserved_vram_mib)
            .unwrap_or(0);
        let free_mib = device
            .sandbox_vram_free_mib
            .min(total_vram_mib.saturating_sub(already_reserved));
        if free_mib < reserve_vram_mib {
            return Err(CapacityError::InsufficientCapacity {
                resource: format!("gpu_vram_mib:{}", device.id),
                needed: reserve_vram_mib,
                available: free_mib,
            });
        }

        leases
            .entry(device.id.clone())
            .and_modify(|entry| {
                entry.leases += 1;
                entry.reserved_vram_mib = entry.reserved_vram_mib.saturating_add(reserve_vram_mib);
            })
            .or_insert_with(|| GpuTrustLease {
                binding: candidate,
                leases: 1,
                reserved_vram_mib: reserve_vram_mib,
            });
        Ok(())
    }

    /// Release one GCPU trust-domain lease on `device_id` for `tenant_id`.
    pub fn release_gpu_tenant(
        &self,
        device_id: &str,
        tenant_id: &str,
        release_vram_mib: u64,
    ) -> CapacityResult<()> {
        let req_tenant = tenant_id.trim();
        let mut leases = self.gpu_trust_domains.write();
        if let Some(entry) = leases.get_mut(device_id) {
            if entry.binding.tenant_id != req_tenant {
                return Err(CapacityError::TrustDomainConflict {
                    device_id: device_id.to_string(),
                    existing_tenant: entry.binding.tenant_id.clone(),
                    requested_tenant: req_tenant.to_string(),
                });
            }
            entry.leases = entry.leases.saturating_sub(1);
            entry.reserved_vram_mib = entry.reserved_vram_mib.saturating_sub(release_vram_mib);
            if entry.leases == 0 {
                leases.remove(device_id);
            }
        }
        Ok(())
    }

    /// Return all active GPU trust-domain bindings tracked by this manager.
    pub fn active_gpu_trust_bindings(&self) -> Vec<GpuTrustDomainBinding> {
        let mut out: Vec<GpuTrustDomainBinding> = self
            .gpu_trust_domains
            .read()
            .values()
            .map(|l| l.binding.clone())
            .collect();
        out.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        out
    }

    /// Place a registered VM class on the fabric for `tenant_id` using GCPU's
    /// single-tenant-per-non-MIG-GPU trust-domain enforcement, committing both
    /// topology VRAM locks and manager leases atomically.
    pub fn place_class_for_tenant(
        &self,
        class_name: &str,
        tenant_id: &str,
        topology: &mut GpuTopologyMap,
        reserve_vram_mib: u64,
        require_mps: bool,
    ) -> CapacityResult<Option<GpuPlacement>> {
        let class = self
            .get_class(class_name)
            .ok_or_else(|| CapacityError::VmClassNotFound(class_name.to_string()))?;
        let Some(base_req) = class.gpu_requirements() else {
            return Ok(None);
        };

        let mut sandbox_req = GpuSandboxPlacementRequest::new(tenant_id)
            .vram_mib(reserve_vram_mib)
            .mps(require_mps);
        sandbox_req.requirements = base_req;

        let placement =
            topology
                .find_gpu_sandbox_placement(&sandbox_req)
                .map_err(|err| match err {
                    TopologyError::TrustDomainConflict {
                        device_id,
                        existing_tenant,
                        requested_tenant,
                    } => CapacityError::TrustDomainConflict {
                        device_id,
                        existing_tenant,
                        requested_tenant,
                    },
                    other => CapacityError::InvalidConfig(format!(
                        "class '{class_name}' has no valid GCPU GPU placement: {other}"
                    )),
                })?;

        let mut committed: Vec<String> = Vec::with_capacity(placement.gpu_ids.len());
        for gpu_id in &placement.gpu_ids {
            let dev_snapshot = topology
                .device(gpu_id)
                .cloned()
                .ok_or_else(|| CapacityError::InvalidConfig(format!("missing GPU {gpu_id}")))?;
            if let Err(err) = self.bind_gpu_tenant(&dev_snapshot, tenant_id, reserve_vram_mib) {
                for prev_id in &committed {
                    let _ = self.release_gpu_tenant(prev_id, tenant_id, reserve_vram_mib);
                    let _ = topology.release_gpu_trust_domain(prev_id, tenant_id, reserve_vram_mib);
                }
                return Err(err);
            }
            if let Err(err) = topology.bind_gpu_trust_domain(gpu_id, tenant_id, reserve_vram_mib) {
                let _ = self.release_gpu_tenant(gpu_id, tenant_id, reserve_vram_mib);
                for prev_id in &committed {
                    let _ = self.release_gpu_tenant(prev_id, tenant_id, reserve_vram_mib);
                    let _ = topology.release_gpu_trust_domain(prev_id, tenant_id, reserve_vram_mib);
                }
                return Err(match err {
                    TopologyError::TrustDomainConflict {
                        device_id,
                        existing_tenant,
                        requested_tenant,
                    } => CapacityError::TrustDomainConflict {
                        device_id,
                        existing_tenant,
                        requested_tenant,
                    },
                    other => CapacityError::InvalidConfig(other.to_string()),
                });
            }
            committed.push(gpu_id.clone());
        }

        Ok(Some(placement))
    }

    /// List all VM classes
    pub fn list_classes(&self) -> Vec<VmClass> {
        self.classes.read().values().cloned().collect()
    }

    /// Update active instance count for a class
    pub fn increment_class_usage(&self, name: &str) -> CapacityResult<()> {
        let mut classes = self.classes.write();
        let class = classes
            .get_mut(name)
            .ok_or_else(|| CapacityError::VmClassNotFound(name.to_string()))?;
        if !class.has_capacity() {
            return Err(CapacityError::InsufficientCapacity {
                resource: format!("vm_class:{name}"),
                needed: 1,
                available: 0,
            });
        }
        class.active_instances += 1;
        Ok(())
    }

    /// Decrement active instance count for a class
    pub fn decrement_class_usage(&self, name: &str) -> CapacityResult<()> {
        let mut classes = self.classes.write();
        let class = classes
            .get_mut(name)
            .ok_or_else(|| CapacityError::VmClassNotFound(name.to_string()))?;
        class.active_instances = class.active_instances.saturating_sub(1);
        Ok(())
    }

    // ── Reservations ──────────────────────────────────────────────────

    /// Create a capacity reservation
    pub fn create_reservation(
        &self,
        tenant_id: &str,
        vm_class: &str,
        instance_count: u32,
        duration: Duration,
    ) -> CapacityResult<String> {
        // Validate class exists
        if self.get_class(vm_class).is_none() {
            return Err(CapacityError::VmClassNotFound(vm_class.to_string()));
        }

        if instance_count == 0 {
            return Err(CapacityError::InvalidConfig(
                "instance_count must be > 0".into(),
            ));
        }

        let now = SystemTime::now();
        let expires_at = now
            .checked_add(duration)
            .ok_or_else(|| CapacityError::InvalidConfig("duration is too long".into()))?;
        let id = format!(
            "rsv-{}",
            self.counter
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );

        let reservation = Reservation {
            id: id.clone(),
            tenant_id: tenant_id.to_string(),
            vm_class: vm_class.to_string(),
            instance_count,
            instances_used: 0,
            starts_at: now,
            expires_at,
            state: ReservationState::Active,
            created_at: now,
        };

        self.reservations.write().insert(id.clone(), reservation);
        Ok(id)
    }

    /// Consume one slot from a reservation
    pub fn consume_reservation(&self, reservation_id: &str) -> CapacityResult<()> {
        let mut reservations = self.reservations.write();
        let reservation = reservations
            .get_mut(reservation_id)
            .ok_or_else(|| CapacityError::ReservationNotFound(reservation_id.to_string()))?;

        if !reservation.is_current() {
            reservation.state = ReservationState::Expired;
            return Err(CapacityError::Expired(reservation_id.to_string()));
        }

        if !reservation.has_available() {
            return Err(CapacityError::InsufficientCapacity {
                resource: format!("reservation:{reservation_id}"),
                needed: 1,
                available: 0,
            });
        }

        reservation.instances_used += 1;
        if reservation.instances_used >= reservation.instance_count {
            reservation.state = ReservationState::FullyUtilized;
        }
        Ok(())
    }

    /// Release one slot back to a reservation
    pub fn release_reservation(&self, reservation_id: &str) -> CapacityResult<()> {
        let mut reservations = self.reservations.write();
        let reservation = reservations
            .get_mut(reservation_id)
            .ok_or_else(|| CapacityError::ReservationNotFound(reservation_id.to_string()))?;

        reservation.instances_used = reservation.instances_used.saturating_sub(1);
        if reservation.state == ReservationState::FullyUtilized
            && reservation.instances_used < reservation.instance_count
        {
            reservation.state = ReservationState::Active;
        }
        Ok(())
    }

    /// Cancel a reservation
    pub fn cancel_reservation(&self, reservation_id: &str) -> CapacityResult<()> {
        let mut reservations = self.reservations.write();
        let reservation = reservations
            .get_mut(reservation_id)
            .ok_or_else(|| CapacityError::ReservationNotFound(reservation_id.to_string()))?;
        reservation.state = ReservationState::Cancelled;
        Ok(())
    }

    /// Get a reservation
    pub fn get_reservation(&self, id: &str) -> Option<Reservation> {
        self.reservations.read().get(id).cloned()
    }

    /// List reservations for a tenant
    pub fn tenant_reservations(&self, tenant_id: &str) -> Vec<Reservation> {
        self.reservations
            .read()
            .values()
            .filter(|r| r.tenant_id == tenant_id)
            .cloned()
            .collect()
    }

    /// List all active reservations
    pub fn active_reservations(&self) -> Vec<Reservation> {
        self.reservations
            .read()
            .values()
            .filter(|r| {
                r.state == ReservationState::Active || r.state == ReservationState::FullyUtilized
            })
            .cloned()
            .collect()
    }

    /// Expire stale reservations
    pub fn expire_stale(&self) -> usize {
        let mut reservations = self.reservations.write();
        let mut expired = 0;
        for reservation in reservations.values_mut() {
            if reservation.state == ReservationState::Active && !reservation.is_current() {
                reservation.state = ReservationState::Expired;
                expired += 1;
            }
        }
        expired
    }

    /// Total reserved instance count across all active reservations (optionally filtered by class)
    pub fn total_reserved(&self, vm_class: Option<&str>) -> u32 {
        self.reservations
            .read()
            .values()
            .filter(|r| {
                r.state == ReservationState::Active || r.state == ReservationState::FullyUtilized
            })
            .filter(|r| vm_class.is_none_or(|c| r.vm_class == c))
            .map(|r| r.instance_count)
            .sum()
    }
}

impl Default for CapacityManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> CapacityManager {
        let cm = CapacityManager::new();
        cm.register_class(
            VmClass::new("gpu-a100-premium", SlaTier::Premium)
                .description("4x A100 80GB, Premium SLA")
                .vcpus(32)
                .memory(256 * 1024 * 1024 * 1024)
                .gpus(4, "A100-80GB")
                .rate(12.0)
                .max(100),
        )
        .unwrap();
        cm.register_class(
            VmClass::new("cpu-standard", SlaTier::Standard)
                .description("General purpose compute")
                .vcpus(8)
                .memory(32 * 1024 * 1024 * 1024)
                .rate(0.50),
        )
        .unwrap();
        cm
    }

    #[test]
    fn test_register_class() {
        let cm = setup();
        assert_eq!(cm.list_classes().len(), 2);
        let cls = cm.get_class("gpu-a100-premium").unwrap();
        assert_eq!(cls.gpu_count, 4);
        assert_eq!(cls.sla_tier, SlaTier::Premium);
    }

    #[test]
    fn test_duplicate_class() {
        let cm = setup();
        let err = cm
            .register_class(VmClass::new("gpu-a100-premium", SlaTier::Standard))
            .unwrap_err();
        assert!(matches!(err, CapacityError::Duplicate(_)));
    }

    #[test]
    fn test_class_usage() {
        let cm = setup();
        cm.increment_class_usage("gpu-a100-premium").unwrap();
        let cls = cm.get_class("gpu-a100-premium").unwrap();
        assert_eq!(cls.active_instances, 1);

        cm.decrement_class_usage("gpu-a100-premium").unwrap();
        let cls = cm.get_class("gpu-a100-premium").unwrap();
        assert_eq!(cls.active_instances, 0);
    }

    #[test]
    fn test_class_capacity_limit() {
        let cm = CapacityManager::new();
        cm.register_class(VmClass::new("tiny", SlaTier::BestEffort).max(1))
            .unwrap();

        cm.increment_class_usage("tiny").unwrap();
        let err = cm.increment_class_usage("tiny").unwrap_err();
        assert!(matches!(err, CapacityError::InsufficientCapacity { .. }));
    }

    #[test]
    fn test_create_reservation() {
        let cm = setup();
        let id = cm
            .create_reservation(
                "tenant-1",
                "gpu-a100-premium",
                10,
                Duration::from_secs(3600),
            )
            .unwrap();

        let rsv = cm.get_reservation(&id).unwrap();
        assert_eq!(rsv.tenant_id, "tenant-1");
        assert_eq!(rsv.instance_count, 10);
        assert_eq!(rsv.state, ReservationState::Active);
    }

    #[test]
    fn a_reservation_too_long_is_refused() {
        let cm = setup();
        assert!(cm
            .create_reservation("t1", "gpu-a100-premium", 1, Duration::MAX)
            .is_err());
    }

    #[test]
    fn test_reservation_unknown_class() {
        let cm = setup();
        let err = cm
            .create_reservation("t1", "nonexistent", 1, Duration::from_secs(60))
            .unwrap_err();
        assert!(matches!(err, CapacityError::VmClassNotFound(_)));
    }

    #[test]
    fn test_consume_reservation() {
        let cm = setup();
        let id = cm
            .create_reservation("t1", "gpu-a100-premium", 2, Duration::from_secs(3600))
            .unwrap();

        cm.consume_reservation(&id).unwrap();
        let rsv = cm.get_reservation(&id).unwrap();
        assert_eq!(rsv.instances_used, 1);
        assert_eq!(rsv.state, ReservationState::Active);

        cm.consume_reservation(&id).unwrap();
        let rsv = cm.get_reservation(&id).unwrap();
        assert_eq!(rsv.instances_used, 2);
        assert_eq!(rsv.state, ReservationState::FullyUtilized);

        // Third consume should fail
        let err = cm.consume_reservation(&id).unwrap_err();
        assert!(matches!(err, CapacityError::InsufficientCapacity { .. }));
    }

    #[test]
    fn test_release_reservation() {
        let cm = setup();
        let id = cm
            .create_reservation("t1", "cpu-standard", 1, Duration::from_secs(3600))
            .unwrap();

        cm.consume_reservation(&id).unwrap();
        assert_eq!(
            cm.get_reservation(&id).unwrap().state,
            ReservationState::FullyUtilized
        );

        cm.release_reservation(&id).unwrap();
        let rsv = cm.get_reservation(&id).unwrap();
        assert_eq!(rsv.instances_used, 0);
        assert_eq!(rsv.state, ReservationState::Active);
    }

    #[test]
    fn test_cancel_reservation() {
        let cm = setup();
        let id = cm
            .create_reservation("t1", "cpu-standard", 5, Duration::from_secs(3600))
            .unwrap();

        cm.cancel_reservation(&id).unwrap();
        let rsv = cm.get_reservation(&id).unwrap();
        assert_eq!(rsv.state, ReservationState::Cancelled);
    }

    #[test]
    fn test_tenant_reservations() {
        let cm = setup();
        cm.create_reservation("t1", "gpu-a100-premium", 2, Duration::from_secs(3600))
            .unwrap();
        cm.create_reservation("t1", "cpu-standard", 5, Duration::from_secs(3600))
            .unwrap();
        cm.create_reservation("t2", "cpu-standard", 1, Duration::from_secs(3600))
            .unwrap();

        assert_eq!(cm.tenant_reservations("t1").len(), 2);
        assert_eq!(cm.tenant_reservations("t2").len(), 1);
    }

    #[test]
    fn test_total_reserved() {
        let cm = setup();
        cm.create_reservation("t1", "gpu-a100-premium", 10, Duration::from_secs(3600))
            .unwrap();
        cm.create_reservation("t2", "gpu-a100-premium", 5, Duration::from_secs(3600))
            .unwrap();

        assert_eq!(cm.total_reserved(Some("gpu-a100-premium")), 15);
        assert_eq!(cm.total_reserved(Some("cpu-standard")), 0);
        assert_eq!(cm.total_reserved(None), 15);
    }

    #[test]
    fn test_sla_tier_properties() {
        assert!(SlaTier::BestEffort.preemptible());
        assert!(!SlaTier::Premium.preemptible());
        assert!(SlaTier::Dedicated.priority_boost() > SlaTier::Standard.priority_boost());
        assert!(SlaTier::Standard.target_availability() > 99.0);
        assert!(SlaTier::Dedicated.target_availability() > SlaTier::Premium.target_availability());
    }

    #[test]
    fn test_not_found_errors() {
        let cm = setup();
        assert!(matches!(
            cm.increment_class_usage("nope").unwrap_err(),
            CapacityError::VmClassNotFound(_)
        ));
        assert!(matches!(
            cm.consume_reservation("nope").unwrap_err(),
            CapacityError::ReservationNotFound(_)
        ));
        assert!(matches!(
            cm.cancel_reservation("nope").unwrap_err(),
            CapacityError::ReservationNotFound(_)
        ));
    }

    #[test]
    fn test_zero_instance_reservation() {
        let cm = setup();
        let err = cm
            .create_reservation("t1", "cpu-standard", 0, Duration::from_secs(3600))
            .unwrap_err();
        assert!(matches!(err, CapacityError::InvalidConfig(_)));
    }

    /// Small DGX-like fabric: 8x A100-80GB on host-1, NVSwitch within each
    /// 4-GPU NUMA group and NVLink across groups.
    fn gpu_topology() -> GpuTopologyMap {
        use crate::topology::{GpuDevice, GpuInterconnect};
        let mut map = GpuTopologyMap::new();
        for i in 0..8 {
            let gpu = GpuDevice::new(format!("gpu-{i}"), "host-1", "A100-80GB")
                .numa(if i < 4 { 0 } else { 1 })
                .pci(format!("0000:{i:02x}:00.0"))
                .vram(80 * 1024 * 1024 * 1024)
                .capability(80);
            map.add_device(gpu);
        }
        for i in 0..8 {
            for j in (i + 1)..8 {
                let ic = if i / 4 == j / 4 {
                    GpuInterconnect::NvSwitch
                } else {
                    GpuInterconnect::NvLink
                };
                map.add_link(&format!("gpu-{i}"), &format!("gpu-{j}"), ic, 12);
            }
        }
        map
    }

    #[test]
    fn cpu_only_class_has_no_gpu_requirements() {
        let class = VmClass::new("cpu-standard", SlaTier::Standard).vcpus(8);
        assert!(class.gpu_requirements().is_none());
    }

    #[test]
    fn gpu_class_bridges_to_topology_placement() {
        let topo = gpu_topology();
        let class = VmClass::new("gpu-a100-4x", SlaTier::Premium)
            .gpus(4, "A100-80GB")
            .gpu_min_vram(40 * 1024 * 1024 * 1024)
            .gpu_compute_capability(80)
            .gpu_nvlink();

        let req = class
            .gpu_requirements()
            .expect("a GPU class yields requirements");
        assert_eq!(req.gpu_count, 4);
        assert!(req.require_nvlink);
        assert_eq!(req.min_compute_capability, 80);

        let placement = topo.find_placement(&req).expect("4x A100 is placeable");
        assert_eq!(placement.gpu_ids.len(), 4);
    }

    #[test]
    fn place_class_validates_registered_class() {
        let topo = gpu_topology();
        let cm = CapacityManager::new();
        cm.register_class(
            VmClass::new("gpu-a100-4x", SlaTier::Premium)
                .gpus(4, "A100-80GB")
                .gpu_compute_capability(80),
        )
        .unwrap();
        cm.register_class(VmClass::new("cpu-standard", SlaTier::Standard))
            .unwrap();

        // CPU-only class needs no placement.
        assert!(cm.place_class("cpu-standard", &topo).unwrap().is_none());
        // GPU class resolves to a concrete placement.
        let placement = cm.place_class("gpu-a100-4x", &topo).unwrap().unwrap();
        assert_eq!(placement.gpu_ids.len(), 4);
        // Unknown class errors.
        assert!(matches!(
            cm.place_class("nope", &topo).unwrap_err(),
            CapacityError::VmClassNotFound(_)
        ));
    }

    #[test]
    fn place_class_rejects_unsatisfiable_spec() {
        let topo = gpu_topology();
        let cm = CapacityManager::new();
        // Compute capability 100 — no such GPU in this fabric (max is 80).
        cm.register_class(
            VmClass::new("gpu-future", SlaTier::Premium)
                .gpus(1, "B200")
                .gpu_compute_capability(100),
        )
        .unwrap();
        assert!(matches!(
            cm.place_class("gpu-future", &topo).unwrap_err(),
            CapacityError::InvalidConfig(_)
        ));
    }

    #[test]
    fn gcpu_capacity_refuses_multi_tenant_non_mig_gpu_collision() {
        let mut topo = GpuTopologyMap::new();
        topo.add_device(
            GpuDevice::new("gpu-0", "host-1", "H100")
                .pci("0000:3b:00.0")
                .vram(80 * 1024 * 1024 * 1024)
                .capability(90)
                .mps(true),
        );

        let cm = CapacityManager::new();
        cm.register_class(
            VmClass::new("gpu-sandbox-1x", SlaTier::Premium)
                .gpus(1, "H100")
                .gpu_compute_capability(80),
        )
        .unwrap();

        let alpha = cm
            .place_class_for_tenant("gpu-sandbox-1x", "tenant-alpha", &mut topo, 4096, true)
            .unwrap()
            .expect("gpu placement");
        assert_eq!(alpha.gpu_ids, vec!["gpu-0"]);

        // Second tenant MUST be refused on the same non-MIG physical GPU.
        let err = cm
            .place_class_for_tenant("gpu-sandbox-1x", "tenant-beta", &mut topo, 4096, true)
            .unwrap_err();
        assert!(matches!(
            err,
            CapacityError::TrustDomainConflict {
                ref device_id,
                ref existing_tenant,
                ref requested_tenant,
            } if device_id == "gpu-0"
                && existing_tenant == "tenant-alpha"
                && requested_tenant == "tenant-beta"
        ));

        // Same tenant can re-enter its non-MIG trust domain (e.g., CoW fork).
        let fork = cm
            .place_class_for_tenant("gpu-sandbox-1x", "tenant-alpha", &mut topo, 4096, true)
            .unwrap()
            .expect("fork placement");
        assert_eq!(fork.gpu_ids, vec!["gpu-0"]);

        // Releasing both leases unlocks the GPU for tenant-beta.
        cm.release_gpu_tenant("gpu-0", "tenant-alpha", 4096)
            .unwrap();
        topo.release_gpu_trust_domain("gpu-0", "tenant-alpha", 4096)
            .unwrap();
        cm.release_gpu_tenant("gpu-0", "tenant-alpha", 4096)
            .unwrap();
        topo.release_gpu_trust_domain("gpu-0", "tenant-alpha", 4096)
            .unwrap();

        let beta = cm
            .place_class_for_tenant("gpu-sandbox-1x", "tenant-beta", &mut topo, 4096, true)
            .unwrap()
            .expect("gpu now free");
        assert_eq!(beta.gpu_ids, vec!["gpu-0"]);
    }

    #[test]
    fn gcpu_capacity_allows_separate_mig_slices_across_tenants() {
        let mut topo = GpuTopologyMap::new();
        topo.add_device(
            GpuDevice::new("gpu-0-mig-0", "host-1", "H100-1g.10gb")
                .pci("0000:3b:00.0")
                .mig_slice("MIG-0")
                .vram(10 * 1024 * 1024 * 1024)
                .capability(90)
                .mps(true),
        );
        topo.add_device(
            GpuDevice::new("gpu-0-mig-1", "host-1", "H100-1g.10gb")
                .pci("0000:3b:00.0")
                .mig_slice("MIG-1")
                .vram(10 * 1024 * 1024 * 1024)
                .capability(90)
                .mps(true),
        );

        let cm = CapacityManager::new();
        cm.register_class(
            VmClass::new("gpu-mig-1x", SlaTier::Standard)
                .gpus(1, "H100-1g.10gb")
                .gpu_compute_capability(80),
        )
        .unwrap();

        let a = cm
            .place_class_for_tenant("gpu-mig-1x", "tenant-alpha", &mut topo, 1024, true)
            .unwrap()
            .unwrap();
        let b = cm
            .place_class_for_tenant("gpu-mig-1x", "tenant-beta", &mut topo, 1024, true)
            .unwrap()
            .unwrap();
        assert_ne!(a.gpu_ids, b.gpu_ids);
    }
}
