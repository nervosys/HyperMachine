//! A wasm machine: a Linux kernel compiled to WebAssembly, run in a host
//! process by IronUnkernel's `iu`, with the guest agent inside it, reached
//! over vsock through a Unix socket. No KVM, no root.
//!
//! The guest is unkernel's Linux (`unkernel.wasm`), run unmodified: its own
//! busybox, its own `/init`. This host appends one cpio archive to the
//! kernel's bundled initrd, holding the agent and a short init of ours that
//! starts the agent and then runs the guest's `/init`; nothing of the
//! guest's is replaced. `iu` gives the guest a vsock device whose host side
//! is a Unix socket, by Firecracker's convention (`CONNECT <port>`), and the
//! agent listens on [`ih2_guest_agent::GUEST_AGENT_PORT`] there as in a
//! microVM.
//!
//! # The boundary
//!
//! Software isolation. The guest's kernel and programs run as WebAssembly
//! that Wasmtime's Cranelift compiles, in the `iu` process, so Wasmtime's
//! validator and compiler are in the trusted base: weaker than a hardware
//! VM, which has the CPU's own isolation under it. Unlike a namespace
//! sandbox ([`crate::process_guest`]), the workload's system calls never
//! reach the host's kernel: they reach the guest's, inside the wasm
//! machine, and only `iu`'s own host calls reach the host. The `iu`
//! process runs as the server's user, with that user's reach.
//!
//! # What it cannot do yet
//!
//! One vCPU; the guest's root is its initrd, in memory, and is lost when it
//! stops unless its memory is saved first (optional writable block disks can
//! be attached with `--disk`, as `/dev/wda`). Multi-vCPU and rootfs disks are
//! milestones of IronUnkernel's.
//!
//! # Saving and restoring
//!
//! Every machine has a control socket (`iu --control`).
//! [`WasmGuest::save_and_stop`] asks `iu` to write the guest's memory to an
//! image and end. [`WasmGuestConfig::restore`] starts a machine from that
//! image instead of booting it: the same guest, its files and processes as
//! they were, its memory mapped copy-on-write from the image. The guest's
//! connections end at a save, its listeners survive, and its wall clock is
//! as it was saved until someone sets it.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::guest_agent::GuestAgent;
use crate::wasm_jail::{spawn_confined, WasmConfinement, WasmJail};
use crate::{AgentError, Result};

/// Where the agent is in the guest.
pub const AGENT_INSIDE: &str = "/ih2/agentd";
/// Our init in the guest: starts the agent, then runs the guest's `/init`.
pub const INIT_INSIDE: &str = "/ih2/init";
/// The vsock device's Unix socket's name in the run directory.
pub const SOCKET_NAME: &str = "vsock.sock";
/// The archive of the agent and our init, in the run directory.
pub const ARCHIVE_NAME: &str = "agent.cpio";
/// `iu`'s control socket's name in the run directory.
pub const CONTROL_NAME: &str = "control.sock";
/// The guest's kernel command line: unkernel's console, and our init.
pub const CMDLINE: &str = "console=hvc0 rdinit=/ih2/init";

/// The most of the machine's console kept, for when it fails to start.
const LOG_BYTES: usize = 64 * 1024;
/// How long `iu` is given to answer a save: it gives the guest 30 s to
/// park, then writes the image.
const SAVE_WITHIN: Duration = Duration::from_secs(45);
/// How long `iu` is given to end once it has saved.
const END_WITHIN: Duration = Duration::from_secs(10);

/// Our init. The agent waits for `/proc`, which the guest's `/init` mounts,
/// so the guest's init runs exactly as it would without us. Written for
/// unkernel's base, which has `/bin/busybox` and `/init`.
const INIT: &str = "#!/bin/busybox sh
# IronHypervisor: the guest agent, once the guest's init has mounted /proc.
(
\twhile [ ! -e /proc/self/stat ]; do /bin/busybox sleep 0.05; done
\texec /ih2/agentd
) < /dev/null > /dev/console 2>&1 &
exec /init \"$@\"
";

/// How to start a [`WasmGuest`].
#[derive(Debug, Clone)]
pub struct WasmGuestConfig {
    /// IronUnkernel's `iu` on the host.
    pub iu: PathBuf,
    /// The guest kernel: an unkernel `.wasm` with its initrd bundled.
    pub kernel: PathBuf,
    /// `ih2-guest-agentd` built static for aarch64 Linux, the guest's
    /// architecture.
    pub agent: PathBuf,
    /// A host directory for the vsock socket and the agent's archive, made
    /// if missing, owner-only. The socket's path must fit a Unix socket
    /// address.
    pub run_dir: PathBuf,
    /// Guest memory in MiB.
    pub memory_mib: u32,
    /// Where `iu` keeps compiled kernels (`IU_CACHE`); none, its default.
    /// One compile serves every machine of a kernel: 26 ms to a ready
    /// machine instead of 2.4 s.
    pub cache_dir: Option<PathBuf>,
    /// A Unix socket something already listens on, for the guest's network
    /// link (`iu --net`): its `eth0`'s Ethernet frames in QEMU's stream
    /// framing, ordinarily to a sandbox gateway
    /// (`ih2_net::stream_link::carry`). None, no network device.
    pub net: Option<PathBuf>,
    /// An image [`WasmGuest::save_and_stop`] wrote, of a machine of this
    /// kernel with the same devices (a network device or none, and disks of
    /// the same sizes): the machine starts from it instead of booting, at the
    /// memory it was saved with ([`Self::memory_mib`] is not used).
    pub restore: Option<PathBuf>,
    /// Files the guest has as writable disks (`iu --disk`), `/dev/wda`
    /// first. With [`Self::restore`], each must be the disk as it was when
    /// the image was written: the same file, untouched since a
    /// [`WasmGuest::save_and_stop`], or the copy [`save`] made beside the
    /// image ([`disk_copy`]).
    pub disks: Vec<PathBuf>,
    /// Prebuilt `newc` cpio archive appended to the guest's initrd on cold
    /// boot (for example, an OCI rootfs archive holding `/ih2/oci-init` and
    /// `/ih2/root/...`). When set, [`WasmGuest::start`] passes it directly to
    /// `iu --initrd-append` instead of synthesizing [`agent_archive`].
    pub initrd_extra: Option<PathBuf>,
    /// Optional kernel command line override on cold boot (defaults to
    /// [`CMDLINE`]).
    pub cmdline: Option<String>,
    /// When `true`, Landlock exposes [`Self::cache_dir`] read-only to `iu`
    /// (`READ_FILE | READ_DIR` only) so an escaped guest cannot poison shared
    /// `.cwasm` artifacts for sibling sandboxes. Callers setting this should
    /// precompile the kernel into `cache_dir` first.
    pub cache_read_only: bool,
    /// Host-process confinement mode for `iu` (Landlock + process hardening).
    pub confinement: WasmConfinement,
}

/// Where [`save`] with `copy_disks` puts the copy of disk `index`: beside
/// `image`, `IMAGE.wda` for the first, as `iu` names it.
pub fn disk_copy(image: &Path, index: usize) -> PathBuf {
    let letter = char::from(b'a' + u8::try_from(index.min(25)).unwrap_or(25));
    let mut name = image.as_os_str().to_owned();
    name.push(format!(".wd{letter}"));
    PathBuf::from(name)
}

impl WasmGuestConfig {
    /// A machine of `kernel` run by `iu`, with `agent` in it and its socket
    /// in `run_dir`; 256 MiB, `iu`'s default cache.
    pub fn new(
        iu: impl Into<PathBuf>,
        kernel: impl Into<PathBuf>,
        agent: impl Into<PathBuf>,
        run_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            iu: iu.into(),
            kernel: kernel.into(),
            agent: agent.into(),
            run_dir: run_dir.into(),
            memory_mib: 256,
            cache_dir: None,
            net: None,
            restore: None,
            disks: Vec::new(),
            initrd_extra: None,
            cmdline: None,
            cache_read_only: false,
            confinement: WasmConfinement::Auto,
        }
    }
}

/// Shared handle to a wasm machine's `iu` child process and its standby state.
///
/// Kept behind an `Arc` so host-side channels (vsock connections, inbound
/// network frames) can wake a `SIGSTOP`ped machine before sending traffic
/// without locking [`WasmGuest`] and without racing child reaping (PID reuse).
pub(crate) struct WasmStandby {
    child: Mutex<Child>,
    stopped: AtomicBool,
    standby: AtomicBool,
    wakes: AtomicU64,
    last_wake_ns: AtomicU64,
}

impl WasmStandby {
    fn new(child: Child) -> Self {
        Self {
            child: Mutex::new(child),
            stopped: AtomicBool::new(false),
            standby: AtomicBool::new(false),
            wakes: AtomicU64::new(0),
            last_wake_ns: AtomicU64::new(0),
        }
    }

    fn exit_status(&self) -> Option<std::process::ExitStatus> {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        child.try_wait().ok().flatten()
    }

    /// Stop `iu` with `SIGSTOP` while keeping its memory resident and sockets
    /// open; the next traffic wakes it with [`Self::wake`].
    pub(crate) fn standby(&self) -> Result<()> {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopped.load(Ordering::SeqCst) || child.try_wait().ok().flatten().is_some() {
            return Err(AgentError::Script(
                "the wasm machine is not running".to_string(),
            ));
        }
        if self.standby.load(Ordering::SeqCst) {
            return Ok(());
        }
        let pid = i32::try_from(child.id())
            .map_err(|_| AgentError::Script("iu pid out of range".to_string()))?;
        // SAFETY: `pid` is our direct child, verified not yet reaped while we
        // hold `self.child`, so the kernel cannot have recycled this PID.
        let rc = unsafe { libc::kill(pid, libc::SIGSTOP) };
        if rc != 0 {
            return Err(AgentError::Script(format!(
                "stopping wasm machine (pid {pid}): {}",
                std::io::Error::last_os_error()
            )));
        }
        self.standby.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Whether the machine is stopped in standby.
    pub(crate) fn in_standby(&self) -> bool {
        self.standby.load(Ordering::SeqCst)
    }

    /// Resume a `SIGSTOP`ped `iu` process with `SIGCONT`. Returns whether it
    /// was in standby. Costs one atomic load when already running.
    pub(crate) fn wake(&self) -> Result<bool> {
        if !self.standby.load(Ordering::Acquire) {
            return Ok(false);
        }
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if !self.standby.swap(false, Ordering::SeqCst) {
            return Ok(false);
        }
        if self.stopped.load(Ordering::SeqCst) || child.try_wait().ok().flatten().is_some() {
            return Ok(false);
        }
        let started = Instant::now();
        let pid = i32::try_from(child.id())
            .map_err(|_| AgentError::Script("iu pid out of range".to_string()))?;
        // SAFETY: `pid` is our direct child, verified not yet reaped while we
        // hold `self.child`, so the kernel cannot have recycled this PID.
        let rc = unsafe { libc::kill(pid, libc::SIGCONT) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(false);
            }
            self.standby.store(true, Ordering::SeqCst);
            return Err(AgentError::Script(format!(
                "waking wasm machine (pid {pid}): {err}"
            )));
        }
        let took = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.last_wake_ns.store(took, Ordering::Relaxed);
        self.wakes.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// How many times traffic has woken this machine from standby, and how long
    /// the last wake took.
    pub(crate) fn standby_wakes(&self) -> (u64, Duration) {
        (
            self.wakes.load(Ordering::Relaxed),
            Duration::from_nanos(self.last_wake_ns.load(Ordering::Relaxed)),
        )
    }

    fn end(&self) -> std::result::Result<std::process::ExitStatus, String> {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        self.stopped.store(true, Ordering::SeqCst);
        self.standby.store(false, Ordering::SeqCst);
        // Our own child, by its handle: never anything found by name. SIGKILL
        // ends even a SIGSTOPped process immediately.
        let _ = child.kill();
        child.wait().map_err(|e| format!("waiting for iu: {e}"))
    }
}

/// Spawn `command` from the dedicated process-lifetime spawner thread with
/// `PR_SET_PDEATHSIG(SIGKILL)` and process hardening (`no_new_privs`,
/// `dumpable=0`, `RLIMIT_CORE=0`). For full Landlock filesystem/network/scope
/// confinement, call [`crate::wasm_jail::spawn_confined`] with a [`WasmJail`].
pub fn spawn_tied_to_parent(command: Command) -> std::io::Result<Child> {
    spawn_confined(command, None, WasmConfinement::Auto)
}

/// A running wasm machine. Stopped when dropped.
pub struct WasmGuest {
    process: Arc<WasmStandby>,
    /// Held open for the machine's console input (`iu`'s stdin). Kept open
    /// when unused because at EOF a guest's console shell would exit and init
    /// would respawn it in a loop; written to by [`Self::write_console`].
    console: Mutex<Option<ChildStdin>>,
    run_dir: PathBuf,
    socket: PathBuf,
    control: PathBuf,
    archive: PathBuf,
    log: Arc<Mutex<VecDeque<u8>>>,
}

impl std::fmt::Debug for WasmGuest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmGuest")
            .field("socket", &self.socket)
            .field("running", &self.running())
            .finish()
    }
}

impl WasmGuest {
    /// Start the machine. Returns once `iu` is started, not once the agent
    /// listens: see [`Self::wait_ready`].
    ///
    /// # Errors
    ///
    /// [`AgentError::Script`] when a file is missing, the run directory
    /// cannot be made, or `iu` cannot be started.
    pub fn start(config: &WasmGuestConfig) -> Result<Self> {
        for (what, path) in [
            ("iu", &config.iu),
            ("the guest kernel", &config.kernel),
            ("the guest agent", &config.agent),
        ]
        .into_iter()
        .chain(config.restore.as_ref().map(|image| ("the image", image)))
        .chain(
            config
                .restore
                .is_none()
                .then_some(config.initrd_extra.as_ref())
                .flatten()
                .map(|extra| ("the rootfs archive", extra)),
        ) {
            if !path.is_file() {
                return Err(AgentError::Script(format!(
                    "{what} {} does not exist or is not a file",
                    path.display()
                )));
            }
        }
        let agent = if config.restore.is_none() && config.initrd_extra.is_none() {
            Some(std::fs::read(&config.agent).map_err(|e| {
                AgentError::Script(format!("reading the agent {}: {e}", config.agent.display()))
            })?)
        } else {
            None
        };

        make_private_dir(&config.run_dir)?;
        let socket = config.run_dir.join(SOCKET_NAME);
        let control = config.run_dir.join(CONTROL_NAME);
        // sun_path is 108 bytes with its NUL.
        for path in [&socket, &control].into_iter().chain(&config.net) {
            if path.as_os_str().len() >= 108 {
                return Err(AgentError::Script(format!(
                    "the machine's socket {} is too long for a Unix socket address; use a \
                     shorter run directory",
                    path.display()
                )));
            }
        }
        let archive = config.run_dir.join(ARCHIVE_NAME);

        let mut command = Command::new(&config.iu);
        // Strip inherited daemon environment variables (such as cluster tokens
        // or cloud credentials) so `iu` only sees `IU_CACHE`.
        command
            .env_clear()
            .arg("run")
            .arg(&config.kernel)
            .arg("--vsock")
            .arg(&socket)
            .arg("--control")
            .arg(&control)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match &config.restore {
            // The agent and our init are in the image already, and so is the
            // command line the guest booted with; and its memory is the
            // image's size.
            Some(image) => {
                command.arg("--restore").arg(image);
            }
            None => {
                let append_path = match &config.initrd_extra {
                    Some(extra) => extra.as_path(),
                    None => {
                        let agent = agent.as_deref().unwrap_or_default();
                        std::fs::write(&archive, agent_archive(agent)).map_err(|e| {
                            AgentError::Script(format!("writing {}: {e}", archive.display()))
                        })?;
                        archive.as_path()
                    }
                };
                command
                    .arg("--initrd-append")
                    .arg(append_path)
                    .arg("--cmdline")
                    .arg(config.cmdline.as_deref().unwrap_or(CMDLINE))
                    .arg("--mem")
                    .arg(config.memory_mib.to_string());
            }
        }
        if let Some(net) = &config.net {
            command.arg("--net").arg(net);
        }
        for disk in &config.disks {
            command.arg("--disk").arg(disk);
        }
        if let Some(dir) = &config.cache_dir {
            command.env("IU_CACHE", dir);
        }
        let jail = WasmJail {
            iu: config.iu.clone(),
            kernel: config.kernel.clone(),
            initrd_extra: config
                .restore
                .is_none()
                .then(|| config.initrd_extra.clone())
                .flatten(),
            restore: config.restore.clone(),
            run_dir: Some(config.run_dir.clone()),
            net: config.net.clone(),
            cache_dir: config.cache_dir.clone(),
            cache_read_only: config.cache_read_only,
            disks: config.disks.clone(),
        };
        let mut child = spawn_confined(command, Some(&jail), config.confinement).map_err(|e| {
            if config.restore.is_none() && config.initrd_extra.is_none() {
                let _ = std::fs::remove_file(&archive);
            }
            AgentError::Script(format!("starting {}: {e}", config.iu.display()))
        })?;

        let log = Arc::new(Mutex::new(VecDeque::new()));
        let console = child.stdin.take();
        if let Some(out) = child.stdout.take() {
            keep_tail(out, Arc::clone(&log));
        }
        if let Some(err) = child.stderr.take() {
            keep_tail(err, Arc::clone(&log));
        }
        Ok(Self {
            process: Arc::new(WasmStandby::new(child)),
            console: Mutex::new(console),
            run_dir: config.run_dir.clone(),
            socket,
            control,
            archive,
            log,
        })
    }

    /// The vsock device's Unix socket on the host.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Shared handle for waking this machine from standby on incoming traffic.
    pub(crate) fn standby_handle(&self) -> Arc<WasmStandby> {
        Arc::clone(&self.process)
    }

    /// Stop `iu` in standby (`SIGSTOP`) while keeping its memory resident and
    /// sockets open; the next traffic wakes it with [`Self::wake`].
    ///
    /// # Errors
    ///
    /// [`AgentError::Script`] if the machine has already ended or cannot be
    /// stopped.
    pub fn standby(&self) -> Result<()> {
        self.process.standby()
    }

    /// Whether the machine is stopped in standby, waiting for traffic.
    pub fn in_standby(&self) -> bool {
        self.process.in_standby()
    }

    /// Wake the machine from standby (`SIGCONT`). Returns whether it was in
    /// standby.
    ///
    /// # Errors
    ///
    /// [`AgentError::Script`] if `iu` cannot be resumed.
    pub fn wake(&self) -> Result<bool> {
        self.process.wake()
    }

    /// How many times traffic has woken this machine from standby, and how long
    /// the last wake took.
    pub fn standby_wakes(&self) -> (u64, Duration) {
        self.process.standby_wakes()
    }

    /// Whether the machine is still running.
    pub fn running(&self) -> bool {
        self.exit_status().is_none()
    }

    /// Whether the guest powered itself off cleanly (as opposed to asking to
    /// restart, crashing, or being stopped by the host). `iu` exits with
    /// status 0 on guest `poweroff` and non-zero on `reboot` or errors.
    pub fn powered_off(&self) -> bool {
        !self.process.stopped.load(Ordering::SeqCst)
            && self.exit_status().is_some_and(|status| status.success())
    }

    /// Write `bytes` to the machine's console input (`iu`'s stdin).
    ///
    /// # Errors
    ///
    /// [`AgentError::Script`] if the machine has no console input or writing
    /// fails.
    pub fn write_console(&self, bytes: &[u8]) -> Result<()> {
        let _ = self.wake()?;
        let mut guard = self.console.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stdin) = guard.as_mut() else {
            return Err(AgentError::Script(
                "the wasm machine has no console input".to_string(),
            ));
        };
        stdin
            .write_all(bytes)
            .and_then(|()| stdin.flush())
            .map_err(|e| AgentError::Script(format!("writing wasm console input: {e}")))
    }

    fn exit_status(&self) -> Option<std::process::ExitStatus> {
        self.process.exit_status()
    }

    /// Wait until the agent answers, at most `timeout`. Returns its version.
    ///
    /// # Errors
    ///
    /// [`AgentError::Script`] if the machine ended first, with what its
    /// console printed; [`AgentError::Timeout`] if the agent never answered.
    pub fn wait_ready(&self, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.exit_status() {
                return Err(AgentError::Script(format!(
                    "the wasm machine ended ({status}); it printed: {}",
                    self.log_text()
                )));
            }
            if let Ok(mut agent) = self.agent_within(Duration::from_secs(2)) {
                if let Ok(version) = agent.ping(Duration::from_secs(2)) {
                    return Ok(version);
                }
            }
            if Instant::now() >= deadline {
                return Err(AgentError::Timeout(format!(
                    "the wasm machine's agent did not answer on {} within {timeout:?}; it \
                     printed: {}",
                    self.socket.display(),
                    self.log_text()
                )));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A connection to the agent.
    ///
    /// # Errors
    ///
    /// The machine or its agent is not listening.
    pub fn agent(&self) -> Result<GuestAgent> {
        let _ = self.wake()?;
        GuestAgent::over_unix_vsock_retrying(
            &self.socket,
            ih2_guest_agent::GUEST_AGENT_PORT,
            Duration::from_secs(10),
            64,
        )
    }

    fn agent_within(&self, timeout: Duration) -> Result<GuestAgent> {
        GuestAgent::over_unix_vsock(&self.socket, ih2_guest_agent::GUEST_AGENT_PORT, timeout)
    }

    /// Stop the machine, and wait for that. Its memory, which holds its
    /// root, is gone.
    ///
    /// Returns how `iu` ended.
    pub fn stop(mut self) -> std::result::Result<std::process::ExitStatus, String> {
        self.end()
    }

    fn end(&mut self) -> std::result::Result<std::process::ExitStatus, String> {
        let status = self.process.end();
        self.remove_files();
        status
    }

    fn remove_files(&self) {
        for path in [&self.socket, &self.control, &self.archive] {
            let _ = std::fs::remove_file(path);
        }
        // Only succeeds when empty (e.g., once any peer socket like `net.sock`
        // has also been removed), so concurrent launches never collide.
        let _ = std::fs::remove_dir(&self.run_dir);
    }

    /// Write the guest's memory to `image` and end the machine: what
    /// [`WasmGuestConfig::restore`] starts from. Returns what `iu` said it
    /// wrote. The guest's caches are dropped first, so the image is smaller.
    ///
    /// On an error the machine is still running, as it was, unless it had
    /// already ended.
    ///
    /// # Errors
    ///
    /// [`AgentError::Script`] when `image` cannot be named to `iu` (it must
    /// be UTF-8 with no whitespace), `iu` cannot be reached, or it refused:
    /// the guest did not park within its time, or a device cannot be saved.
    pub fn save_and_stop(&mut self, image: &Path) -> Result<String> {
        let _ = self.wake()?;
        let written = ask_to_save(&self.control, image, true, false).map_err(|e| match e {
            AgentError::Script(why) => {
                AgentError::Script(format!("{why}; the machine printed: {}", self.log_text()))
            }
            other => other,
        })?;
        // Saved: iu ends on its own as the guest leaves the save. Whatever
        // it is doing past the deadline, the image is whole already.
        let deadline = Instant::now() + END_WITHIN;
        while self.exit_status().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.end();
        Ok(written)
    }

    /// `iu`'s control socket, for [`save`].
    pub fn control(&self) -> &Path {
        &self.control
    }

    /// The last of what the machine's console printed, for an operator.
    pub fn log_text(&self) -> String {
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let bytes: Vec<u8> = log.iter().copied().collect();
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        if text.is_empty() {
            "nothing".to_string()
        } else {
            text
        }
    }
}

impl Drop for WasmGuest {
    fn drop(&mut self) {
        if !self.process.stopped.load(Ordering::SeqCst) {
            let _ = self.end();
        }
    }
}

/// Write the guest's memory to `image` and let it run on: a machine's state
/// at one moment, which any number of machines can be started from
/// ([`WasmGuestConfig::restore`]). `control` is the machine's
/// [`WasmGuest::control`]. Returns what `iu` said it wrote. The guest's
/// caches are dropped first, so the image is smaller.
///
/// Its connections end, as at any save; its listeners survive.
///
/// A machine with a writable disk is saved only with `copy_disks`: each such
/// disk is then copied beside the image ([`disk_copy`]) at the moment the
/// image is taken, since the machine runs on and writes its own. A machine
/// started from the image is given the copies.
///
/// # Errors
///
/// [`AgentError::Script`] as for [`WasmGuest::save_and_stop`]. Either way
/// the machine runs on.
pub fn save(control: &Path, image: &Path, copy_disks: bool) -> Result<String> {
    ask_to_save(control, image, false, copy_disks)
}

/// Ask the `iu` behind `control` for a save to `image`, ending it with
/// `stop`, copying writable disks with `copy_disks`, and wait for its answer.
///
/// The snapshot is always written to a private staging path inside `iu`'s own
/// run directory (beside `control.sock`), then moved to `image` by the host
/// process: that way a Landlock-confined `iu` never needs write permission on
/// shared snapshot/checkpoint directories or sibling sandboxes' directories.
fn ask_to_save(control: &Path, image: &Path, stop: bool, copy_disks: bool) -> Result<String> {
    static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);

    let run_dir = control.parent().ok_or_else(|| {
        AgentError::Script(format!(
            "control socket {} has no parent run directory",
            control.display()
        ))
    })?;
    let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = run_dir.join(format!("save-{seq}.iusnap"));
    let named = staged
        .to_str()
        .filter(|text| !text.is_empty() && !text.chars().any(char::is_whitespace))
        .ok_or_else(|| {
            AgentError::Script(format!(
                "the staged image path {} must be UTF-8 with no whitespace",
                staged.display()
            ))
        })?;
    let failed = |what: &str, e: std::io::Error| {
        AgentError::Script(format!("{what} {}: {e}", control.display()))
    };
    let mut stream =
        UnixStream::connect(control).map_err(|e| failed("reaching iu's control", e))?;
    stream
        .set_read_timeout(Some(SAVE_WITHIN))
        .map_err(|e| failed("setting a timeout on", e))?;
    // Only asked for when wanted: an `iu` from before it knows no such word.
    let options = match (stop, copy_disks) {
        (true, _) => " stop drop-caches",
        (false, true) => " drop-caches copy-disks",
        (false, false) => " drop-caches",
    };
    stream
        .write_all(format!("snapshot {named}{options}\n").as_bytes())
        .map_err(|e| failed("asking for a save on", e))?;
    let mut answer = String::new();
    BufReader::new(&stream)
        .read_line(&mut answer)
        .map_err(|e| failed("waiting for the save's answer on", e))?;
    let answer = answer.trim_end();
    let written = match answer.strip_prefix("OK ") {
        Some(written) => written.to_string(),
        None if answer.is_empty() => {
            let _ = std::fs::remove_file(&staged);
            let _ = std::fs::remove_file(disk_copy(&staged, 0));
            return Err(AgentError::Script(
                "iu ended without answering the save".to_string(),
            ));
        }
        None => {
            let _ = std::fs::remove_file(&staged);
            let _ = std::fs::remove_file(disk_copy(&staged, 0));
            return Err(AgentError::Script(format!("iu refused the save: {answer}")));
        }
    };

    if let Err(e) = move_file(&staged, image) {
        let _ = std::fs::remove_file(&staged);
        let _ = std::fs::remove_file(disk_copy(&staged, 0));
        return Err(AgentError::Script(format!(
            "moving staged snapshot {} to {}: {e}",
            staged.display(),
            image.display()
        )));
    }
    if copy_disks {
        let staged_disk = disk_copy(&staged, 0);
        let target_disk = disk_copy(image, 0);
        if let Err(e) = move_file(&staged_disk, &target_disk) {
            let _ = std::fs::remove_file(image);
            let _ = std::fs::remove_file(&staged_disk);
            return Err(AgentError::Script(format!(
                "moving staged disk copy {} to {}: {e}",
                staged_disk.display(),
                target_disk.display()
            )));
        }
    }
    Ok(written)
}

/// Move `from` to `to`, falling back to a sparse-preserving copy + atomic
/// rename when `from` and `to` live on different filesystems (`EXDEV`, e.g.,
/// when `run_root` fell back to `temp_dir()` for short Unix socket paths).
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            let parent = to
                .parent()
                .ok_or_else(|| std::io::Error::other("destination has no parent"))?;
            let tmp = parent.join(format!(
                ".ih2-move-{}-{}",
                std::process::id(),
                from.file_name().and_then(|n| n.to_str()).unwrap_or("file")
            ));
            let copied = Command::new("cp")
                .args(["--sparse=always", "--reflink=auto", "--"])
                .arg(from)
                .arg(&tmp)
                .output();
            match copied {
                Ok(out) if out.status.success() => {}
                _ => {
                    let _ = std::fs::remove_file(&tmp);
                    std::fs::copy(from, &tmp)?;
                }
            }
            if let Err(rename_err) = std::fs::rename(&tmp, to) {
                let _ = std::fs::remove_file(&tmp);
                return Err(rename_err);
            }
            let _ = std::fs::remove_file(from);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Keep the last [`LOG_BYTES`] of `stream` in `log`, on a thread of its own.
fn keep_tail(mut stream: impl Read + Send + 'static, log: Arc<Mutex<VecDeque<u8>>>) {
    let _ = std::thread::Builder::new()
        .name("ih2-wasm-console".to_string())
        .spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
                        log.extend(&chunk[..n]);
                        let excess = log.len().saturating_sub(LOG_BYTES);
                        log.drain(..excess);
                    }
                }
            }
        });
}

/// The archive appended to the guest's initrd: the agent and our init.
pub fn agent_archive(agent: &[u8]) -> Vec<u8> {
    newc(&[
        ("ih2", 0o040_755, &[]),
        (&AGENT_INSIDE[1..], 0o100_755, agent),
        (&INIT_INSIDE[1..], 0o100_755, INIT.as_bytes()),
    ])
}

/// A cpio archive in the "newc" format the kernel unpacks into its initial
/// root: per entry, a 110-byte header of hexadecimal fields, the name with
/// its NUL, the data, each padded to 4 bytes; then a `TRAILER!!!` entry.
fn newc(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let trailer: (&str, u32, &[u8]) = ("TRAILER!!!", 0, &[]);
    for (ino, (name, mode, data)) in entries.iter().chain([&trailer]).enumerate() {
        let name_len = name.len() + 1;
        // ino, mode, uid, gid, nlink, mtime, filesize, devmajor, devminor,
        // rdevmajor, rdevminor, namesize, check.
        let fields = [
            ino as u64 + 1,
            u64::from(*mode),
            0,
            0,
            1,
            0,
            data.len() as u64,
            0,
            0,
            0,
            0,
            name_len as u64,
            0,
        ];
        out.extend_from_slice(b"070701");
        for field in fields {
            out.extend_from_slice(format!("{field:08X}").as_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// Make `dir` if missing, owner-only either way.
fn make_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let failed =
        |e: std::io::Error| AgentError::Script(format!("the run directory {}: {e}", dir.display()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(failed)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;

    /// Walk a newc archive: (name, mode, data) per entry, trailer excluded.
    fn entries(archive: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
        let mut found = Vec::new();
        let mut at = 0;
        loop {
            let header = &archive[at..at + 110];
            assert_eq!(&header[..6], b"070701", "a newc header at {at}");
            let field = |i: usize| {
                u32::from_str_radix(
                    std::str::from_utf8(&header[6 + 8 * i..14 + 8 * i]).unwrap(),
                    16,
                )
                .unwrap()
            };
            let (mode, size, name_len) = (field(1), field(6) as usize, field(11) as usize);
            let name = std::str::from_utf8(&archive[at + 110..at + 110 + name_len - 1])
                .unwrap()
                .to_string();
            assert_eq!(
                archive[at + 110 + name_len - 1],
                0,
                "the name ends in a NUL"
            );
            at = (at + 110 + name_len).next_multiple_of(4);
            let data = archive[at..at + size].to_vec();
            at = (at + size).next_multiple_of(4);
            if name == "TRAILER!!!" {
                assert_eq!(at, archive.len(), "nothing after the trailer");
                return found;
            }
            found.push((name, mode, data));
        }
    }

    #[test]
    fn the_archive_holds_the_agent_and_an_init_that_runs_the_guests() {
        let agent = b"\x7fELF not really, five bytes over a boundary";
        let archive = agent_archive(agent);
        assert_eq!(archive.len() % 4, 0);
        let found = entries(&archive);
        let names: Vec<&str> = found.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, ["ih2", "ih2/agentd", "ih2/init"]);
        assert_eq!(found[0].1, 0o040_755, "a directory");
        assert_eq!((found[1].1, found[1].2.as_slice()), (0o100_755, &agent[..]));
        let init = String::from_utf8(found[2].2.clone()).unwrap();
        assert!(init.starts_with("#!/bin/busybox sh\n"));
        assert!(init.contains("exec /ih2/agentd"), "{init}");
        assert!(
            init.trim_end().ends_with("exec /init \"$@\""),
            "the guest's own init runs last, as PID 1: {init}"
        );
        assert!(CMDLINE.contains(&format!("rdinit={INIT_INSIDE}")));
    }

    /// A stand-in for `iu`'s side of the socket: answers one handshake as
    /// `reply`, then echoes.
    fn device(dir: &Path, reply: &'static [u8]) -> (PathBuf, std::thread::JoinHandle<String>) {
        let path = dir.join("v.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            while line.last() != Some(&b'\n') {
                stream.read_exact(&mut byte).unwrap();
                line.push(byte[0]);
            }
            stream.write_all(reply).unwrap();
            let mut rest = [0u8; 5];
            if reply.starts_with(b"OK ") {
                stream.read_exact(&mut rest).unwrap();
                stream.write_all(&rest).unwrap();
            }
            String::from_utf8(line).unwrap()
        });
        (path, thread)
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ih2-wasm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_connection_asks_for_the_port_and_then_carries_bytes() {
        use crate::guest_agent::{GuestChannel, UnixChannel};
        let dir = scratch("ok");
        // The agent's bytes may follow the answer at once; none may be lost.
        let (path, device) = device(&dir, b"OK 49152\n");
        let mut channel =
            UnixChannel::connect_vsock_port(&path, 1024, Duration::from_secs(5)).unwrap();
        let mut sent = 0;
        while sent < 5 {
            sent += channel.send(&b"hello"[sent..]).unwrap();
        }
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while got.len() < 5 && Instant::now() < deadline {
            channel.wait(Duration::from_millis(100));
            got.extend(channel.recv().unwrap());
        }
        assert_eq!(got, b"hello");
        assert_eq!(device.join().unwrap(), "CONNECT 1024\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_listening_on_the_port_is_said_so() {
        use crate::guest_agent::UnixChannel;
        let dir = scratch("refused");
        let (path, device) = device(&dir, b"");
        let error = UnixChannel::connect_vsock_port(&path, 1024, Duration::from_secs(5))
            .err()
            .expect("refused");
        assert!(
            error
                .to_string()
                .contains("nothing in the guest is listening"),
            "{error}"
        );
        device.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retrying_vsock_connect_skips_colliding_ports_after_restore() {
        use crate::guest_agent::{GuestChannel, UnixChannel};
        let dir = scratch("retry");
        let path = dir.join("v.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let device = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in [b"".as_slice(), b"".as_slice(), b"OK 49154\n".as_slice()] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = Vec::new();
                let mut byte = [0u8; 1];
                while line.last() != Some(&b'\n') {
                    stream.read_exact(&mut byte).unwrap();
                    line.push(byte[0]);
                }
                seen.push(String::from_utf8(line).unwrap());
                stream.write_all(reply).unwrap();
                if reply.starts_with(b"OK ") {
                    let mut rest = [0u8; 4];
                    stream.read_exact(&mut rest).unwrap();
                    stream.write_all(&rest).unwrap();
                }
            }
            seen
        });
        let mut channel =
            UnixChannel::connect_vsock_port_retrying(&path, 1024, Duration::from_secs(5), 8)
                .unwrap();
        let mut sent = 0;
        while sent < 4 {
            sent += channel.send(&b"ping"[sent..]).unwrap();
        }
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while got.len() < 4 && Instant::now() < deadline {
            channel.wait(Duration::from_millis(100));
            got.extend(channel.recv().unwrap());
        }
        assert_eq!(got, b"ping");
        assert_eq!(
            device.join().unwrap(),
            ["CONNECT 1024\n", "CONNECT 1024\n", "CONNECT 1024\n"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_that_is_not_ok_is_refused() {
        use crate::guest_agent::UnixChannel;
        let dir = scratch("bad");
        let (path, device) = device(&dir, b"NO 1\n");
        let error = UnixChannel::connect_vsock_port(&path, 1024, Duration::from_secs(5))
            .err()
            .expect("refused");
        assert!(error.to_string().contains("NO 1"), "{error}");
        device.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wasm_standby_stops_wakes_and_ends_a_child_cleanly() {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let standby = WasmStandby::new(child);
        assert!(!standby.in_standby());
        assert_eq!(standby.standby_wakes().0, 0);
        assert!(
            !standby.wake().unwrap(),
            "waking a running child is a no-op"
        );

        standby.standby().expect("SIGSTOP");
        assert!(standby.in_standby());
        // Idempotent while already in standby.
        standby.standby().expect("second standby");
        assert!(standby.in_standby());
        assert!(
            standby.exit_status().is_none(),
            "a SIGSTOPped child is still alive"
        );

        assert!(standby.wake().expect("SIGCONT"));
        assert!(!standby.in_standby());
        assert_eq!(standby.standby_wakes().0, 1);

        // Ending a SIGSTOPped child terminates cleanly without hanging.
        standby.standby().expect("standby before kill");
        assert!(standby.in_standby());
        let _ = standby.end().expect("reap stopped child");
        assert!(!standby.in_standby());
        assert!(
            standby.standby().is_err(),
            "standby after exit must be refused"
        );
        assert!(!standby.wake().unwrap(), "wake after exit is a no-op");
    }

    #[test]
    fn wasm_guest_powered_off_distinguishes_clean_poweroff_from_reboot_and_host_stop() {
        let make = |cmd: &str, args: &[&str]| -> WasmGuest {
            let mut child = Command::new(cmd)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn child");
            let log = Arc::new(Mutex::new(VecDeque::new()));
            let console = child.stdin.take();
            if let Some(out) = child.stdout.take() {
                keep_tail(out, Arc::clone(&log));
            }
            if let Some(err) = child.stderr.take() {
                keep_tail(err, Arc::clone(&log));
            }
            WasmGuest {
                process: Arc::new(WasmStandby::new(child)),
                console: Mutex::new(console),
                run_dir: PathBuf::from("/nonexistent-wasm-test-dir"),
                socket: PathBuf::from("/nonexistent-wasm-test-dir/vsock.sock"),
                control: PathBuf::from("/nonexistent-wasm-test-dir/control.sock"),
                archive: PathBuf::from("/nonexistent-wasm-test-dir/agent.cpio"),
                log,
            }
        };

        // Clean exit 0 (guest poweroff) -> powered_off() is true even on repeated polls.
        let ok_guest = make("/bin/true", &[]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while ok_guest.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!ok_guest.running());
        assert!(ok_guest.powered_off());
        assert!(ok_guest.powered_off());

        // Non-zero exit (guest reboot / crash) -> powered_off() is false.
        let reboot_guest = make("/bin/false", &[]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while reboot_guest.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!reboot_guest.running());
        assert!(!reboot_guest.powered_off());

        // Console input writes to stdin and reaches the child's stdout log.
        let mut cat_guest = make("/bin/cat", &[]);
        cat_guest.write_console(b"hello console\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cat_guest.log_text().contains("hello console") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            cat_guest.log_text().contains("hello console"),
            "{}",
            cat_guest.log_text()
        );
        // Host stop -> powered_off() stays false.
        let _ = cat_guest.end();
        assert!(!cat_guest.powered_off());
    }

    #[test]
    fn a_missing_iu_is_refused_before_anything_starts() {
        let dir = scratch("missing");
        let config = WasmGuestConfig::new(
            dir.join("no-iu"),
            dir.join("no-kernel"),
            dir.join("no-agent"),
            dir.join("run"),
        );
        let error = WasmGuest::start(&config).expect_err("refused");
        assert!(error.to_string().contains("iu"), "{error}");
        assert!(
            !dir.join("run").exists(),
            "nothing made for a machine that cannot start"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_stages_inside_run_dir_and_moves_image_and_disk_copy_to_destination() {
        let dir = scratch("stage-save");
        let run_dir = dir.join("run");
        let out_dir = dir.join("out");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        let control = run_dir.join(CONTROL_NAME);
        let listener = UnixListener::bind(&control).unwrap();
        let expected_run = run_dir.clone();
        let mock_iu = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let mut parts = line.split_whitespace();
            assert_eq!(parts.next(), Some("snapshot"));
            let staged = PathBuf::from(parts.next().expect("staged path"));
            assert_eq!(
                staged.parent(),
                Some(expected_run.as_path()),
                "iu must only ever be told to write inside its own run_dir: {line}"
            );
            std::fs::write(&staged, b"iusnap-bytes").unwrap();
            std::fs::write(disk_copy(&staged, 0), b"disk-copy-bytes").unwrap();
            stream.write_all(b"OK 12 bytes\n").unwrap();
        });

        let dest = out_dir.join("checkpoint.iusnap");
        let written = save(&control, &dest, true).expect("staged save");
        assert_eq!(written, "12 bytes");
        assert_eq!(std::fs::read(&dest).unwrap(), b"iusnap-bytes");
        assert_eq!(
            std::fs::read(disk_copy(&dest, 0)).unwrap(),
            b"disk-copy-bytes"
        );
        // No staging files left behind in run_dir.
        let leftovers: Vec<_> = std::fs::read_dir(&run_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("save-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
        mock_iu.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
