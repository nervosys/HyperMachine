//! AI-scriptable VM with enhanced capabilities for autonomous agents

use crate::{
    AgentError, Capability, CapabilitySet, GuestAgent, GuestExec, GuestOutput, Result, Sandbox,
    SandboxConfig, ScriptEngine,
};
use ih2_core::{BootSource, VMConfig, VMState, VM};
use ih2_guest_agent::PtySize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio::time::timeout;

/// VM builder with AI agent capabilities
pub struct AgentVMBuilder {
    config: VMConfig,
    sandbox_config: SandboxConfig,
    capabilities: CapabilitySet,
    script_timeout: Duration,
}

impl AgentVMBuilder {
    pub fn new() -> Self {
        Self {
            config: VMConfig::default(),
            sandbox_config: SandboxConfig::default(),
            capabilities: CapabilitySet::default(),
            script_timeout: Duration::from_secs(300),
        }
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.config.name = name.into();
        self
    }

    pub fn cpu_cores(mut self, count: u32) -> Self {
        self.config.vcpu_count = count;
        self
    }

    pub fn memory_gb(mut self, gb: u64) -> Self {
        self.config.memory_size = gb.saturating_mul(1 << 30);
        self
    }

    /// Guest memory in MiB, for sizes a whole GiB does not fit: E2B sizes
    /// sandboxes in MiB.
    pub fn memory_mb(mut self, mb: u64) -> Self {
        self.config.memory_size = mb.saturating_mul(1 << 20);
        self
    }

    pub fn enable_gpu(mut self, enable: bool) -> Self {
        self.config.enable_gpu = enable;
        self
    }

    pub fn enable_networking(mut self, enable: bool) -> Self {
        self.config.enable_networking = enable;
        self
    }

    pub fn with_tracing(mut self) -> Self {
        self.config.enable_tracing = true;
        self
    }

    /// Set what this VM boots.
    ///
    /// Without one the VM is created with vCPUs and empty guest memory, so
    /// [`AgentVM::launch`] has nothing to execute.
    pub fn boot(mut self, source: BootSource) -> Self {
        self.config.boot = Some(source);
        self
    }

    /// Boot a Linux kernel, with an optional initrd and command line.
    pub fn boot_linux(
        mut self,
        kernel: impl Into<std::path::PathBuf>,
        initrd: Option<impl Into<std::path::PathBuf>>,
        cmdline: impl Into<String>,
    ) -> Self {
        let mut source = BootSource::linux(kernel).with_cmdline(cmdline);
        if let Some(initrd) = initrd {
            source = source.with_initrd(initrd);
        }
        self.config.boot = Some(source);
        self
    }

    pub fn script_timeout(mut self, timeout: Duration) -> Self {
        self.script_timeout = timeout;
        self
    }

    /// What scripts on this VM are allowed to do.
    ///
    /// Defaults to [`CapabilitySet::default`] (`VmRead` + `Metrics`).
    /// [`ScriptEngine`] requires `VmRead`, so a set without it refuses every
    /// script.
    pub fn capabilities(mut self, capabilities: CapabilitySet) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Resource limits for script execution.
    ///
    /// `max_cpu_time` bounds a script alongside [`Self::script_timeout`] — the
    /// stricter of the two wins. See [`Sandbox`] for what this does and does
    /// not enforce.
    pub fn sandbox(mut self, config: SandboxConfig) -> Self {
        self.sandbox_config = config;
        self
    }

    pub async fn build(self) -> Result<AgentVM> {
        let vm = VM::new(self.config)?;
        let script_engine =
            ScriptEngine::with_limits(self.capabilities.clone(), &self.sandbox_config);
        let sandbox = Sandbox::new(self.sandbox_config);

        Ok(AgentVM {
            backend: GuestBackend::Vm(Arc::new(vm)),
            script_engine: Arc::new(script_engine),
            sandbox: Arc::new(sandbox),
            script_timeout: self.script_timeout,
            started_at: RwLock::new(None),
            capabilities: self.capabilities,
        })
    }
}

impl Default for AgentVMBuilder {
    fn default() -> Self {
        Self::new()
    }
}

enum GuestBackend {
    Vm(Arc<VM>),
    #[cfg(target_os = "linux")]
    Process(ProcessState),
    #[cfg(windows)]
    Hcs(HcsState),
}

/// A guest in a VM Windows runs, reached over a Hyper-V socket.
#[cfg(windows)]
struct HcsState {
    guest: parking_lot::Mutex<Option<crate::hcs_guest::HcsGuest>>,
    id: windows_sys::core::GUID,
    name: String,
    vcpu_count: u32,
    memory_size: u64,
}

#[cfg(windows)]
impl HcsState {
    fn channel(&self) -> ChannelTarget {
        ChannelTarget::HvSocket(self.id)
    }
}

/// A guest run by a host process and reached over a Unix socket: a
/// namespace sandbox or a wasm machine.
#[cfg(target_os = "linux")]
struct ProcessState {
    guest: parking_lot::Mutex<Option<HostedGuest>>,
    socket: std::path::PathBuf,
    /// The guest's vsock port behind `socket` (a wasm machine), or none when
    /// the agent listens on `socket` itself (a namespace sandbox).
    vsock_port: Option<u32>,
    /// Standby/wake handle for a wasm machine (`SIGSTOP`/`SIGCONT`), or `None`
    /// for a namespace process sandbox.
    standby: Option<Arc<crate::wasm_guest::WasmStandby>>,
    vcpu_count: u32,
    memory_size: u64,
}

#[cfg(target_os = "linux")]
impl ProcessState {
    fn channel(&self) -> ChannelTarget {
        match self.vsock_port {
            Some(port) => ChannelTarget::UnixVsock(self.socket.clone(), port, self.standby.clone()),
            None => ChannelTarget::Unix(self.socket.clone()),
        }
    }
}

#[cfg(target_os = "linux")]
enum HostedGuest {
    Process(crate::process_guest::ProcessGuest),
    Wasm(crate::wasm_guest::WasmGuest),
}

#[cfg(target_os = "linux")]
impl HostedGuest {
    fn running(&self) -> bool {
        match self {
            Self::Process(guest) => guest.running(),
            Self::Wasm(guest) => guest.running(),
        }
    }

    fn log_text(&self) -> String {
        match self {
            Self::Process(guest) => guest.log_text(),
            Self::Wasm(guest) => guest.log_text(),
        }
    }

    fn stop(self) {
        match self {
            Self::Process(guest) => {
                let _ = guest.stop();
            }
            Self::Wasm(guest) => {
                let _ = guest.stop();
            }
        }
    }
}

/// How to open a fresh connection to the guest agent.
#[derive(Clone)]
enum ChannelTarget {
    /// The agent's vsock port in a VM Windows runs.
    #[cfg(windows)]
    HvSocket(windows_sys::core::GUID),
    Vsock(Arc<parking_lot::Mutex<ih2_core::devices::virtio_vsock::VsockDevice>>),
    #[cfg(target_os = "linux")]
    Unix(std::path::PathBuf),
    /// A vsock port behind a Unix socket, by Firecracker's convention, with
    /// an optional wasm standby handle to wake before connecting.
    #[cfg(target_os = "linux")]
    UnixVsock(
        std::path::PathBuf,
        u32,
        Option<Arc<crate::wasm_guest::WasmStandby>>,
    ),
}

impl ChannelTarget {
    fn connect(&self, timeout: Duration) -> Result<GuestAgent> {
        match self {
            Self::Vsock(device) => GuestAgent::over_vsock(Arc::clone(device), timeout),
            #[cfg(windows)]
            Self::HvSocket(vm) => {
                GuestAgent::over_hvsocket(*vm, ih2_guest_agent::GUEST_AGENT_PORT, timeout)
            }
            #[cfg(target_os = "linux")]
            Self::Unix(path) => GuestAgent::over_unix(path),
            #[cfg(target_os = "linux")]
            Self::UnixVsock(path, port, standby) => {
                if let Some(standby) = standby {
                    let _ = standby.wake();
                }
                // Restored `iu` processes restart their host-side ephemeral
                // vsock port counter from the bottom of the range while the
                // restored guest kernel can still hold open sockets (e.g. 9P
                // volume mounts) on those four-tuples. Retry past collisions.
                GuestAgent::over_unix_vsock_retrying(path, *port, timeout, 64)
            }
        }
    }
}

/// Virtual machine (or namespace process sandbox, or wasm machine) with AI
/// agent capabilities.
pub struct AgentVM {
    backend: GuestBackend,
    script_engine: Arc<ScriptEngine>,
    sandbox: Arc<Sandbox>,
    script_timeout: Duration,
    started_at: RwLock<Option<Instant>>,
    /// What this VM's callers are allowed to do.
    ///
    /// The script engine holds its own copy, but the guest-exec path needs to
    /// consult the set directly: running a command inside the guest is a
    /// different power from reading a VM, and gating it on the same capability
    /// would make `VmRead` mean "may run anything in there".
    capabilities: CapabilitySet,
}

impl AgentVM {
    /// Create a new builder
    pub fn builder() -> AgentVMBuilder {
        AgentVMBuilder::new()
    }

    /// Wrap a running [`crate::process_guest::ProcessGuest`] so every guest
    /// agent operation (exec, processes, files, port forwards) drives it the
    /// same way as a microVM, without KVM or root.
    #[cfg(target_os = "linux")]
    pub fn from_process(
        guest: crate::process_guest::ProcessGuest,
        capabilities: CapabilitySet,
        vcpu_count: u32,
        memory_size: u64,
    ) -> Self {
        let socket = guest.socket().to_path_buf();
        Self::hosted(
            HostedGuest::Process(guest),
            socket,
            None,
            None,
            capabilities,
            vcpu_count,
            memory_size,
        )
    }

    /// Wrap a running [`crate::wasm_guest::WasmGuest`] so every guest agent
    /// operation drives it the same way as a microVM, without KVM or root.
    /// One vCPU: a wasm machine is uniprocessor.
    #[cfg(target_os = "linux")]
    pub fn from_wasm(
        guest: crate::wasm_guest::WasmGuest,
        capabilities: CapabilitySet,
        memory_size: u64,
    ) -> Self {
        let socket = guest.socket().to_path_buf();
        let standby = guest.standby_handle();
        Self::hosted(
            HostedGuest::Wasm(guest),
            socket,
            Some(ih2_guest_agent::GUEST_AGENT_PORT),
            Some(standby),
            capabilities,
            1,
            memory_size,
        )
    }

    /// Wrap a running [`crate::hcs_guest::HcsGuest`] so every guest agent
    /// operation drives it the same way as a microVM.
    #[cfg(windows)]
    pub fn from_hcs(
        guest: crate::hcs_guest::HcsGuest,
        capabilities: CapabilitySet,
        vcpu_count: u32,
        memory_size: u64,
    ) -> Self {
        let sandbox_config = SandboxConfig::default();
        Self {
            script_engine: Arc::new(ScriptEngine::with_limits(
                capabilities.clone(),
                &sandbox_config,
            )),
            sandbox: Arc::new(Sandbox::new(sandbox_config)),
            backend: GuestBackend::Hcs(HcsState {
                id: guest.id(),
                name: guest.name().to_string(),
                guest: parking_lot::Mutex::new(Some(guest)),
                vcpu_count,
                memory_size,
            }),
            script_timeout: Duration::from_secs(300),
            started_at: RwLock::new(Some(Instant::now())),
            capabilities,
        }
    }

    #[cfg(target_os = "linux")]
    #[allow(clippy::too_many_arguments)]
    fn hosted(
        guest: HostedGuest,
        socket: std::path::PathBuf,
        vsock_port: Option<u32>,
        standby: Option<Arc<crate::wasm_guest::WasmStandby>>,
        capabilities: CapabilitySet,
        vcpu_count: u32,
        memory_size: u64,
    ) -> Self {
        let sandbox_config = SandboxConfig::default();
        let script_engine = ScriptEngine::with_limits(capabilities.clone(), &sandbox_config);
        let sandbox = Sandbox::new(sandbox_config);
        Self {
            backend: GuestBackend::Process(ProcessState {
                guest: parking_lot::Mutex::new(Some(guest)),
                socket,
                vsock_port,
                standby,
                vcpu_count,
                memory_size,
            }),
            script_engine: Arc::new(script_engine),
            sandbox: Arc::new(sandbox),
            script_timeout: Duration::from_secs(300),
            started_at: RwLock::new(Some(Instant::now())),
            capabilities,
        }
    }

    /// For a running Linux namespace sandbox: the host process every
    /// process in it descends from, the memory it was given, and its cores.
    /// `None` for a VM or a wasm machine.
    #[must_use]
    pub fn namespace_process(&self) -> Option<(u32, u64, u32)> {
        match &self.backend {
            GuestBackend::Vm(_) => None,
            #[cfg(windows)]
            GuestBackend::Hcs(_) => None,
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => match &*proc.guest.lock() {
                Some(HostedGuest::Process(guest)) => guest
                    .host_pid()
                    .map(|pid| (pid, proc.memory_size, proc.vcpu_count)),
                _ => None,
            },
        }
    }

    /// Whether this guest is run by a host process rather than a VM: a Linux
    /// namespace sandbox or a wasm machine.
    #[must_use]
    pub fn is_process(&self) -> bool {
        match &self.backend {
            GuestBackend::Vm(_) => false,
            #[cfg(windows)]
            GuestBackend::Hcs(_) => false,
            #[cfg(target_os = "linux")]
            GuestBackend::Process(_) => true,
        }
    }

    /// The underlying microVM, or `None` for a process sandbox.
    #[must_use]
    pub fn try_vm(&self) -> Option<Arc<VM>> {
        match &self.backend {
            GuestBackend::Vm(vm) => Some(Arc::clone(vm)),
            #[cfg(windows)]
            GuestBackend::Hcs(_) => None,
            #[cfg(target_os = "linux")]
            GuestBackend::Process(_) => None,
        }
    }

    fn require_vm(&self, what: &str) -> Result<&Arc<VM>> {
        // Only the backends of these two platforms are refused.
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = what;
        match &self.backend {
            GuestBackend::Vm(vm) => Ok(vm),
            #[cfg(windows)]
            GuestBackend::Hcs(_) => Err(AgentError::Script(format!(
                "{what} requires IronHypervisor's own microVM backend (not available on a VM \
                 Windows runs)"
            ))),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(_) => Err(AgentError::Script(format!(
                "{what} requires a microVM backend (not available on a process sandbox or \
                 wasm machine)"
            ))),
        }
    }

    /// The wall-clock bound applied to a script.
    ///
    /// Two settings can bound a script — the builder's `script_timeout` and the
    /// sandbox's `max_cpu_time` — so the stricter one wins. Honouring only one
    /// would silently ignore a caller who tightened the other.
    pub fn effective_script_timeout(&self) -> Duration {
        self.script_timeout
            .min(Duration::from_secs(self.sandbox.config().max_cpu_time))
    }

    /// Evaluate a Rhai script on the host against a read-only view of this VM.
    ///
    /// This does **not** execute anything inside the guest — see the
    /// [`script`](crate::script) module docs.
    pub async fn execute_agent_script(&self, script: &str) -> Result<serde_json::Value> {
        tracing::info!("Executing agent script");

        // Bounded by wall-clock time and by the engine's own operation limit.
        // The `Sandbox` is a policy object, not OS-level containment: what keeps
        // a script off the network and filesystem is that Rhai's default engine
        // registers no I/O at all.
        let vm = Arc::clone(self.require_vm("agent scripting")?);
        let script_engine = Arc::clone(&self.script_engine);
        let script = script.to_string();

        let result = timeout(self.effective_script_timeout(), async move {
            script_engine.execute(&script, vm).await
        })
        .await
        .map_err(|_| AgentError::Timeout("Script execution timed out".to_string()))??;

        tracing::info!("Agent script completed successfully");
        Ok(result)
    }

    /// Get VM state
    pub fn state(&self) -> VMState {
        match &self.backend {
            GuestBackend::Vm(vm) => vm.state(),
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => {
                if hcs.guest.lock().as_ref().is_some_and(|g| g.running()) {
                    VMState::Running
                } else {
                    VMState::Stopped
                }
            }
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => {
                let guard = proc.guest.lock();
                if guard.as_ref().is_some_and(|g| g.running()) {
                    VMState::Running
                } else {
                    VMState::Stopped
                }
            }
        }
    }

    /// Start the VM without executing guest code.
    ///
    /// This moves the VM into the `Running` state and makes it visible to the
    /// rest of the stack, but nothing drives its vCPUs. Use [`Self::launch`] to
    /// actually boot the guest.
    pub async fn start(&self) -> Result<()> {
        self.require_vm("start")?.start().await?;
        *self.started_at.write().await = Some(Instant::now());
        Ok(())
    }

    /// Provision the VM on its hypervisor backend, load its boot source, and
    /// run the guest.
    ///
    /// On return the guest is executing on a background task. This is what a
    /// CLI or API "start this VM" handler wants.
    pub async fn launch(&self) -> Result<()> {
        self.require_vm("launch")?.launch().await?;
        *self.started_at.write().await = Some(Instant::now());
        Ok(())
    }

    /// Become the guest a snapshot holds and run it, instead of booting.
    ///
    /// Attach the guest channel (same CID) and any network device (same MAC)
    /// first, as the snapshotted VM had them. The clock is continued, because
    /// a guest agent runs on Linux and Linux schedules by time; its wall clock
    /// is then stale by as long as the snapshot sat, which
    /// [`Self::set_guest_clock`] corrects.
    pub async fn launch_from_snapshot(&self, snapshot: &std::path::Path) -> Result<()> {
        self.launch_from_snapshot_prefaulted(snapshot, &[]).await
    }

    /// [`Self::launch_from_snapshot`], with the guest-physical ranges in
    /// `prefault` mapped before the guest runs -- the snapshot's working set,
    /// as [`Self::touched_ranges`] found it on a guest restored earlier.
    pub async fn launch_from_snapshot_prefaulted(
        &self,
        snapshot: &std::path::Path,
        prefault: &[(u64, u64)],
    ) -> Result<()> {
        self.require_vm("snapshot restore")?
            .launch_from_snapshot_prefaulted(
                snapshot,
                ih2_core::snapshot::machine::ClockOnRestore::Continue,
                prefault,
            )
            .await?;
        *self.started_at.write().await = Some(Instant::now());
        Ok(())
    }

    /// Every guest page this VM has touched since its memory was mapped, as
    /// guest-physical (address, length) ranges. See `VM::touched_ranges`.
    pub fn touched_ranges(&self) -> Result<Vec<(u64, u64)>> {
        Ok(self.require_vm("touched_ranges")?.touched_ranges()?)
    }

    /// Pause, write this VM to `snapshot`, and resume it.
    pub async fn snapshot_to(&self, snapshot: &std::path::Path) -> Result<()> {
        let vm = self.require_vm("snapshot")?;
        vm.pause().await?;
        let written = vm.snapshot_with(snapshot, true).await;
        vm.resume().await?;
        written?;
        Ok(())
    }

    /// Pause, write this VM to `snapshot` as only what it changed since the
    /// image it was restored from, and stop it.
    ///
    /// What suspending an idle sandbox is: its host memory goes back to the
    /// host, and [`Self::launch_from_snapshot`] on a fresh VM brings it back.
    /// On failure the VM is resumed rather than left paused.
    pub async fn suspend_to(&self, snapshot: &std::path::Path) -> Result<()> {
        let vm = self.require_vm("suspend")?;
        vm.pause().await?;
        if let Err(e) = vm.snapshot_layered(snapshot).await {
            vm.resume().await?;
            return Err(e.into());
        }
        self.stop().await
    }

    /// Pause, write this VM to `snapshot` whole, and stop it.
    ///
    /// [`Self::suspend_to`] for a guest that was not restored from an image:
    /// one that booted has no image its memory is a change against, so all of
    /// it is written. Larger and slower to write than a layered suspend, and
    /// the only kind such a guest can have. On failure the VM is resumed
    /// rather than left paused.
    pub async fn suspend_whole_to(&self, snapshot: &std::path::Path) -> Result<()> {
        let vm = self.require_vm("suspend")?;
        vm.pause().await?;
        if let Err(e) = vm.snapshot_with(snapshot, false).await {
            vm.resume().await?;
            return Err(e.into());
        }
        self.stop().await
    }

    /// Pause, write this VM to `snapshot` whole, run `while_paused`, and
    /// resume it.
    ///
    /// A checkpoint with a chance to copy whatever else must match the memory
    /// just written -- the guest's disk -- before the guest runs again and
    /// changes it. `whole` writes all of the guest's memory, which a guest
    /// that was not restored from an image needs; otherwise only what it
    /// changed since that image is written, as [`Self::checkpoint_to`] does.
    /// `while_paused` runs on a thread that may block. The VM is resumed
    /// whatever happens.
    ///
    /// # Errors
    ///
    /// The snapshot could not be written, or `while_paused` failed.
    pub async fn checkpoint_with<T>(
        &self,
        snapshot: &std::path::Path,
        whole: bool,
        while_paused: impl FnOnce() -> std::result::Result<T, String>,
    ) -> Result<T> {
        let vm = self.require_vm("checkpoint")?;
        vm.pause().await?;
        let written = if whole {
            vm.snapshot_with(snapshot, false).await
        } else {
            vm.snapshot_layered(snapshot).await
        };
        let copied = match &written {
            Ok(()) => Some(tokio::task::block_in_place(while_paused)),
            Err(_) => None,
        };
        vm.resume().await?;
        written?;
        copied
            .expect("run when the snapshot was written")
            .map_err(AgentError::Script)
    }

    /// Pause, run `while_paused`, and resume, writing nothing.
    ///
    /// For copying what the guest must not change meanwhile -- its disk --
    /// when its memory is not wanted. `while_paused` runs on a thread that
    /// may block. The VM is resumed whatever happens.
    ///
    /// # Errors
    ///
    /// The VM could not be paused or resumed, or `while_paused` failed.
    pub async fn paused_while<T>(
        &self,
        while_paused: impl FnOnce() -> std::result::Result<T, String>,
    ) -> Result<T> {
        let vm = self.require_vm("pause")?;
        vm.pause().await?;
        let done = tokio::task::block_in_place(while_paused);
        vm.resume().await?;
        done.map_err(AgentError::Script)
    }

    /// Pause, write this VM to `snapshot` as only what it changed since the
    /// image it was restored from, and resume it: a checkpoint to fork from,
    /// which the guest sees as a pause of a few milliseconds.
    pub async fn checkpoint_to(&self, snapshot: &std::path::Path) -> Result<()> {
        let vm = self.require_vm("checkpoint")?;
        vm.pause().await?;
        let written = vm.snapshot_layered(snapshot).await;
        vm.resume().await?;
        written?;
        Ok(())
    }

    /// Set the guest's wall clock to the host's, through the guest agent.
    ///
    /// # Errors
    ///
    /// The agent did not run `date`, or it failed.
    pub async fn set_guest_clock(&self, timeout: Duration) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let exec = self
            .exec_in_guest("/bin/date", &["-s".to_string(), format!("@{now}")], timeout)
            .await?;
        if exec.exit_code != Some(0) {
            return Err(AgentError::Script(format!(
                "setting the guest clock: {}",
                exec.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Whether this VM has a boot source configured.
    pub fn has_boot_source(&self) -> bool {
        match &self.backend {
            GuestBackend::Vm(vm) => vm.config().boot.is_some(),
            #[cfg(windows)]
            GuestBackend::Hcs(_) => false,
            #[cfg(target_os = "linux")]
            GuestBackend::Process(_) => false,
        }
    }

    /// Stop the VM or process sandbox.
    pub async fn stop(&self) -> Result<()> {
        match &self.backend {
            GuestBackend::Vm(vm) => {
                vm.stop().await?;
            }
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => {
                let guest = hcs.guest.lock().take();
                if let Some(guest) = guest {
                    tokio::task::spawn_blocking(move || guest.stop())
                        .await
                        .map_err(|e| AgentError::Script(format!("stopping the VM: {e}")))??;
                }
            }
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => {
                let guest = proc.guest.lock().take();
                if let Some(guest) = guest {
                    let _ = tokio::task::spawn_blocking(move || guest.stop()).await;
                }
            }
        }
        *self.started_at.write().await = None;
        Ok(())
    }

    /// A wasm machine: write its memory to `image` and stop it, for
    /// [`crate::wasm_guest::WasmGuestConfig::restore`]. Returns what was
    /// written. See [`crate::wasm_guest::WasmGuest::save_and_stop`].
    ///
    /// # Errors
    ///
    /// Not a wasm machine, or not running; or the save failed, and the
    /// machine runs on as it was.
    #[cfg(target_os = "linux")]
    pub async fn save_and_stop(&self, image: &std::path::Path) -> Result<String> {
        let GuestBackend::Process(proc) = &self.backend else {
            return Err(AgentError::Script(
                "saving to an image is for a wasm machine; a microVM suspends".into(),
            ));
        };
        // Taken out, so the lock is not held across the arms below.
        let taken = proc.guest.lock().take();
        let mut guest = match taken {
            Some(HostedGuest::Wasm(guest)) => guest,
            Some(other) => {
                *proc.guest.lock() = Some(other);
                return Err(AgentError::Script(
                    "a process sandbox has no memory image to save; its files are on disk".into(),
                ));
            }
            None => return Err(AgentError::Script("the machine is not running".into())),
        };
        let image = image.to_path_buf();
        let (guest, saved) = tokio::task::spawn_blocking(move || {
            let saved = guest.save_and_stop(&image);
            (guest, saved)
        })
        .await
        .map_err(|e| AgentError::Script(format!("the save's task failed: {e}")))?;
        match saved {
            Ok(written) => {
                *self.started_at.write().await = None;
                Ok(written)
            }
            Err(e) => {
                if guest.running() {
                    *proc.guest.lock() = Some(HostedGuest::Wasm(guest));
                }
                Err(e)
            }
        }
    }

    /// A wasm machine: write its memory to `image` and let it run on, for
    /// any number of machines to start from. Returns what was written. With
    /// `copy_disks`, each writable disk is copied beside the image as it is
    /// at that moment. See [`crate::wasm_guest::save`].
    ///
    /// # Errors
    ///
    /// Not a running wasm machine, or the save failed; either way it runs on.
    #[cfg(target_os = "linux")]
    pub async fn save_running(&self, image: &std::path::Path, copy_disks: bool) -> Result<String> {
        let GuestBackend::Process(proc) = &self.backend else {
            return Err(AgentError::Script(
                "saving to an image is for a wasm machine; a microVM checkpoints".into(),
            ));
        };
        let control = match &*proc.guest.lock() {
            Some(HostedGuest::Wasm(guest)) => {
                let _ = guest.wake()?;
                guest.control().to_path_buf()
            }
            Some(HostedGuest::Process(_)) => {
                return Err(AgentError::Script(
                    "a process sandbox has no memory image to save; its files are on disk".into(),
                ))
            }
            None => return Err(AgentError::Script("the machine is not running".into())),
        };
        let image = image.to_path_buf();
        tokio::task::spawn_blocking(move || crate::wasm_guest::save(&control, &image, copy_disks))
            .await
            .map_err(|e| AgentError::Script(format!("the save's task failed: {e}")))?
    }

    /// Stop the guest's vCPUs (or `SIGSTOP` a wasm machine's `iu` process) and
    /// keep its memory resident; the next traffic sent to it resumes it. See
    /// [`ih2_core::VM::standby`].
    pub async fn standby(&self) -> Result<()> {
        match &self.backend {
            GuestBackend::Vm(vm) => {
                vm.standby().await?;
                Ok(())
            }
            #[cfg(windows)]
            GuestBackend::Hcs(_) => Err(AgentError::Script(
                "standby is not available on a VM Windows runs".into(),
            )),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => match &proc.standby {
                Some(standby) => standby.standby(),
                None => Err(AgentError::Script(
                    "standby requires --backend vm or --backend wasm (not available on a \
                     namespace process sandbox)"
                        .into(),
                )),
            },
        }
    }

    /// Whether the guest is stopped in standby, waiting for traffic.
    pub fn in_standby(&self) -> bool {
        match &self.backend {
            GuestBackend::Vm(vm) => vm.in_standby(),
            #[cfg(windows)]
            GuestBackend::Hcs(_) => false,
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => proc.standby.as_ref().is_some_and(|s| s.in_standby()),
        }
    }

    /// Resume a guest stopped in standby. Returns whether it was in standby.
    pub async fn wake(&self) -> Result<bool> {
        match &self.backend {
            GuestBackend::Vm(vm) => Ok(vm.wake().await?),
            #[cfg(windows)]
            GuestBackend::Hcs(_) => Ok(false),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => match &proc.standby {
                Some(standby) => standby.wake(),
                None => Ok(false),
            },
        }
    }

    /// How many times traffic has woken this guest from standby, and how long
    /// the last wake took.
    pub fn standby_wakes(&self) -> (u64, Duration) {
        match &self.backend {
            GuestBackend::Vm(vm) => vm.standby_wakes(),
            #[cfg(windows)]
            GuestBackend::Hcs(_) => (0, Duration::ZERO),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => proc
                .standby
                .as_ref()
                .map_or((0, Duration::ZERO), |s| s.standby_wakes()),
        }
    }

    /// A lightweight synchronous wake callback for a wasm machine (used by
    /// inbound network stream carriers to wake a `SIGSTOP`ped `iu` process
    /// before delivering frames). `None` for non-wasm guests.
    pub fn wasm_waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        match &self.backend {
            GuestBackend::Vm(_) => None,
            #[cfg(windows)]
            GuestBackend::Hcs(_) => None,
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => {
                let standby = proc.standby.clone()?;
                Some(Arc::new(move || {
                    let _ = standby.wake();
                }))
            }
        }
    }

    /// Pause the VM
    pub async fn pause(&self) -> Result<()> {
        self.require_vm("pause")?.pause().await?;
        Ok(())
    }

    /// Resume the VM
    pub async fn resume(&self) -> Result<()> {
        self.require_vm("resume")?.resume().await?;
        Ok(())
    }

    /// Get VM metrics for AI monitoring
    pub async fn get_metrics(&self) -> Result<VMMetrics> {
        let (vcpu_count, memory_size) = match &self.backend {
            GuestBackend::Vm(vm) => (vm.vcpus().len() as u32, vm.memory().total_size()),
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => (hcs.vcpu_count, hcs.memory_size),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => (proc.vcpu_count, proc.memory_size),
        };
        Ok(VMMetrics {
            state: self.state(),
            vcpu_count,
            memory_size,
            uptime_seconds: self
                .started_at
                .read()
                .await
                .map(|s| s.elapsed().as_secs())
                .unwrap_or(0),
            cpu_usage_percent: self.cpu_usage_percent().await,
            // Still unmeasured: knowing how much guest memory is actually in
            // use needs cooperation from inside the guest (virtio-balloon or a
            // guest agent), which does not exist yet.
            memory_used_bytes: None,
        })
    }

    /// Share of available vCPU time this VM has spent executing guest code.
    ///
    /// `VM`'s run loop already times every `run_vcpu` call, so this is measured
    /// rather than estimated: total guest time across all vCPUs, over the
    /// wall-clock time the VM has been started, times the vCPU count.
    ///
    /// Returns `None` when no vCPU has ever exited. That distinguishes a VM
    /// that is idle from one whose run loop never started at all -- `start()`
    /// without a boot source moves a VM to `Running` but never executes it, and
    /// reporting 0% there would claim an idle guest where there is no guest.
    pub async fn cpu_usage_percent(&self) -> Option<f64> {
        let vm = self.try_vm()?;
        let stats = vm.all_vcpu_stats();
        if stats.iter().all(|s| s.exits() == 0) {
            return None;
        }

        let elapsed = self.started_at.read().await.map(|s| s.elapsed())?;
        let available_ns = elapsed.as_nanos().checked_mul(stats.len() as u128)?;
        if available_ns == 0 {
            return None;
        }

        let busy_ns: u128 = stats.iter().map(|s| s.run_time_ns() as u128).sum();

        // Clamp: the two clocks are sampled independently, so a vCPU that was
        // executing when we read them can total marginally over 100%.
        Some(((busy_ns as f64 / available_ns as f64) * 100.0).clamp(0.0, 100.0))
    }

    /// What the guest has written to its console, without consuming it.
    ///
    /// `None` means no console device is attached, which is not the same as a
    /// guest that has printed nothing: nothing registers a serial device
    /// automatically, so a caller wanting a boot log must attach one to
    /// [`Self::vm`]'s device manager. Returning `Some("")` for an unattached
    /// console would read as a silent guest and send an agent looking for a
    /// bug that is not there.
    pub async fn console_output(&self) -> Option<String> {
        match &self.backend {
            GuestBackend::Vm(vm) => {
                let per_device = vm.console_output_by_device().await;
                if per_device.is_empty() {
                    return None;
                }
                Some(
                    per_device
                        .iter()
                        .map(|(_, bytes)| String::from_utf8_lossy(bytes))
                        .collect(),
                )
            }
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => hcs.guest.lock().as_ref().map(|g| g.console_text()),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => proc.guest.lock().as_ref().map(|g| g.log_text()),
        }
    }

    /// Whether the guest powered itself off cleanly (rather than asking to
    /// restart, crashing, or being stopped by the host).
    pub fn powered_off(&self) -> bool {
        match &self.backend {
            GuestBackend::Vm(vm) => vm.powered_off(),
            // Windows does not say which it was. The guest's kernel does, on
            // its console at every log level, and speaks only for itself.
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => hcs.guest.lock().as_ref().is_some_and(|g| {
                !g.running()
                    && g.console_text()
                        .lines()
                        .rev()
                        .take(5)
                        .any(|line| line.contains("reboot: Power down"))
            }),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => proc.guest.lock().as_ref().is_some_and(|g| match g {
                HostedGuest::Wasm(wasm) => wasm.powered_off(),
                HostedGuest::Process(_) => false,
            }),
        }
    }

    /// Write `bytes` to the guest's console input (the serial UART on a
    /// microVM, or `iu`'s stdin on a wasm machine). Returns `Ok(false)` when
    /// this guest has no console input attached.
    pub async fn console_input(&self, bytes: &[u8]) -> Result<bool> {
        match &self.backend {
            GuestBackend::Vm(vm) => {
                let Some(serial) = vm.devices().find_io_device(0x3F8).await else {
                    return Ok(false);
                };
                serial
                    .console_input(bytes)
                    .await
                    .map_err(|e| AgentError::Script(format!("console input: {e}")))?;
                Ok(true)
            }
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => match hcs.guest.lock().as_ref() {
                Some(guest) => guest.write_console(bytes).map(|()| true),
                None => Ok(false),
            },
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => {
                let guard = proc.guest.lock();
                match guard.as_ref() {
                    Some(HostedGuest::Wasm(wasm)) => {
                        wasm.write_console(bytes)?;
                        Ok(true)
                    }
                    _ => Ok(false),
                }
            }
        }
    }

    /// Attach the vsock channel a guest agent will connect over.
    ///
    /// Call this before the guest boots, and put [`Self::guest_kernel_args`]
    /// on its command line: virtio-mmio has no enumeration, so a guest that is
    /// not told the window exists will never probe it.
    pub async fn attach_guest_channel(&self, guest_cid: u64) -> Result<()> {
        self.require_vm("attach_guest_channel")?
            .attach_vsock(guest_cid)
            .await?;
        Ok(())
    }

    /// Kernel arguments that make a Linux guest find the channel attached by
    /// [`Self::attach_guest_channel`], or `None` if none is attached.
    pub fn guest_kernel_args(&self) -> Option<String> {
        self.try_vm().and_then(|vm| vm.vsock_kernel_args())
    }

    /// Run a program inside the guest and wait for it to finish.
    ///
    /// This is the operation `execute_script` was described as being and never
    /// was. It runs `program` directly — not through a shell — inside the
    /// guest operating system, through `ih2-guest-agentd` over vsock.
    ///
    /// A non-zero exit is a [`GuestExec`] with that exit code, not an error:
    /// the program ran, and its output is what explains the failure. An error
    /// here means the command could not be run at all.
    ///
    /// # Errors
    ///
    /// - [`AgentError::PermissionDenied`] without [`Capability::GuestExec`].
    /// - [`AgentError::Script`] when no channel is attached — which is a
    ///   different problem from a guest that does not answer, and is reported
    ///   differently so an operator is not sent looking in the guest for a
    ///   device the host never gave it.
    /// - [`AgentError::Timeout`] when nothing in the guest answers.
    pub async fn exec_in_guest(
        &self,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<GuestExec> {
        self.exec_in_guest_as(program, args, None, timeout).await
    }

    /// [`Self::exec_in_guest`] as `user`, by name or number (root if `None`).
    pub async fn exec_in_guest_as(
        &self,
        program: &str,
        args: &[String],
        user: Option<&str>,
        timeout: Duration,
    ) -> Result<GuestExec> {
        let target = self.guest_channel("run a command inside the guest")?;

        // The client polls a device (or blocks on a Unix socket), so keep it
        // off the async runtime.
        let program = program.to_string();
        let args = args.to_vec();
        let user = user.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            agent.exec_as(&program, &args, None, None, user.as_deref(), timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest exec task failed: {e}")))?
    }

    /// Write `data` to `path` in the guest, creating its directories.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; propagates the guest's refusal.
    pub async fn write_file_in_guest(
        &self,
        path: &str,
        data: Vec<u8>,
        timeout: Duration,
    ) -> Result<()> {
        self.write_file_in_guest_as(path, data, None, timeout).await
    }

    /// [`Self::write_file_in_guest`], the file and the directories made for
    /// it owned by `owner`: a user, or `ih2_guest_agent::TEMPLATE_USER` for
    /// the template's.
    ///
    /// # Errors
    ///
    /// As [`Self::write_file_in_guest`]; and an owner with no account.
    pub async fn write_file_in_guest_as(
        &self,
        path: &str,
        data: Vec<u8>,
        owner: Option<&str>,
        timeout: Duration,
    ) -> Result<()> {
        let target = self.file_channel()?;
        let path = path.to_string();
        let owner = owner.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            agent.write_file_as(&path, &data, owner.as_deref(), timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest file write task failed: {e}")))?
    }

    /// A connection to TCP `port` inside the guest, carried over vsock or Unix:
    /// a sandbox's web server reached from the host, with or without a network.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; nothing listening on `port`.
    pub async fn forward_port(
        &self,
        port: u16,
        timeout: Duration,
    ) -> Result<(crate::guest_agent::VsockStream, Vec<u8>)> {
        let target = self.file_channel()?;
        tokio::task::spawn_blocking(move || target.connect(timeout)?.forward(port, timeout))
            .await
            .map_err(|e| AgentError::Script(format!("guest forward task failed: {e}")))?
    }

    /// Run a program in the guest with its streams as raw bytes: see
    /// [`GuestAgent::exec_stream`]. `timeout` bounds starting it, not how
    /// long it runs.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; the program could not be started,
    /// or the guest could not be reached.
    pub async fn exec_stream(
        &self,
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        envs: std::collections::BTreeMap<String, String>,
        user: Option<String>,
        timeout: Duration,
    ) -> Result<(crate::guest_agent::VsockStream, Vec<u8>)> {
        let target = self.guest_channel("run a program in the guest")?;
        tokio::task::spawn_blocking(move || {
            target.connect(timeout)?.exec_stream(
                &program,
                &args,
                cwd.as_deref(),
                envs,
                user.as_deref(),
                timeout,
            )
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest exec task failed: {e}")))?
    }

    /// Give a guest that has no network device an interface: see
    /// [`GuestAgent::network`].
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; the guest could not make it.
    pub async fn guest_network(
        &self,
        config: ih2_guest_agent::NetworkConfig,
        timeout: Duration,
    ) -> Result<(crate::guest_agent::VsockStream, Vec<u8>)> {
        let target = self.guest_channel("give the guest a network")?;
        tokio::task::spawn_blocking(move || target.connect(timeout)?.network(config, timeout))
            .await
            .map_err(|e| AgentError::Script(format!("guest network task failed: {e}")))?
    }

    /// Mount a folder the host shares with this VM: see
    /// [`GuestAgent::mount_share`].
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; the guest could not mount it.
    pub async fn mount_share(
        &self,
        name: String,
        path: String,
        read_only: bool,
        timeout: Duration,
    ) -> Result<()> {
        let target = self.guest_channel("mount a shared folder")?;
        tokio::task::spawn_blocking(move || {
            target
                .connect(timeout)?
                .mount_share(&name, &path, read_only, timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest mount task failed: {e}")))?
    }

    /// The next connection a guest program makes to its TCP `port`, carried
    /// over vsock or Unix out to the host: see [`GuestAgent::listen`]. Returns
    /// once the guest listens, not when a program connects.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; the guest could not listen.
    pub async fn listen_port(
        &self,
        port: u16,
        timeout: Duration,
    ) -> Result<(crate::guest_agent::VsockStream, Vec<u8>)> {
        let target = self.file_channel()?;
        tokio::task::spawn_blocking(move || target.connect(timeout)?.listen(port, timeout))
            .await
            .map_err(|e| AgentError::Script(format!("guest listen task failed: {e}")))?
    }

    /// Open a framed UDP connection to a guest loopback port.
    ///
    /// # Errors
    /// Requires GuestExec, a nonzero port and successful guest socket setup.
    /// A successful setup does not establish that a UDP peer is listening.
    pub async fn forward_udp_port(
        &self,
        port: u16,
        timeout: Duration,
    ) -> Result<(crate::guest_agent::VsockStream, Vec<u8>)> {
        if port == 0 {
            return Err(AgentError::Script("UDP port must be nonzero".into()));
        }
        let target = self.file_channel()?;
        tokio::task::spawn_blocking(move || target.connect(timeout)?.forward_udp(port, timeout))
            .await
            .map_err(|e| AgentError::Script(format!("guest UDP forward task failed: {e}")))?
    }

    /// Open a framed IPv6 loopback UDP connection.
    ///
    /// # Errors
    /// Requires GuestExec, a nonzero port and guest IPv6 socket support.
    pub async fn forward_udp_port_ipv6(
        &self,
        port: u16,
        timeout: Duration,
    ) -> Result<(crate::guest_agent::VsockStream, Vec<u8>)> {
        if port == 0 {
            return Err(AgentError::Script("UDP port must be nonzero".into()));
        }
        let target = self.file_channel()?;
        tokio::task::spawn_blocking(move || {
            target.connect(timeout)?.forward_udp_ipv6(port, timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest IPv6 UDP forward task failed: {e}")))?
    }

    /// Have the guest mount a volume at `path`, served over a connection of
    /// its own: returned, with whatever already arrived on it, for a 9P
    /// server to run on.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; propagates the guest's refusal.
    pub async fn mount_volume_in_guest(
        &self,
        path: &str,
        timeout: Duration,
    ) -> Result<(Box<dyn crate::GuestChannel>, Vec<u8>)> {
        let target = self.file_channel()?;
        let path = path.to_string();
        tokio::task::spawn_blocking(move || target.connect(timeout)?.mount_volume(&path, timeout))
            .await
            .map_err(|e| AgentError::Script(format!("guest mount task failed: {e}")))?
    }

    /// What the guest is using, as it sees it.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; propagates the guest's refusal.
    pub async fn stats_in_guest(&self, timeout: Duration) -> Result<ih2_guest_agent::GuestStats> {
        let target = self.file_channel()?;
        tokio::task::spawn_blocking(move || target.connect(timeout)?.stats(timeout))
            .await
            .map_err(|e| AgentError::Script(format!("guest stats task failed: {e}")))?
    }

    /// Read `path` from the guest, up to `limit` bytes.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; propagates the guest's refusal.
    pub async fn read_file_in_guest(
        &self,
        path: &str,
        limit: u64,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let target = self.file_channel()?;
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            agent.read_file(&path, limit, timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest file read task failed: {e}")))?
    }

    /// Run one filesystem operation on a fresh agent connection.
    ///
    /// An agent from before these operations hangs up on the request, which
    /// the client reports as [`crate::is_unsupported_op`]; a guest that died
    /// does the same. So that error is believed only if a ping on a new
    /// connection is answered; otherwise it is the transport failure it is.
    async fn fs_op<T: Send + 'static>(
        &self,
        what: &'static str,
        timeout: Duration,
        run: impl FnOnce(&mut GuestAgent) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let target = self.file_channel()?;
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            match run(&mut agent) {
                Err(e) if crate::is_unsupported_op(&e) => {
                    drop(agent);
                    match target.connect(timeout).and_then(|mut a| a.ping(timeout)) {
                        Ok(_) => Err(e),
                        Err(_) => Err(AgentError::Script(format!(
                            "the connection to the guest agent closed during {what}"
                        ))),
                    }
                }
                other => other,
            }
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest {what} task failed: {e}")))?
    }

    /// List a directory in the guest: its entries, sorted by name and as
    /// `lstat` sees them, and whether the list was cut short at `limit`
    /// (0 is the agent's cap of `ih2_guest_agent::MAX_DIR_ENTRIES`).
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability; propagates the guest's refusal.
    /// [`crate::is_unsupported_op`] says the guest image's agent predates
    /// this, and the caller may fall back to a shell.
    pub async fn list_dir_in_guest(
        &self,
        path: &str,
        limit: u32,
        timeout: Duration,
    ) -> Result<(Vec<ih2_guest_agent::DirEntry>, bool)> {
        let path = path.to_string();
        self.fs_op("directory listing", timeout, move |a| {
            a.list_dir(&path, limit, timeout)
        })
        .await
    }

    /// `stat` a path in the guest (`lstat` unless `follow`).
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]; a missing path is the guest's refusal.
    pub async fn stat_in_guest(
        &self,
        path: &str,
        follow: bool,
        timeout: Duration,
    ) -> Result<ih2_guest_agent::DirEntry> {
        let path = path.to_string();
        self.fs_op("stat", timeout, move |a| a.stat(&path, follow, timeout))
            .await
    }

    /// Make a directory in the guest (`mkdir -p` with `parents`), owned by
    /// `owner` (as for [`Self::write_file_in_guest_as`]) with `mode`: both
    /// given to the directories made, not to ones already there.
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`].
    pub async fn make_dir_in_guest(
        &self,
        path: &str,
        parents: bool,
        owner: Option<&str>,
        mode: Option<u32>,
        timeout: Duration,
    ) -> Result<()> {
        let path = path.to_string();
        let owner = owner.map(str::to_string);
        self.fs_op("directory creation", timeout, move |a| {
            a.make_dir(&path, parents, owner.as_deref(), mode, timeout)
        })
        .await
    }

    /// Delete a path in the guest, never following a symlink; `/` is refused.
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]; a missing path is the guest's refusal
    /// unless `missing_ok`.
    pub async fn remove_in_guest(
        &self,
        path: &str,
        recursive: bool,
        missing_ok: bool,
        timeout: Duration,
    ) -> Result<()> {
        let path = path.to_string();
        self.fs_op("removal", timeout, move |a| {
            a.remove(&path, recursive, missing_ok, timeout)
        })
        .await
    }

    /// `chown` and/or `chmod` a path in the guest, optionally through its
    /// tree without following symlinks.
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`].
    pub async fn set_attr_in_guest(
        &self,
        path: &str,
        owner: Option<&str>,
        mode: Option<u32>,
        recursive: bool,
        timeout: Duration,
    ) -> Result<()> {
        let path = path.to_string();
        let owner = owner.map(str::to_string);
        self.fs_op("attribute change", timeout, move |a| {
            a.set_attr(&path, owner.as_deref(), mode, recursive, timeout)
        })
        .await
    }

    /// Read a symlink's target in the guest, without following it.
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]; a non-symlink or a non-UTF-8 target is
    /// the guest's refusal.
    pub async fn read_link_in_guest(&self, path: &str, timeout: Duration) -> Result<String> {
        let path = path.to_string();
        self.fs_op("link read", timeout, move |a| a.read_link(&path, timeout))
            .await
    }

    /// Create a symlink in the guest, verbatim and never following; the
    /// link is owned by `owner` (as for [`Self::write_file_in_guest_as`]).
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]; an existing path is the guest's refusal.
    pub async fn make_symlink_in_guest(
        &self,
        target: &str,
        path: &str,
        owner: Option<&str>,
        timeout: Duration,
    ) -> Result<()> {
        let (target, path) = (target.to_string(), path.to_string());
        let owner = owner.map(str::to_string);
        self.fs_op("symlink creation", timeout, move |a| {
            a.make_symlink(&target, &path, owner.as_deref(), timeout)
        })
        .await
    }

    /// Send a named signal to any pid in the guest (unlike
    /// [`Self::signal_in_guest`], which reaches only a started program and
    /// takes a raw number). `Ok(false)` means the process was already gone.
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]; pid 0, 1 and the agent's own are the
    /// guest's refusal.
    pub async fn signal_process_in_guest(
        &self,
        pid: u32,
        signal: ih2_guest_agent::SignalName,
        timeout: Duration,
    ) -> Result<bool> {
        self.fs_op("signal", timeout, move |a| {
            a.signal_process(pid, signal, timeout)
        })
        .await
    }

    /// Replace the syscall shields the guest's agent applies to the programs
    /// it starts; see [`ih2_guest_agent::Operation::SetSyscallShields`].
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]; [`crate::is_syscall_shields_unavailable`]
    /// when the guest cannot trap calls.
    pub async fn set_syscall_shields_in_guest(
        &self,
        rules: Vec<ih2_guest_agent::GuestSyscallRule>,
        timeout: Duration,
    ) -> Result<()> {
        self.fs_op("set_syscall_shields", timeout, move |a| {
            a.set_syscall_shields(rules, timeout)
        })
        .await
    }

    /// Take the guest agent's recorded syscall-shield matches; see
    /// [`ih2_guest_agent::Operation::SyscallShieldHits`].
    ///
    /// # Errors
    ///
    /// As [`Self::set_syscall_shields_in_guest`].
    pub async fn syscall_shield_hits_in_guest(
        &self,
        timeout: Duration,
    ) -> Result<(Vec<ih2_guest_agent::GuestHit>, u64)> {
        self.fs_op("syscall_shield_hits", timeout, move |a| {
            a.syscall_shield_hits(timeout)
        })
        .await
    }

    /// Replace the hook shields the guest's agent applies to the whole
    /// guest; see [`ih2_guest_agent::Operation::SetHookShields`].
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]; [`crate::is_hook_shields_unavailable`]
    /// when the guest cannot load hook programs.
    pub async fn set_hook_shields_in_guest(
        &self,
        rules: Vec<ih2_guest_agent::GuestHookRule>,
        timeout: Duration,
    ) -> Result<()> {
        self.fs_op("set_hook_shields", timeout, move |a| {
            a.set_hook_shields(rules, timeout)
        })
        .await
    }

    /// Take the guest agent's counted hook-shield matches; see
    /// [`ih2_guest_agent::Operation::HookShieldHits`].
    ///
    /// # Errors
    ///
    /// As [`Self::set_hook_shields_in_guest`].
    pub async fn hook_shield_hits_in_guest(
        &self,
        timeout: Duration,
    ) -> Result<(Vec<ih2_guest_agent::GuestHookHit>, u64)> {
        self.fs_op("hook_shield_hits", timeout, move |a| {
            a.hook_shield_hits(timeout)
        })
        .await
    }

    /// Mount a block device in the guest with no shell; see
    /// [`ih2_guest_agent::Operation::MountBlock`]. `Ok(false)` means
    /// `expect_sectors` was set and the device never reported that size.
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]; a refused device or target, or the
    /// kernel's reason for failing the mount, is the guest's refusal.
    pub async fn mount_block_in_guest(
        &self,
        device: &str,
        target: &str,
        expect_sectors: Option<u64>,
        drop_caches: bool,
        timeout: Duration,
    ) -> Result<bool> {
        let (device, target) = (device.to_string(), target.to_string());
        self.fs_op("block mount", timeout, move |a| {
            a.mount_block(&device, &target, expect_sectors, drop_caches, timeout)
        })
        .await
    }

    /// Run filesystem operations in order on one agent connection; see
    /// [`GuestAgent::batch`]. One result per operation, in order; a failing
    /// operation is its own [`ih2_guest_agent::OpResult::Failed`] and the
    /// rest still ran.
    ///
    /// # Errors
    ///
    /// As [`Self::list_dir_in_guest`]: [`crate::is_unsupported_op`] says the
    /// agent predates batching and the caller falls back to one operation
    /// per connection.
    pub async fn batch_in_guest(
        &self,
        ops: Vec<ih2_guest_agent::Operation>,
        timeout: Duration,
    ) -> Result<Vec<ih2_guest_agent::OpResult>> {
        self.fs_op("batch", timeout, move |a| a.batch(ops, timeout))
            .await
    }

    /// The guest channel, for moving files: gated as running a command is,
    /// since writing any file is as much power over the guest.
    fn file_channel(&self) -> Result<ChannelTarget> {
        if !self.capabilities.has(Capability::GuestExec) {
            return Err(AgentError::PermissionDenied(
                "moving files in the guest requires the GuestExec capability".to_string(),
            ));
        }
        match &self.backend {
            GuestBackend::Vm(vm) => vm.vsock().map(ChannelTarget::Vsock).ok_or_else(|| {
                AgentError::Script(
                    "this VM has no guest channel: call attach_guest_channel() before the guest boots"
                        .to_string(),
                )
            }),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => Ok(proc.channel()),
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => Ok(hcs.channel()),
        }
    }

    /// Start a program in the guest and leave it running.
    ///
    /// Returns the guest pid. Unlike [`Self::exec_in_guest`], the program is
    /// still running when this returns -- which is what everything below
    /// needs, and what a one-shot exec cannot give: `Connect`, `SendInput`,
    /// `SendSignal` and the rest all require a process to still be there.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability. Propagates the guest agent's
    /// reason for not starting the program.
    pub async fn start_in_guest(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        envs: &BTreeMap<String, String>,
        pty: Option<PtySize>,
        timeout: Duration,
    ) -> Result<u32> {
        self.start_in_guest_as(program, args, cwd, envs, pty, None, timeout)
            .await
    }

    /// [`Self::start_in_guest`], as `user`: `None` is the template's user --
    /// a Dockerfile's last `USER` -- or root for a template that names none.
    ///
    /// # Errors
    ///
    /// As [`Self::start_in_guest`]; and a user the guest has no account for.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_in_guest_as(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        envs: &BTreeMap<String, String>,
        pty: Option<PtySize>,
        user: Option<&str>,
        timeout: Duration,
    ) -> Result<u32> {
        let target = self.guest_channel("start a program in the guest")?;
        let program = program.to_string();
        let args = args.to_vec();
        let cwd = cwd.map(str::to_string);
        let envs = envs.clone();
        let user = user.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            agent.start_as(
                &program,
                &args,
                cwd.as_deref(),
                &envs,
                pty,
                user.as_deref(),
                timeout,
            )
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest start task failed: {e}")))?
    }

    /// Collect what a started program has printed since the last poll.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability. Fails if the guest does not know
    /// that pid.
    pub async fn poll_in_guest(&self, pid: u32, timeout: Duration) -> Result<GuestOutput> {
        let target = self.guest_channel("poll a program in the guest")?;
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            agent.poll(pid, timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest poll task failed: {e}")))?
    }

    /// Write to a started program's standard input.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability. Fails if the guest does not know
    /// that pid, or its stdin is already closed.
    pub async fn write_stdin_in_guest(
        &self,
        pid: u32,
        data: &str,
        close: bool,
        timeout: Duration,
    ) -> Result<()> {
        let target = self.guest_channel("write to a program in the guest")?;
        let data = data.to_string();
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            agent.write_stdin(pid, &data, close, timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest write task failed: {e}")))?
    }

    /// Tell a program's terminal it is a different size.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability. Fails if the guest does not know
    /// that pid, or if the program was started with pipes and so has no
    /// terminal to resize.
    pub async fn resize_pty_in_guest(
        &self,
        pid: u32,
        size: PtySize,
        timeout: Duration,
    ) -> Result<()> {
        let target = self.guest_channel("resize a terminal in the guest")?;
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            agent.resize_pty(pid, size, timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest resize task failed: {e}")))?
    }

    /// After [`Self::launch_from_snapshot`]: set the guest's clock and reseed
    /// its random number generator from the host, so this guest does not
    /// share the RNG state of every other guest restored from the same
    /// snapshot.
    ///
    /// Against a guest agent too old to reseed, the clock is still set (with
    /// `date`), and the error that comes back says the reseed did not happen
    /// -- a caller should treat such a guest as sharing its randomness with
    /// its siblings, not carry on as though it did not.
    ///
    /// # Errors
    ///
    /// The agent could not be reached, or could not reseed.
    pub async fn after_restore(&self, timeout: Duration) -> Result<()> {
        let target = self.guest_channel("resynchronise a restored guest")?;
        let mut entropy = rand::random::<[u8; 32]>().to_vec();
        entropy.extend_from_slice(&rand::random::<[u8; 32]>());
        let vm_name = self.guest_name();
        let queued_at = std::time::Instant::now();
        let reseeded = tokio::task::spawn_blocking(move || {
            let started_at = std::time::Instant::now();
            let mut agent = match target.connect(timeout) {
                Ok(agent) => agent,
                Err(error) => {
                    tracing::debug!(vm = %vm_name,
                        blocking_queue_ms = (started_at - queued_at).as_secs_f64() * 1000.0,
                        connect_ms = started_at.elapsed().as_secs_f64() * 1000.0,
                        succeeded = false, phase = "connect",
                        "restored guest readiness stages");
                    return Err(error);
                }
            };
            let connected_at = std::time::Instant::now();
            let result = agent.restored_now(entropy, timeout);
            tracing::debug!(vm = %vm_name,
                blocking_queue_ms = (started_at - queued_at).as_secs_f64() * 1000.0,
                connect_ms = (connected_at - started_at).as_secs_f64() * 1000.0,
                restored_ms = connected_at.elapsed().as_secs_f64() * 1000.0,
                succeeded = result.is_ok(), phase = "restored",
                "restored guest readiness stages");
            result
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest restore task failed: {e}")))?;
        if let Err(e) = reseeded {
            // An older agent: the clock at least can still be set.
            self.set_guest_clock(timeout).await?;
            return Err(AgentError::Script(format!(
                "the guest's clock is set, but its RNG was not reseeded ({e}); it shares \
                 random state with every guest restored from the same snapshot"
            )));
        }
        Ok(())
    }

    /// Send a signal to a started program.
    ///
    /// # Errors
    ///
    /// Requires the `GuestExec` capability. Fails if the guest does not know
    /// that pid -- which includes every pid the agent did not start, so this
    /// cannot be used to signal arbitrary processes in the guest.
    pub async fn signal_in_guest(&self, pid: u32, signal: i32, timeout: Duration) -> Result<()> {
        let target = self.guest_channel("signal a program in the guest")?;
        tokio::task::spawn_blocking(move || {
            let mut agent = target.connect(timeout)?;
            agent.signal(pid, signal, timeout)
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest signal task failed: {e}")))?
    }

    /// The channel to talk to the guest agent over, with the capability
    /// checked.
    fn guest_channel(&self, what: &str) -> Result<ChannelTarget> {
        if !self.capabilities.has(Capability::GuestExec) {
            return Err(AgentError::PermissionDenied(format!(
                "to {what} requires the GuestExec capability"
            )));
        }
        match &self.backend {
            GuestBackend::Vm(vm) => vm.vsock().map(ChannelTarget::Vsock).ok_or_else(|| {
                AgentError::Script(format!(
                    "this VM has no guest channel, so it cannot {what}: call \
                     attach_guest_channel() before the guest boots"
                ))
            }),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => Ok(proc.channel()),
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => Ok(hcs.channel()),
        }
    }

    fn guest_name(&self) -> String {
        match &self.backend {
            GuestBackend::Vm(vm) => vm.config().name.clone(),
            #[cfg(windows)]
            GuestBackend::Hcs(hcs) => hcs.name.clone(),
            #[cfg(target_os = "linux")]
            GuestBackend::Process(proc) => proc.socket.display().to_string(),
        }
    }

    /// Ask the guest agent to identify itself, returning its version.
    ///
    /// The cheapest honest answer to "is this VM ready to be given work": a
    /// running guest with no agent in it looks exactly like a running guest
    /// with one, until something asks.
    pub async fn ping_guest(&self, timeout: Duration) -> Result<String> {
        let target = self.guest_channel("talk to the guest agent")?;
        let vm_name = self.guest_name();
        let queued_at = std::time::Instant::now();
        tokio::task::spawn_blocking(move || {
            let started_at = std::time::Instant::now();
            let mut agent = match target.connect(timeout) {
                Ok(agent) => agent,
                Err(error) => {
                    tracing::debug!(target: "ih2_agent::cold_readiness", vm = %vm_name,
                        blocking_queue_ms = (started_at - queued_at).as_secs_f64() * 1000.0,
                        connect_ms = started_at.elapsed().as_secs_f64() * 1000.0,
                        succeeded = false, phase = "connect",
                        "cold guest readiness stages");
                    return Err(error);
                }
            };
            let connected_at = std::time::Instant::now();
            let result = agent.ping(timeout);
            tracing::debug!(target: "ih2_agent::cold_readiness", vm = %vm_name,
                blocking_queue_ms = (started_at - queued_at).as_secs_f64() * 1000.0,
                connect_ms = (connected_at - started_at).as_secs_f64() * 1000.0,
                ping_ms = connected_at.elapsed().as_secs_f64() * 1000.0,
                succeeded = result.is_ok(), phase = "ping",
                "cold guest readiness stages");
            result
        })
        .await
        .map_err(|e| AgentError::Script(format!("guest ping task failed: {e}")))?
    }

    /// Get the underlying VM.
    ///
    /// # Panics
    ///
    /// Panics if called on a process sandbox ([`Self::is_process`]); use
    /// [`Self::try_vm`] when a guest may be either backend.
    pub fn vm(&self) -> Arc<VM> {
        self.try_vm()
            .expect("AgentVM::vm() called on a process sandbox; use try_vm()")
    }
}

/// VM metrics for AI agent monitoring
#[derive(Debug, Clone, serde::Serialize)]
pub struct VMMetrics {
    pub state: VMState,
    pub vcpu_count: u32,
    pub memory_size: u64,
    pub uptime_seconds: u64,
    /// CPU usage as percentage (0-100) across all vCPUs
    pub cpu_usage_percent: Option<f64>,
    /// Memory used in bytes (requires guest OS support via virtio-balloon)
    pub memory_used_bytes: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an AgentVM with `capabilities`, skipping when this host has no
    /// hypervisor backend.
    async fn agent_vm(capabilities: CapabilitySet) -> Option<AgentVM> {
        match AgentVM::builder()
            .name("guest-exec-vm")
            .cpu_cores(1)
            .memory_gb(1)
            .capabilities(capabilities)
            .build()
            .await
        {
            Ok(vm) => Some(vm),
            Err(e) => {
                eprintln!("skipping: no hypervisor backend available ({e})");
                None
            }
        }
    }

    #[tokio::test]
    async fn running_a_command_in_the_guest_requires_the_guest_exec_capability() {
        // The default set is VmRead + Metrics. Reading a VM and running
        // arbitrary programs inside it are not the same power, and a set that
        // conflated them would grant the second to every caller of the first.
        let Some(vm) = agent_vm(CapabilitySet::default()).await else {
            return;
        };

        let err = vm
            .exec_in_guest("uname", &[], Duration::from_secs(1))
            .await
            .expect_err("the default set must not run commands in the guest");
        assert!(matches!(err, AgentError::PermissionDenied(_)), "got: {err}");
    }

    #[tokio::test]
    async fn a_vm_with_no_guest_channel_says_so_rather_than_timing_out() {
        let Some(vm) = agent_vm(CapabilitySet::all()).await else {
            return;
        };

        // "No device was ever attached" and "the guest never answered" send an
        // operator to entirely different places. Reporting the first as a
        // timeout would have them looking inside a guest for a device the host
        // never gave it.
        assert!(vm.guest_kernel_args().is_none());
        let err = vm
            .exec_in_guest("uname", &[], Duration::from_millis(50))
            .await
            .expect_err("no channel is not a slow guest");
        assert!(err.to_string().contains("no guest channel"), "got: {err}");
        assert!(!matches!(err, AgentError::Timeout(_)));
    }

    #[tokio::test]
    async fn attaching_a_channel_gives_the_guest_something_to_be_told_about() {
        let Some(vm) = agent_vm(CapabilitySet::all()).await else {
            return;
        };

        vm.attach_guest_channel(3).await.expect("attach");

        // virtio-mmio has no enumeration, so these arguments are the whole of
        // how a guest learns the channel exists.
        let args = vm.guest_kernel_args().expect("kernel args");
        assert!(args.starts_with("virtio_mmio.device="), "got: {args}");
    }

    #[tokio::test]
    async fn a_channel_with_nothing_listening_times_out_and_says_why() {
        let Some(vm) = agent_vm(CapabilitySet::all()).await else {
            return;
        };
        vm.attach_guest_channel(3).await.expect("attach");

        // The device is attached but no guest is running, so nothing services
        // the queues. This is the case that must not hang.
        let err = vm
            .exec_in_guest("uname", &[], Duration::from_millis(200))
            .await
            .expect_err("an unanswered channel is a timeout");
        assert!(matches!(err, AgentError::Timeout(_)), "got: {err}");
        assert!(
            err.to_string().contains("ih2-guest-agentd"),
            "the message should name what might be missing: {err}"
        );
    }

    #[tokio::test]
    async fn test_agent_vm_builder() {
        // Skip when no hypervisor backend is available (e.g. CI / WSL2 without
        // /dev/kvm access); AgentVM::build constructs a real VM underneath.
        let built = AgentVM::builder()
            .name("test-vm")
            .cpu_cores(2)
            .memory_gb(4)
            .enable_gpu(false)
            .build()
            .await;
        let Ok(vm) = built else {
            eprintln!("skipping: no hypervisor backend available");
            return;
        };

        assert_eq!(vm.state(), VMState::Created);
    }

    #[tokio::test]
    async fn cpu_usage_is_none_until_a_vcpu_has_executed() {
        // A VM started without a boot source reaches Running but never
        // enters the run loop. 0% there would read as an idle guest; there
        // is no guest.
        let Ok(vm) = AgentVM::builder().name("never-ran").build().await else {
            eprintln!("skipping: no hypervisor backend available");
            return;
        };

        assert_eq!(vm.cpu_usage_percent().await, None, "before start");

        vm.start().await.unwrap();
        assert_eq!(
            vm.cpu_usage_percent().await,
            None,
            "started but never executed is not the same as idle"
        );

        let metrics = vm.get_metrics().await.unwrap();
        assert_eq!(metrics.cpu_usage_percent, None);
        vm.stop().await.unwrap();
    }

    #[tokio::test]
    async fn the_stricter_of_the_two_script_bounds_wins() {
        // Neither setting had a builder method before, so both were pinned at
        // their defaults and `SandboxConfig` bounded nothing.
        let tight_sandbox = SandboxConfig {
            max_cpu_time: 5,
            ..Default::default()
        };
        let Ok(vm) = AgentVM::builder()
            .name("bounded")
            .script_timeout(Duration::from_secs(600))
            .sandbox(tight_sandbox)
            .build()
            .await
        else {
            eprintln!("skipping: no hypervisor backend available");
            return;
        };

        assert_eq!(vm.effective_script_timeout(), Duration::from_secs(5));

        // ...and the same in the other direction.
        let Ok(vm) = AgentVM::builder()
            .name("bounded-other-way")
            .script_timeout(Duration::from_secs(2))
            .build()
            .await
        else {
            return;
        };
        assert_eq!(vm.effective_script_timeout(), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn a_vm_built_without_vm_read_refuses_scripts() {
        // The capability gate is only meaningful if a caller can actually
        // install a set that lacks `VmRead`.
        let Ok(vm) = AgentVM::builder()
            .name("uncapable")
            .capabilities(CapabilitySet::new())
            .build()
            .await
        else {
            eprintln!("skipping: no hypervisor backend available");
            return;
        };

        let err = vm
            .execute_agent_script("vcpu_count")
            .await
            .expect_err("must refuse");
        assert!(err.to_string().contains("VmRead"), "got: {err}");
    }

    #[tokio::test]
    async fn test_agent_vm_lifecycle() {
        let Ok(vm) = AgentVM::builder().name("lifecycle-test").build().await else {
            eprintln!("skipping: no hypervisor backend available");
            return;
        };

        vm.start().await.unwrap();
        assert_eq!(vm.state(), VMState::Running);

        vm.stop().await.unwrap();
        assert_eq!(vm.state(), VMState::Stopped);
    }

    #[tokio::test]
    async fn console_output_is_none_until_a_console_is_attached() {
        let Ok(vm) = AgentVM::builder().name("no-console").build().await else {
            eprintln!("skipping: no hypervisor backend available");
            return;
        };

        // Not `Some("")`: an agent debugging a silent boot has to be able to
        // tell a quiet guest from a VM with nowhere to print.
        assert_eq!(vm.console_output().await, None);
    }

    #[tokio::test]
    async fn console_output_returns_what_the_guest_wrote() {
        use ih2_core::{Device, SerialDevice};
        use tokio::sync::RwLock as AsyncRwLock;

        let Ok(vm) = AgentVM::builder().name("with-console").build().await else {
            eprintln!("skipping: no hypervisor backend available");
            return;
        };

        let device = Arc::new(AsyncRwLock::new(SerialDevice::new(
            "COM1".to_string(),
            0x3F8,
        )));
        {
            let mut guard = device.write().await;
            for byte in b"hello" {
                guard.write(0, &[*byte]).await.unwrap();
            }
        }
        vm.vm()
            .devices()
            .register_device("COM1", device)
            .await
            .unwrap();

        assert_eq!(vm.console_output().await.as_deref(), Some("hello"));
        assert_eq!(
            vm.console_output().await.as_deref(),
            Some("hello"),
            "reading must not drain"
        );
    }
}
