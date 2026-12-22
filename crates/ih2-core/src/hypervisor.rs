//! Hypervisor backend abstraction

use crate::snapshot::vcpu::VCpuSnapshot;
use crate::{Error, IoDirection, Result, VCpu, VmExit};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Arc;

/// Independent owner-thread observations, never a persisted restore snapshot.
#[derive(Debug)]
pub struct VCpuDiagnostic {
    pub architecture: VCpuSnapshot,
    /// None means unsupported; an error means capture failed, not no events.
    pub interrupts: Result<Option<VCpuInterruptState>>,
    pub run_retries: Option<VCpuRunRetries>,
}

/// Cumulative backend run-call retries, distinct from guest exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VCpuRunRetries {
    pub eintr: u64,
    pub eagain: u64,
}

/// Backend-exported event state. Optional fields require validity flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VCpuInterruptState {
    pub flags: u32,
    pub injected: u8,
    pub vector: u8,
    pub soft: u8,
    pub shadow: Option<u8>,
    pub exception_injected: u8,
    pub exception_vector: u8,
    pub exception_pending: Option<u8>,
    pub nmi_injected: u8,
    pub nmi_pending: Option<u8>,
    pub nmi_masked: u8,
}

/// Hypervisor platform
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HypervisorPlatform {
    /// KVM (Linux)
    Kvm,
    /// Windows Hypervisor Platform (Windows)
    Whpx,
    /// Hypervisor Framework (macOS)
    Hvf,
    /// Software emulation (fallback)
    Tcg,
}

impl std::fmt::Display for HypervisorPlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kvm => write!(f, "Kvm"),
            Self::Whpx => write!(f, "Whpx"),
            Self::Hvf => write!(f, "Hvf"),
            Self::Tcg => write!(f, "Tcg"),
        }
    }
}

impl HypervisorPlatform {
    /// Detect the best available hypervisor platform
    pub fn detect() -> Self {
        #[cfg(target_os = "linux")]
        {
            if Self::is_kvm_available() {
                return Self::Kvm;
            }
        }

        #[cfg(target_os = "windows")]
        {
            if Self::is_whpx_available() {
                return Self::Whpx;
            }
        }

        // x86_64 only -- the HVF backend cannot be built on Apple Silicon,
        // so reporting Hvf there would name a platform we then fall back
        // out of. Apple Silicon detects as Tcg, which is what it gets.
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            if Self::is_hvf_available() {
                return Self::Hvf;
            }
        }

        // Fallback to TCG
        Self::Tcg
    }

    #[cfg(target_os = "linux")]
    fn is_kvm_available() -> bool {
        // Opened, not merely present. `/dev/kvm` exists on any host with the
        // module loaded, including the common case where the calling user is
        // not in the `kvm` group -- and there, `exists()` reported Kvm and
        // every later call failed with a permission error that named none of
        // this. Falling back to TCG is the honest answer to "can this process
        // use KVM", which is the question `detect` is actually asking.
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
    }

    #[cfg(target_os = "windows")]
    fn is_whpx_available() -> bool {
        // Check if WHPX is available by querying the capability
        // Try to load WHvGetCapability from WinHvPlatform.dll
        use std::ffi::c_void;

        #[link(name = "WinHvPlatform")]
        extern "system" {
            fn WHvGetCapability(
                capability_code: u32,
                capability_buffer: *mut c_void,
                capability_buffer_size: u32,
                written_size: *mut u32,
            ) -> i32;
        }

        // WHvCapabilityCodeHypervisorPresent = 0x00000000
        let mut result: u32 = 0;
        let mut written: u32 = 0;

        // SAFETY: Passing valid pointers and sizes to the WHPX capability query API.
        // `result` and `written` are local stack variables with correct size.
        let hr = unsafe {
            WHvGetCapability(
                0,
                &mut result as *mut _ as *mut c_void,
                std::mem::size_of::<u32>() as u32,
                &mut written,
            )
        };

        hr == 0 && result != 0
    }

    // Only `detect` calls this, and only on x86_64 macOS, so gating it the same
    // way keeps it from becoming dead code on Apple Silicon.
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    fn is_hvf_available() -> bool {
        // Check if HVF is available by calling hv_vm_create and immediately destroying
        // On modern macOS (10.15+), HVF is generally available on Apple Silicon
        // and Intel Macs with hardware virtualization support

        #[link(name = "Hypervisor", kind = "framework")]
        extern "C" {
            fn hv_vm_create(flags: u64) -> i32;
            fn hv_vm_destroy() -> i32;
        }

        // Try to create and destroy a VM to check availability
        // HV_SUCCESS = 0
        // SAFETY: FFI call to Hypervisor.framework hv_vm_create to probe HVF availability.
        // Passing flags=0 for default VM; if creation succeeds, we destroy it immediately below.
        let create_result = unsafe { hv_vm_create(0) };
        if create_result == 0 {
            // SAFETY: FFI call to hv_vm_destroy; the VM was just successfully created by hv_vm_create above.
            unsafe { hv_vm_destroy() };
            true
        } else {
            false
        }
    }
}

/// Hypervisor capabilities
#[derive(Debug, Clone, Default)]
pub struct HypervisorCapabilities {
    pub max_vcpus: u32,
    pub max_memory: u64,
    pub supports_nested_virt: bool,
    pub supports_apic: bool,
    pub supports_x2apic: bool,
    pub supports_iommu: bool,
    pub supports_gpu_passthrough: bool,
}

/// How many instruction addresses a trace keeps.
///
/// A guest can execute millions of instructions before it fails, and the
/// interesting part is always the end. Keeping a bounded tail rather than the
/// whole run is the difference between a diagnostic and an out-of-memory.
pub const TRACE_TAIL: usize = 64;

/// Host memory the caller owns, to be shown to the guest outside RAM.
///
/// See [`HypervisorBackend::map_host_region`].
pub struct HostRegion {
    /// Where the guest sees it: page aligned, outside RAM.
    pub gpa: u64,
    /// Where it is in this process: page aligned.
    pub host_addr: u64,
    /// How long it is: a whole number of pages.
    pub len: u64,
    /// Whether the guest may write it. When not, a guest write exits as an
    /// MMIO write at that address rather than reaching the memory.
    pub writable: bool,
    /// What keeps `host_addr` valid. The backend holds it for as long as it
    /// maps the region, so the memory cannot be freed under the guest.
    pub owner: Arc<dyn std::any::Any + Send + Sync>,
}

impl std::fmt::Debug for HostRegion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostRegion")
            .field("gpa", &format_args!("{:#x}", self.gpa))
            .field("len", &format_args!("{:#x}", self.len))
            .field("writable", &self.writable)
            .finish_non_exhaustive()
    }
}

/// What a single-step trace saw.
#[derive(Debug, Clone)]
pub struct SingleStepTrace {
    /// How many instructions were stepped before the trace ended.
    pub steps: u64,
    /// Addresses of the last [`TRACE_TAIL`] instructions, oldest first.
    ///
    /// Each is the address of an instruction that was *about to* execute, read
    /// before the step. That ordering is deliberate: on a triple fault KVM
    /// resets the vCPU before returning the exit, so a register read afterwards
    /// reports the reset vector and nothing else. Recorded beforehand, the last
    /// entry here is the instruction that faulted.
    pub tail: Vec<u64>,
    /// The exit that ended the trace, or `None` if the step limit did.
    pub final_exit: Option<VmExit>,
}

impl SingleStepTrace {
    /// The address of the last instruction that was about to execute.
    pub fn last_rip(&self) -> Option<u64> {
        self.tail.last().copied()
    }
}

/// Hypervisor backend trait
#[async_trait]
pub trait HypervisorBackend: Send + Sync {
    /// Get the platform type
    fn platform(&self) -> HypervisorPlatform;

    /// Get hypervisor capabilities
    fn capabilities(&self) -> HypervisorCapabilities;

    /// Whether this backend actually executes guest instructions.
    ///
    /// `true` for every hardware backend. The TCG fallback returns `false`:
    /// it interprets a handful of opcodes, so a VM reaches `Running` and its
    /// run loop turns over without the guest making progress.
    ///
    /// Callers that care whether a guest is genuinely running should ask,
    /// rather than infer it from a VM that starts successfully and then does
    /// nothing observable.
    fn executes_guest_code(&self) -> bool {
        true
    }

    /// Whether the guest could take an external interrupt right now: RFLAGS.IF
    /// set and no interrupt shadow (the instruction after STI or MOV SS).
    ///
    /// Injecting an event ignores the guest's interrupt flag, so a caller that
    /// injects whenever a device has a vector pending delivers it into code
    /// that has interrupts masked. Backends that cannot read the state say
    /// `true`, which is what every caller did before this was asked.
    async fn interrupts_deliverable(&self, _vcpu: &VCpu) -> Result<bool> {
        Ok(true)
    }

    /// Ask to be told, with a `VmExit::InterruptWindow`, when the guest can
    /// take an interrupt. For a caller that has one pending and was told
    /// [`Self::interrupts_deliverable`] is false. Backends that deliver
    /// through a controller of their own have nothing to ask.
    async fn request_interrupt_window(&self, _vcpu: &VCpu) -> Result<()> {
        Ok(())
    }

    /// Map `size` bytes of fresh host memory into the guest at `gpa`, outside
    /// RAM, for a linear framebuffer: the guest writes it without exiting and
    /// [`Self::read_framebuffer`] reads the same bytes. Must follow
    /// `create_vm` and precede the first run.
    ///
    /// # Errors
    ///
    /// A backend that cannot map one says so; the default does.
    async fn attach_framebuffer(&self, gpa: u64, size: u64) -> Result<()> {
        let _ = (gpa, size);
        Err(Error::VM(format!(
            "the {} backend cannot map a framebuffer",
            self.platform()
        )))
    }

    /// Copy the first `len` bytes of the attached framebuffer.
    async fn read_framebuffer(&self, len: u64) -> Result<Vec<u8>> {
        let _ = len;
        Err(Error::VM(format!(
            "the {} backend has no framebuffer",
            self.platform()
        )))
    }

    /// Initialize the hypervisor
    async fn init(&mut self) -> Result<()>;

    /// Create a VM instance
    async fn create_vm(&self, vcpu_count: u32, memory_size: u64) -> Result<HypervisorVm>;

    /// Run a vCPU until it exits
    ///
    /// This is the core execution method. It runs the vCPU until a VM exit occurs,
    /// then returns the exit reason for the hypervisor to handle.
    async fn run_vcpu(&self, vcpu: &VCpu) -> Result<VmExit>;

    /// Whether this backend's guest memory already reads as zero when a boot
    /// image is loaded into it.
    ///
    /// A backend answering `true` lets the loader skip writing a `.bss`, which
    /// is not a micro-optimisation: writing zeros makes every page of them
    /// resident on the host, per guest, whether or not the guest ever touches
    /// them.
    ///
    /// The default is `false` — the conservative answer, and the right one for
    /// any backend that might be handed memory it did not just allocate. A
    /// backend overriding it is asserting something specific about its own
    /// allocation path and should say what.
    fn guest_memory_starts_zeroed(&self) -> bool {
        false
    }

    /// Show the guest host memory the caller owns, outside RAM: a
    /// persistent store, say, whose pages are a shared mapping of a file.
    ///
    /// Mapping the same `gpa` and `len` again replaces the earlier mapping,
    /// which is how a region becomes read-only mid-run. Must follow
    /// `create_vm`.
    ///
    /// # Errors
    ///
    /// A range that is not page aligned, overlaps RAM or another region, or
    /// that the hypervisor refuses; and the default, for a backend that
    /// cannot map host memory into a guest.
    async fn map_host_region(&self, region: HostRegion) -> Result<()> {
        let _ = region;
        Err(Error::NotSupported(format!(
            "the {} backend cannot map host memory into a guest",
            self.platform()
        )))
    }

    /// Show the guest a region of host memory it may read but not write.
    ///
    /// The same host address may be given to any number of VMs. They are all
    /// mappings of one allocation in one process, so the pages behind them are
    /// the same physical pages and the host pays for the region once however
    /// many guests see it. That is what makes a model's weights affordable
    /// across a fleet: a thousand agents reading 350 MB of weights cost 350 MB,
    /// not 350 GB.
    ///
    /// Read-only is enforced by the hardware, not by convention. A guest that
    /// writes takes an exit the host can see, rather than corrupting what every
    /// other agent is reading.
    ///
    /// The default reports [`Error::NotSupported`], because a backend that
    /// cannot share a region should say so rather than silently give each guest
    /// its own copy of something the caller expected to be shared once.
    async fn map_shared_rom(&self, guest_addr: u64, host_addr: u64, len: u64) -> Result<()> {
        let _ = (guest_addr, host_addr, len);
        Err(Error::NotSupported(format!(
            "{} backend cannot map a shared read-only region",
            self.platform()
        )))
    }

    /// Read a vCPU's architectural state back from the hardware.
    ///
    /// Only meaningful while the vCPU is not executing: a guest that is
    /// running changes these between the read and the caller looking at them,
    /// so the result describes a machine that no longer exists. Callers pause
    /// first -- [`crate::vm::VM::save_vcpu_states`] does, and refuses if not.
    ///
    /// # Errors
    ///
    /// The default reports [`Error::NotSupported`]. A backend that cannot read
    /// its vCPUs should say so rather than return zeroes, which read as a
    /// perfectly valid vCPU halted at address zero.
    async fn save_vcpu(&self, vcpu: &VCpu) -> Result<VCpuSnapshot> {
        let _ = vcpu;
        Err(Error::NotSupported(format!(
            "{} backend cannot read a vCPU's state",
            self.platform()
        )))
    }

    /// Capture diagnostics only on the execution owner between run calls.
    /// Independent reads can reflect execution caused by the wakeup kick.
    async fn inspect_vcpu(&self, vcpu: &VCpu) -> Result<VCpuDiagnostic> {
        Ok(VCpuDiagnostic {
            architecture: self.save_vcpu(vcpu).await?,
            interrupts: Ok(None),
            run_retries: None,
        })
    }

    /// Put a vCPU back in the state a snapshot describes.
    ///
    /// # Errors
    ///
    /// The default reports [`Error::NotSupported`], for the same reason as
    /// [`Self::save_vcpu`]: silently doing nothing would leave a restored
    /// guest running from whatever state it happened to have.
    async fn restore_vcpu(&self, vcpu: &VCpu, state: &VCpuSnapshot) -> Result<()> {
        let _ = (vcpu, state);
        Err(Error::NotSupported(format!(
            "{} backend cannot restore a vCPU's state",
            self.platform()
        )))
    }

    /// Read the machine-level state a snapshot needs beyond vCPUs and
    /// devices: interrupt controllers, timer, paravirtual clock.
    ///
    /// `None` from a backend that has none to capture, which the default
    /// answers -- a snapshot without it restores as it always did. See
    /// [`crate::snapshot::machine`].
    ///
    /// # Errors
    ///
    /// A backend that has the state and cannot read it.
    async fn save_machine(&self) -> Result<Option<crate::snapshot::machine::MachineState>> {
        Ok(None)
    }

    /// The same delivery as [`Self::request_lapic_interrupt`], called from a
    /// plain (non-async) context on the hot path from the emulated I/O APIC,
    /// for a backend whose underlying call is itself synchronous (no I/O, no
    /// lock that can block on guest activity). `None` from a backend that has
    /// no such fast path, in which case the caller falls back to the async
    /// version -- which, going through a spawned task, queues behind
    /// whatever else the async runtime's worker threads are doing.
    fn request_lapic_interrupt_sync(
        &self,
        destination: u32,
        vector: u8,
        logical: bool,
    ) -> Option<Result<()>> {
        let _ = (destination, vector, logical);
        None
    }

    /// Deliver a fixed, edge-triggered interrupt `vector` to the local APIC
    /// whose ID (or, when `logical`, whose logical mask) is `destination`, for a backend whose hypervisor emulates the
    /// local APIC and so takes interrupts from the host side. A backend that
    /// does not answers that it cannot.
    ///
    /// # Errors
    ///
    /// The default, and a backend whose request fails.
    async fn request_lapic_interrupt(
        &self,
        destination: u32,
        vector: u8,
        logical: bool,
    ) -> Result<()> {
        let _ = (destination, vector, logical);
        Err(Error::NotSupported(
            "this backend does not emulate a local APIC".into(),
        ))
    }

    /// Put machine-level state back, the clock only if `restore_clock`.
    ///
    /// # Errors
    ///
    /// The default refuses: a snapshot that carries machine state was taken
    /// on a backend that captures it, and restoring it on one that cannot
    /// would resume a guest whose interrupts go nowhere.
    async fn restore_machine(
        &self,
        state: &crate::snapshot::machine::MachineState,
        restore_clock: bool,
    ) -> Result<()> {
        let _ = (state, restore_clock);
        Err(Error::NotSupported(format!(
            "{} backend cannot restore interrupt-controller and timer state",
            self.platform()
        )))
    }

    /// Ask a vCPU to leave the guest and return from [`Self::run_vcpu`].
    ///
    /// Called from another thread, typically while `run_vcpu` is blocked. A
    /// backend that can block indefinitely in the guest — every hardware one —
    /// must implement this, or nothing can shut its VMs down: a halted or
    /// spinning vCPU takes no exits, so it never reads a flag, polls a channel,
    /// or observes anything else the VMM does.
    ///
    /// This is not a stop. It returns the vCPU thread to the run loop, which
    /// then decides for itself whether to re-enter the guest. Delivering it to
    /// a vCPU that is not currently running must be harmless, and must still be
    /// honoured at the next entry rather than dropped, or a kick racing with
    /// entry is lost and the shutdown hangs anyway.
    ///
    /// The default implementation does nothing, which is correct only for a
    /// backend whose `run_vcpu` always returns on its own.
    async fn kick_vcpu(&self, vcpu: &VCpu) -> Result<()> {
        let _ = vcpu;
        Ok(())
    }

    /// Inject an interrupt into a vCPU
    ///
    /// This queues an interrupt to be delivered to the guest when interrupts are enabled.
    async fn inject_interrupt(&self, vcpu: &VCpu, vector: u8) -> Result<()>;

    /// Inject an exception into a vCPU
    ///
    /// Delivers a CPU exception (vector 0-31) to the guest, optionally with an
    /// error code. Used for re-injecting exceptions like #GP, #PF, #UD, etc.
    ///
    /// The default implementation falls back to `inject_interrupt` without
    /// the error code, which works for simple exception types.
    async fn inject_exception(
        &self,
        vcpu: &VCpu,
        vector: u8,
        error_code: Option<u32>,
    ) -> Result<()> {
        let _ = error_code;
        self.inject_interrupt(vcpu, vector).await
    }

    /// Load a boot source into this backend's guest memory and prepare `vcpu`
    /// to execute it.
    ///
    /// Called once per VM, after [`Self::create_vm`], for a VM configured with
    /// a boot source. Implementations write the images into guest physical
    /// memory and set up whatever architectural state the protocol requires
    /// (GDT, page tables, CPU mode, and the protocol's entry registers).
    ///
    /// The caller sets the generic [`VCpu`] instruction pointer to
    /// [`crate::boot::source::LoadedBoot::entry_point`] afterwards, so a backend whose vCPU state
    /// lives entirely in the shared `VCpu` need only write memory.
    ///
    /// The default implementation reports [`Error::NotSupported`]: a backend
    /// that cannot boot a guest says so rather than silently starting a VM
    /// that will never execute.
    async fn load_boot(&self, vcpu: &VCpu, boot: &crate::boot::source::LoadedBoot) -> Result<()> {
        let _ = vcpu;
        Err(Error::NotSupported(format!(
            "{} backend cannot boot a {} guest",
            self.platform(),
            boot.protocol()
        )))
    }

    /// Step the guest one instruction at a time, recording where it went.
    ///
    /// The tool for a guest that fails before it can say anything. A triple
    /// fault arrives as [`VmExit::Shutdown`] and on AMD KVM resets the vCPU
    /// before returning it, so the registers afterwards describe the reset
    /// vector rather than the fault; a guest stuck in a tight loop never exits
    /// at all. Both are silent, and both are visible here.
    ///
    /// Stops at `max_steps`, or earlier on any exit that is not a debug exit --
    /// including I/O, which this does not emulate. An I/O exit in the result is
    /// therefore not a failure: it means the guest got far enough to talk to a
    /// device, and the trace ends where the ordinary run loop should take over.
    ///
    /// # Errors
    ///
    /// The default implementation reports [`Error::NotSupported`], because a
    /// backend that cannot single-step should say so rather than return an
    /// empty trace that reads as "the guest executed nothing".
    async fn single_step_trace(&self, vcpu: &VCpu, max_steps: u64) -> Result<SingleStepTrace> {
        let _ = (vcpu, max_steps);
        Err(Error::NotSupported(format!(
            "{} backend cannot single-step a guest",
            self.platform()
        )))
    }

    /// Assert or deassert a device interrupt line.
    ///
    /// `irq` is the line number as the guest's interrupt controller sees it --
    /// 4 for COM1, and so on. `level` true asserts, false deasserts.
    ///
    /// This is how a device interrupt reaches a guest whose interrupt
    /// controller lives inside the hypervisor. It is emphatically *not* the
    /// same as [`Self::inject_interrupt`], which hands a vector straight to the
    /// vCPU: that bypasses the controller entirely, so it ignores masking and
    /// priority and is wrong whenever an in-kernel irqchip exists.
    ///
    /// # Errors
    ///
    /// The default implementation reports [`Error::NotSupported`], because a
    /// backend that cannot deliver a device interrupt should say so rather
    /// than accept the call and drop it -- a dropped interrupt looks like a
    /// device that never raised one.
    async fn set_irq_line(&self, irq: u32, level: bool) -> Result<()> {
        let _ = (irq, level);
        Err(Error::NotSupported(format!(
            "{} backend cannot drive an interrupt line",
            self.platform()
        )))
    }

    /// Shutdown the hypervisor
    async fn shutdown(&mut self) -> Result<()>;

    /// Set the result of an I/O IN operation
    ///
    /// After handling a `VmExit::Io` with `IoDirection::In`, the hypervisor must
    /// write the read data back into the guest's EAX register (masked by size)
    /// before resuming execution.
    ///
    /// The default implementation is a no-op for backends that handle this
    /// internally or don't yet support it.
    async fn set_io_result(&self, _vcpu: &VCpu, _data: u32, _size: u8) -> Result<()> {
        Ok(())
    }

    /// Set the result of an MMIO read.
    ///
    /// The counterpart to [`Self::set_io_result`], and it was missing. After a
    /// `VmExit::Mmio` with `is_write` false, the bytes a device produced have
    /// to be written back where the guest will read them; the `data` carried
    /// by the exit is a copy, so filling it in changes nothing the guest can
    /// see.
    ///
    /// Without this a guest reads a device register and gets whatever was
    /// left in the exit structure. It is not a subtle failure -- a virtio
    /// driver reads the magic number, sees stale bytes, and refuses the device
    /// -- but it is invisible to any test that calls a device directly, which
    /// is how it survived a full suite of virtio-mmio tests.
    ///
    /// The default is a no-op, matching [`Self::set_io_result`], for backends
    /// that handle it internally or do not support it yet.
    async fn set_mmio_result(&self, _vcpu: &VCpu, _data: &[u8]) -> Result<()> {
        Ok(())
    }

    /// Host address of the guest RAM this backend registered, if it owns any.
    ///
    /// The device model needs to read and write the same bytes the guest does.
    /// A backend that allocates its own pages must report them here, or every
    /// emulated device will be looking at a different buffer from the guest --
    /// which is not a subtle failure, but an invisible one, since the boot
    /// path writes through the backend and guests boot perfectly either way.
    ///
    /// `None` means the backend does not own guest RAM separately, and the
    /// caller's own allocation is already the right one.
    fn guest_memory_host_addr(&self) -> Option<u64> {
        None
    }

    /// Return this backend's guest RAM to a state that reads as all zeroes,
    /// without writing to it.
    ///
    /// `Ok(true)` means every byte of guest memory now reads zero. `Ok(false)`
    /// means the backend cannot do this and the caller must zero what it needs
    /// the slow way. The distinction matters because the caller uses a `true`
    /// to *skip work entirely*, so a backend that answers `true` without having
    /// done it leaves a guest restored on top of another guest's memory --
    /// wrong in a way that runs.
    ///
    /// # Why this is not `guest_memory_starts_zeroed`
    ///
    /// That method reports a property of the allocation path: memory *was*
    /// zero when handed over. It says nothing about a VM that has since run,
    /// and snapshot restore is exactly that case. This one is an action, not
    /// an observation, so it is true of memory in any state.
    ///
    /// # Why not track "nothing has written here yet" instead
    ///
    /// Because it cannot be tracked soundly from outside: [`MemoryRegion`]'s
    /// `host_addr` is public and written through directly in places, and a
    /// running guest dirties pages without passing through any Rust path at
    /// all. An invariant that a public field can break is the wrong thing to
    /// found a memory-correctness decision on. Doing the work and reporting it
    /// needs no invariant.
    ///
    /// [`MemoryRegion`]: crate::memory::MemoryRegion
    fn reset_guest_memory_to_zero(&self) -> Result<bool> {
        Ok(false)
    }

    /// Make guest RAM a private, copy-on-write mapping of `file`, a raw image
    /// exactly as large as guest memory.
    ///
    /// `Ok(true)` means guest memory now *is* the file's contents, and a
    /// restore need copy nothing. `Ok(false)`, the default, means the backend
    /// cannot, and the caller copies the image instead -- slower, and each VM
    /// then owns every page rather than sharing the ones it only reads.
    ///
    /// # Errors
    ///
    /// The backend tried and failed, which leaves guest memory in an unknown
    /// state; the caller must not run the guest.
    fn map_guest_memory_from(&self, file: &std::fs::File) -> Result<bool> {
        let _ = file;
        Ok(false)
    }

    /// Map guest-physical `ranges` (address, length) into the hypervisor's
    /// stage-2 tables now, through `vcpu`, rather than a fault at a time as
    /// the guest touches them.
    ///
    /// An optimisation and nothing more: `Ok(false)`, the default, means the
    /// backend cannot, and the guest faults the pages in itself as it always
    /// did. Worth it for the pages a restored guest is known to touch first,
    /// since each fault it takes is an exit.
    ///
    /// # Errors
    ///
    /// None by default; a backend reports a failure it cannot explain.
    fn prefault_guest_memory(&self, vcpu: &VCpu, ranges: &[(u64, u64)]) -> Result<bool> {
        let _ = (vcpu, ranges);
        Ok(false)
    }

    /// Map the first `len` bytes of `file` privately, copy-on-write, at guest
    /// physical `gpa`, in whole pages, instead of copying them there.
    ///
    /// `Ok(false)`, the default, means the backend cannot (or not at that
    /// address), and the caller copies the bytes instead.
    ///
    /// # Errors
    ///
    /// The backend tried and failed, which leaves that range of guest memory
    /// in an unknown state; the caller must not run the guest.
    fn map_file_into_guest(&self, gpa: u64, len: u64, file: &std::fs::File) -> Result<bool> {
        let _ = (gpa, len, file);
        Ok(false)
    }

    /// The guest-physical ranges (address, length in whole pages) that are
    /// currently a mapping of a file, through [`Self::map_file_into_guest`]
    /// or a boot that mapped its modules. Empty, the default, for a backend
    /// that copies.
    fn file_mapped_ranges(&self) -> Vec<(u64, u64)> {
        Vec::new()
    }

    /// Allow downcasting to concrete types
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Trait for backend-specific memory mapping.
///
/// Backends implement this to provide their own guest memory mapping logic.
/// The TCG backend uses a flat `Vec<u8>` while hardware backends (KVM, WHPX)
/// use kernel ioctls.
pub(crate) trait MemoryMapper: Send + Sync {
    /// Write `data` into guest physical memory starting at `guest_addr`.
    fn map_region(&self, guest_addr: u64, data: &[u8]) -> Result<()>;
}

/// Hypervisor VM instance
pub struct HypervisorVm {
    pub(crate) platform: HypervisorPlatform,
    pub(crate) vcpu_count: u32,
    pub(crate) memory_size: u64,
    /// Optional backend-provided memory mapper.
    memory_mapper: Option<Arc<dyn MemoryMapper>>,
}

impl HypervisorVm {
    /// Create a new hypervisor VM (without memory mapper).
    pub fn new(platform: HypervisorPlatform, vcpu_count: u32, memory_size: u64) -> Self {
        Self {
            platform,
            vcpu_count,
            memory_size,
            memory_mapper: None,
        }
    }

    /// Create a new hypervisor VM with a backend-provided memory mapper.
    pub fn with_mapper(
        platform: HypervisorPlatform,
        vcpu_count: u32,
        memory_size: u64,
        mapper: Arc<dyn MemoryMapper>,
    ) -> Self {
        Self {
            platform,
            vcpu_count,
            memory_size,
            memory_mapper: Some(mapper),
        }
    }

    /// Get the platform
    pub fn platform(&self) -> HypervisorPlatform {
        self.platform
    }

    /// Map data into guest physical memory.
    ///
    /// Routes through the backend-specific memory mapper when available.
    /// For hardware backends (KVM, WHPX, HVF) that don't set a mapper,
    /// use the backend-specific VM type directly (e.g., `KvmVm::map_memory`).
    pub fn map_memory(&self, guest_addr: u64, data: &[u8]) -> Result<()> {
        match &self.memory_mapper {
            Some(mapper) => mapper.map_region(guest_addr, data),
            None => Err(Error::VM(
                "No memory mapper configured — use backend-specific VM for memory mapping".into(),
            )),
        }
    }
}

/// `MemoryMapper` implementation for the TCG backend, backed by a flat `Vec<u8>`.
struct TcgMemoryMapper(Arc<parking_lot::Mutex<Vec<u8>>>);

impl MemoryMapper for TcgMemoryMapper {
    fn map_region(&self, guest_addr: u64, data: &[u8]) -> Result<()> {
        let mut mem = self.0.lock();
        let end = guest_addr as usize + data.len();
        if mem.len() < end {
            mem.resize(end, 0);
        }
        mem[guest_addr as usize..end].copy_from_slice(data);
        Ok(())
    }
}

/// TCG (software emulation) backend
pub struct TcgBackend {
    capabilities: HypervisorCapabilities,
    /// Flat guest physical memory
    guest_memory: Arc<parking_lot::Mutex<Vec<u8>>>,
    /// Pending interrupt vectors waiting for delivery
    pending_interrupts: Arc<parking_lot::Mutex<VecDeque<u8>>>,
}

impl TcgBackend {
    pub fn new() -> Self {
        Self {
            capabilities: HypervisorCapabilities {
                max_vcpus: 256,
                max_memory: 1024 * 1024 * 1024 * 1024, // 1TB
                supports_nested_virt: false,
                supports_apic: true,
                supports_x2apic: false,
                supports_iommu: false,
                supports_gpu_passthrough: false,
            },
            guest_memory: Arc::new(parking_lot::Mutex::new(Vec::new())),
            pending_interrupts: Arc::new(parking_lot::Mutex::new(VecDeque::new())),
        }
    }

    /// Map guest memory by copying `data` into the flat address space at `guest_addr`.
    pub fn map_memory(&self, guest_addr: u64, data: &[u8]) {
        let mut mem = self.guest_memory.lock();
        let end = guest_addr as usize + data.len();
        if mem.len() < end {
            mem.resize(end, 0);
        }
        mem[guest_addr as usize..end].copy_from_slice(data);
    }

    /// Read a byte from guest memory, returning `None` if out of range.
    fn fetch_byte(&self, addr: u64) -> Option<u8> {
        let mem = self.guest_memory.lock();
        mem.get(addr as usize).copied()
    }
}

impl Default for TcgBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl HypervisorBackend for TcgBackend {
    fn executes_guest_code(&self) -> bool {
        false
    }

    fn platform(&self) -> HypervisorPlatform {
        HypervisorPlatform::Tcg
    }

    fn capabilities(&self) -> HypervisorCapabilities {
        self.capabilities.clone()
    }

    async fn init(&mut self) -> Result<()> {
        tracing::warn!(
            "TCG backend (software emulation) is a non-functional fallback. \
             Guest code will NOT execute. Use KVM, WHPX, or HVF for real virtualization."
        );
        Ok(())
    }

    async fn create_vm(&self, vcpu_count: u32, memory_size: u64) -> Result<HypervisorVm> {
        if vcpu_count > self.capabilities.max_vcpus {
            return Err(Error::Config(format!(
                "vCPU count {} exceeds maximum {}",
                vcpu_count, self.capabilities.max_vcpus
            )));
        }

        if memory_size > self.capabilities.max_memory {
            return Err(Error::Config(format!(
                "Memory size {} exceeds maximum {}",
                memory_size, self.capabilities.max_memory
            )));
        }

        Ok(HypervisorVm::with_mapper(
            HypervisorPlatform::Tcg,
            vcpu_count,
            memory_size,
            Arc::new(TcgMemoryMapper(self.guest_memory.clone())),
        ))
    }

    async fn run_vcpu(&self, vcpu: &VCpu) -> Result<VmExit> {
        // Check for pending interrupts first (when IF flag is set)
        {
            let regs = vcpu.registers();
            let if_set = (regs.rflags & (1 << 9)) != 0;
            if if_set {
                let mut q = self.pending_interrupts.lock();
                if let Some(vector) = q.pop_front() {
                    tracing::debug!("TCG: delivering interrupt {} to vCPU {}", vector, vcpu.id());
                    return Ok(VmExit::InterruptWindow);
                }
            }
        }

        let regs = vcpu.registers();
        let rip = regs.rip;

        // Fetch opcode byte from guest memory
        let opcode = match self.fetch_byte(rip) {
            Some(b) => b,
            None => {
                tracing::warn!("TCG: vCPU {} fetch fault at RIP={:#x}", vcpu.id(), rip);
                return Ok(VmExit::Shutdown);
            }
        };

        tracing::debug!(
            "TCG: vCPU {} executing opcode {:#04x} at RIP={:#x}",
            vcpu.id(),
            opcode,
            rip
        );

        match opcode {
            // NOP
            0x90 => {
                let mut r = regs;
                r.rip = rip.wrapping_add(1);
                vcpu.set_registers(r);
                Ok(VmExit::Hlt) // yield after each instruction
            }
            // HLT
            0xF4 => {
                let mut r = regs;
                r.rip = rip.wrapping_add(1);
                vcpu.set_registers(r);
                Ok(VmExit::Hlt)
            }
            // CLI — clear interrupt flag
            0xFA => {
                let mut r = regs;
                r.rflags &= !(1 << 9);
                r.rip = rip.wrapping_add(1);
                vcpu.set_registers(r);
                Ok(VmExit::Hlt)
            }
            // STI — set interrupt flag
            0xFB => {
                let mut r = regs;
                r.rflags |= 1 << 9;
                r.rip = rip.wrapping_add(1);
                vcpu.set_registers(r);
                Ok(VmExit::Hlt)
            }
            // IN AL, imm8
            0xE4 => {
                let port = self.fetch_byte(rip + 1).unwrap_or(0);
                let mut r = regs;
                r.rip = rip.wrapping_add(2);
                vcpu.set_registers(r);
                Ok(VmExit::Io {
                    port: port as u16,
                    direction: IoDirection::In,
                    size: 1,
                    data: 0,
                })
            }
            // OUT imm8, AL
            0xE6 => {
                let port = self.fetch_byte(rip + 1).unwrap_or(0);
                let al = (regs.rax & 0xFF) as u32;
                let mut r = regs;
                r.rip = rip.wrapping_add(2);
                vcpu.set_registers(r);
                Ok(VmExit::Io {
                    port: port as u16,
                    direction: IoDirection::Out,
                    size: 1,
                    data: al,
                })
            }
            // IN AL, DX
            0xEC => {
                let dx = (regs.rdx & 0xFFFF) as u16;
                let mut r = regs;
                r.rip = rip.wrapping_add(1);
                vcpu.set_registers(r);
                Ok(VmExit::Io {
                    port: dx,
                    direction: IoDirection::In,
                    size: 1,
                    data: 0,
                })
            }
            // OUT DX, AL
            0xEE => {
                let dx = (regs.rdx & 0xFFFF) as u16;
                let al = (regs.rax & 0xFF) as u32;
                let mut r = regs;
                r.rip = rip.wrapping_add(1);
                vcpu.set_registers(r);
                Ok(VmExit::Io {
                    port: dx,
                    direction: IoDirection::Out,
                    size: 1,
                    data: al,
                })
            }
            // Unrecognised — #UD exception
            _ => Ok(VmExit::Exception {
                vector: 6,
                error_code: Some(0),
            }),
        }
    }

    async fn inject_interrupt(&self, vcpu: &VCpu, vector: u8) -> Result<()> {
        tracing::debug!("TCG: Queuing interrupt {} for vCPU {}", vector, vcpu.id());
        self.pending_interrupts.lock().push_back(vector);
        Ok(())
    }

    async fn load_boot(&self, vcpu: &VCpu, boot: &crate::boot::source::LoadedBoot) -> Result<()> {
        // TCG has no architectural state of its own — it reads and writes the
        // shared `VCpu` — so loading the images into the flat address space is
        // the whole job. The caller sets RIP to the entry point.
        for (addr, data) in boot.memory_regions()? {
            self.map_memory(addr, &data);
        }

        tracing::warn!(
            "TCG: loaded a {} boot image for vCPU {} into emulated memory, but the TCG \
             interpreter executes only a handful of opcodes — this guest will not run. \
             Use KVM, WHPX, or HVF.",
            boot.protocol(),
            vcpu.id()
        );

        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        tracing::info!("Shutting down TCG backend");
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Create the best available hypervisor backend.
pub fn create_backend() -> Result<Box<dyn HypervisorBackend>> {
    let platform = HypervisorPlatform::detect();

    tracing::info!("Detected hypervisor platform: {:?}", platform);

    match platform {
        #[cfg(target_os = "linux")]
        HypervisorPlatform::Kvm => {
            use crate::backends::kvm::KvmBackend;
            Ok(Box::new(KvmBackend::new()?))
        }
        #[cfg(target_os = "windows")]
        HypervisorPlatform::Whpx => {
            use crate::backends::whpx::WhpxBackend;
            Ok(Box::new(WhpxBackend::new()?))
        }
        // x86_64 only: the HVF backend uses Hypervisor.framework's VMX API,
        // which does not exist on Apple Silicon. On aarch64 macOS this arm is
        // absent and `Hvf` falls through to TCG below.
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        HypervisorPlatform::Hvf => {
            use crate::backends::hvf::HvfBackend;
            Ok(Box::new(HvfBackend::new()?))
        }
        HypervisorPlatform::Tcg | _ => Ok(Box::new(TcgBackend::new())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_platform_display() {
        assert_eq!(HypervisorPlatform::Kvm.to_string(), "Kvm");
        assert_eq!(HypervisorPlatform::Whpx.to_string(), "Whpx");
        assert_eq!(HypervisorPlatform::Hvf.to_string(), "Hvf");
        assert_eq!(HypervisorPlatform::Tcg.to_string(), "Tcg");
    }

    #[test]
    fn test_platform_detect_returns_value() {
        // detect() should always return a valid platform (at minimum Tcg fallback)
        let platform = HypervisorPlatform::detect();
        let valid = matches!(
            platform,
            HypervisorPlatform::Kvm
                | HypervisorPlatform::Whpx
                | HypervisorPlatform::Hvf
                | HypervisorPlatform::Tcg
        );
        assert!(
            valid,
            "detect() returned unexpected platform: {:?}",
            platform
        );
    }

    #[test]
    fn test_tcg_backend_defaults() {
        let backend = TcgBackend::new();
        assert_eq!(backend.platform(), HypervisorPlatform::Tcg);
        let caps = backend.capabilities();
        assert!(caps.max_vcpus > 0);
        assert!(caps.max_memory > 0);
        assert!(caps.supports_apic);
        assert!(!caps.supports_nested_virt);
    }

    #[test]
    fn test_hypervisor_vm_new() {
        let vm = HypervisorVm::new(HypervisorPlatform::Tcg, 4, 8192);
        assert_eq!(vm.platform(), HypervisorPlatform::Tcg);
        assert_eq!(vm.vcpu_count, 4);
        assert_eq!(vm.memory_size, 8192);
    }

    #[tokio::test]
    async fn test_tcg_create_vm() {
        let backend = TcgBackend::new();
        let vm = backend
            .create_vm(2, 1024)
            .await
            .expect("create_vm should succeed");
        assert_eq!(vm.platform(), HypervisorPlatform::Tcg);
    }

    #[tokio::test]
    async fn test_tcg_create_vm_too_many_vcpus() {
        let backend = TcgBackend::new();
        let result = backend.create_vm(999_999, 1024).await;
        assert!(result.is_err());
    }

    #[test]
    fn test_capabilities_default() {
        let caps = HypervisorCapabilities::default();
        assert_eq!(caps.max_vcpus, 0);
        assert_eq!(caps.max_memory, 0);
    }

    #[test]
    fn test_platform_equality() {
        assert_eq!(HypervisorPlatform::Kvm, HypervisorPlatform::Kvm);
        assert_ne!(HypervisorPlatform::Kvm, HypervisorPlatform::Whpx);
    }

    #[tokio::test]
    async fn test_tcg_run_vcpu_hlt() {
        let backend = TcgBackend::new();
        // Load a HLT instruction (0xF4) at address 0
        backend.map_memory(0, &[0xF4]);
        let vcpu = VCpu::new(0);
        // set RIP to 0
        let mut regs = vcpu.registers();
        regs.rip = 0;
        vcpu.set_registers(regs);

        let exit = backend.run_vcpu(&vcpu).await.unwrap();
        assert!(matches!(exit, VmExit::Hlt));
        // RIP should advance past the instruction
        assert_eq!(vcpu.registers().rip, 1);
    }

    #[tokio::test]
    async fn test_tcg_run_vcpu_io_out() {
        let backend = TcgBackend::new();
        // OUT 0x80, AL  → 0xE6 0x80
        backend.map_memory(0, &[0xE6, 0x80]);
        let vcpu = VCpu::new(0);
        let mut regs = vcpu.registers();
        regs.rip = 0;
        regs.rax = 0x42;
        vcpu.set_registers(regs);

        let exit = backend.run_vcpu(&vcpu).await.unwrap();
        match exit {
            VmExit::Io {
                port,
                direction,
                size,
                data,
            } => {
                assert_eq!(port, 0x80);
                assert_eq!(direction, IoDirection::Out);
                assert_eq!(size, 1);
                assert_eq!(data, 0x42);
            }
            other => panic!("expected Io exit, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_tcg_run_vcpu_cli_sti() {
        let backend = TcgBackend::new();
        // CLI (0xFA), STI (0xFB)
        backend.map_memory(0, &[0xFA, 0xFB]);
        let vcpu = VCpu::new(0);
        let mut regs = vcpu.registers();
        regs.rip = 0;
        regs.rflags = 1 << 9; // IF set
        vcpu.set_registers(regs);

        // CLI should clear IF
        backend.run_vcpu(&vcpu).await.unwrap();
        assert_eq!(vcpu.registers().rflags & (1 << 9), 0);

        // STI should set IF
        backend.run_vcpu(&vcpu).await.unwrap();
        assert_ne!(vcpu.registers().rflags & (1 << 9), 0);
    }

    #[tokio::test]
    async fn test_tcg_inject_interrupt() {
        let backend = TcgBackend::new();
        // NOP at address 0 so run_vcpu has something to fetch
        backend.map_memory(0, &[0x90]);
        let vcpu = VCpu::new(0);
        let mut regs = vcpu.registers();
        regs.rip = 0;
        regs.rflags = 1 << 9; // IF set
        vcpu.set_registers(regs);

        // Inject interrupt
        backend.inject_interrupt(&vcpu, 0x20).await.unwrap();
        assert_eq!(backend.pending_interrupts.lock().len(), 1);

        // run_vcpu should deliver the interrupt (InterruptWindow exit)
        let exit = backend.run_vcpu(&vcpu).await.unwrap();
        assert!(matches!(exit, VmExit::InterruptWindow));
        // Queue should now be empty
        assert!(backend.pending_interrupts.lock().is_empty());
    }

    #[tokio::test]
    async fn test_tcg_unknown_opcode_exception() {
        let backend = TcgBackend::new();
        // 0x0F 0x0B = UD2 — but our TCG doesn't know 0x0F prefix, so it's #UD
        backend.map_memory(0, &[0x0F]);
        let vcpu = VCpu::new(0);
        let mut regs = vcpu.registers();
        regs.rip = 0;
        vcpu.set_registers(regs);

        let exit = backend.run_vcpu(&vcpu).await.unwrap();
        match exit {
            VmExit::Exception { vector, .. } => assert_eq!(vector, 6), // #UD
            other => panic!("expected Exception, got {:?}", other),
        }
    }

    #[test]
    fn test_tcg_map_memory() {
        let backend = TcgBackend::new();
        backend.map_memory(0x100, &[0xAA, 0xBB, 0xCC]);
        assert_eq!(backend.fetch_byte(0x100), Some(0xAA));
        assert_eq!(backend.fetch_byte(0x102), Some(0xCC));
        assert_eq!(backend.fetch_byte(0x103), None);
    }

    #[tokio::test]
    async fn test_hypervisor_vm_map_memory_tcg() {
        let backend = TcgBackend::new();
        let vm = backend.create_vm(1, 1024).await.unwrap();
        // TCG VMs should have a mapper
        assert!(vm.map_memory(0x1000, &[0xDE, 0xAD]).is_ok());
    }

    #[test]
    fn test_hypervisor_vm_map_memory_no_mapper() {
        let vm = HypervisorVm::new(HypervisorPlatform::Kvm, 1, 1024);
        // Without a mapper, map_memory should return an error
        assert!(vm.map_memory(0, &[0]).is_err());
    }
}
