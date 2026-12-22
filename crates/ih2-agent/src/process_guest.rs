//! A sandbox with no VM: the guest agent, run by the process sandbox in a
//! root of an image and the sandbox's own changes, reached over a Unix
//! socket.
//!
//! What a microVM sandbox gets from a guest kernel this gets from the host's:
//! a user namespace (no root needed), mount, PID and IPC namespaces, a
//! network namespace unless the host's network was asked for, an overlayfs
//! root ([`FilesystemPolicy::Layered`]), no capabilities, `no_new_privs`, a
//! seccomp filter refusing [`DENIED_SYSCALLS`], and the cgroup limits and
//! syscall shield of [`SandboxSpec`]. No KVM.
//!
//! It is a weaker boundary than a VM's: the workload's system calls reach
//! the host's kernel, filtered, rather than a guest kernel of its own. A
//! kernel bug is the host's.
//!
//! Stopping a sandbox ends its processes and keeps its files: started again
//! over the same directories, it finds them as it left them.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ih2_sandbox::{
    Bind, FilesystemPolicy, NetworkPolicy, ProcessSandbox, RunIo, Sandbox, SandboxCommand,
    SandboxError, SandboxOutput, SandboxSpec, SyscallShield,
};

use crate::guest_agent::GuestAgent;
use crate::{AgentError, Result};

/// Where the agent binary is, inside the sandbox.
pub const AGENT_INSIDE: &str = "/.ih2/agentd";
/// The directory the agent's socket is in, inside the sandbox.
pub const RUN_DIR_INSIDE: &str = "/.ih2/run";
/// The agent's socket's name in that directory, and in the host's.
pub const SOCKET_NAME: &str = "agent.sock";

/// The calls a process sandbox fails with `EPERM` unless its config says
/// otherwise ([`ProcessGuestConfig::denied_syscalls`]).
///
/// Its workload holds no capabilities, but may make a user namespace of its
/// own, which needs none, and hold every capability there. That reaches
/// kernel code an unprivileged host process never does: filesystem drivers
/// through the mount API, and more namespaces. As for anyone, it also reaches
/// interfaces whose bugs have been a way out of containers. A workload should not need
/// any of them; those it might (a sandbox nested inside, `bwrap`, a browser's
/// own sandbox) fail as they would in a default Docker container.
///
/// - the mount API, old and new: `mount`, `umount2`, `pivot_root`,
///   `fsopen`, `fsconfig`, `fsmount`, `move_mount`, `open_tree`;
/// - new namespaces and entering others: `unshare`, `setns` (a `clone` with
///   namespace flags is not refused, and a namespace made that way still
///   cannot mount anything);
/// - io_uring: `io_uring_setup`, `io_uring_enter`, `io_uring_register`;
/// - BPF and perf: `bpf`, `perf_event_open`;
/// - the key rings: `add_key`, `keyctl`, `request_key`;
/// - exploit primitives: `userfaultfd`; file handles, which open files by
///   number past the mount the workload sees: `name_to_handle_at`,
///   `open_by_handle_at`; `fanotify_init`;
/// - the host's own business, which the user namespace already refuses:
///   `init_module`, `finit_module`, `delete_module`, `kexec_load`, `reboot`,
///   `swapon`, `syslog`, `quotactl`, `clock_settime`.
///
/// Also killed by the filter: any call under another ABI than the native
/// one, so 32-bit x86 programs do not run.
pub const DENIED_SYSCALLS: &[&str] = &[
    "mount",
    "umount2",
    "pivot_root",
    "fsopen",
    "fsconfig",
    "fsmount",
    "move_mount",
    "open_tree",
    "unshare",
    "setns",
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
    "bpf",
    "perf_event_open",
    "add_key",
    "keyctl",
    "request_key",
    "userfaultfd",
    "name_to_handle_at",
    "open_by_handle_at",
    "fanotify_init",
    "init_module",
    "finit_module",
    "delete_module",
    "kexec_load",
    "reboot",
    "swapon",
    "syslog",
    "quotactl",
    "clock_settime",
];

/// The most of the agent's own output kept, for when it fails to start.
const LOG_BYTES: usize = 64 * 1024;

/// How to start a [`ProcessGuest`].
#[derive(Debug, Clone)]
pub struct ProcessGuestConfig {
    /// The image's root filesystem: read, never written, shareable.
    pub image: PathBuf,
    /// This sandbox's changes, which outlive it.
    pub changes: PathBuf,
    /// overlayfs's work directory, on the same filesystem as `changes`.
    pub work: PathBuf,
    /// `ih2-guest-agentd` on the host. It runs inside, so it must be able to
    /// run there: static, or with its libraries in the image.
    pub agent: PathBuf,
    /// A host directory for the agent's socket, made if missing, owner-only.
    /// Its path and the socket's name must fit a Unix socket address.
    pub run_dir: PathBuf,
    /// More host paths mounted inside.
    pub binds: Vec<Bind>,
    /// The network. [`NetworkPolicy::Denied`] is loopback only.
    pub network: NetworkPolicy,
    /// A memory limit, which needs a delegated cgroup.
    pub memory_bytes: Option<u64>,
    /// A process limit, which needs a delegated cgroup.
    pub max_processes: Option<u32>,
    /// A CPU rate limit in thousandths of one CPU, which needs a delegated
    /// cgroup with the `cpu` controller.
    pub cpu_millicores: Option<u32>,
    /// System calls trapped and decided on the host.
    pub syscall_shield: Option<SyscallShield>,
    /// System calls the kernel fails with `EPERM`: [`DENIED_SYSCALLS`]
    /// unless changed. Empty turns the filter off.
    pub denied_syscalls: Vec<String>,
    /// Host ids for users beyond root, whose root then keeps a container's
    /// capabilities: see [`ih2_sandbox::IdRange`]. `None`: root alone.
    pub id_range: Option<ih2_sandbox::IdRange>,
    /// The largest file, in bytes, the agent and what it runs may write
    /// (`RLIMIT_FSIZE`, applied by the agent before it serves; a write past
    /// it fails with `EFBIG`). It bounds one file, not the sandbox's total.
    pub max_file_bytes: Option<u64>,
    /// The agent's environment, which what it runs inherits, over a `PATH`
    /// and `HOME` for root.
    pub env: BTreeMap<String, String>,
    /// A file system the sandbox mounts itself to hold `changes` and `work`
    /// (see [`ih2_sandbox::UpperMount`]). `None`: the directories as they are.
    pub upper: Option<ih2_sandbox::UpperMount>,
}

impl ProcessGuestConfig {
    /// A sandbox of `image` with its changes in `changes`, overlayfs's
    /// scratch in `work`, the agent at `agent` and its socket in `run_dir`;
    /// no network, no limits, no shield, and [`DENIED_SYSCALLS`] refused.
    pub fn new(
        image: impl Into<PathBuf>,
        changes: impl Into<PathBuf>,
        work: impl Into<PathBuf>,
        agent: impl Into<PathBuf>,
        run_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            image: image.into(),
            changes: changes.into(),
            work: work.into(),
            agent: agent.into(),
            run_dir: run_dir.into(),
            binds: Vec::new(),
            network: NetworkPolicy::Denied,
            memory_bytes: None,
            max_processes: None,
            cpu_millicores: None,
            syscall_shield: None,
            denied_syscalls: DENIED_SYSCALLS.iter().map(|s| (*s).to_string()).collect(),
            id_range: None,
            max_file_bytes: None,
            env: BTreeMap::new(),
            upper: None,
        }
    }
}

/// How the sandbox's agent ended.
#[derive(Debug)]
struct Ended {
    outcome: std::result::Result<SandboxOutput, SandboxError>,
}

/// A running sandbox of namespaces, its agent PID 1 in it. Stopped when
/// dropped.
pub struct ProcessGuest {
    socket: PathBuf,
    /// The sandbox's outermost process on the host, 0 until it starts.
    pid: Arc<std::sync::atomic::AtomicU32>,
    cancel: Arc<AtomicBool>,
    ended: Arc<(Mutex<Option<Ended>>, Condvar)>,
    log: Arc<Mutex<VecDeque<u8>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for ProcessGuest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessGuest")
            .field("socket", &self.socket)
            .field("running", &self.running())
            .finish()
    }
}

impl ProcessGuest {
    /// Start the sandbox's agent. Returns once it is started, not once it
    /// listens: see [`Self::wait_ready`].
    ///
    /// # Errors
    ///
    /// [`AgentError::Security`] when this host cannot enforce what the
    /// sandbox needs (refused, never run weaker); [`AgentError::Script`] for
    /// a configuration that cannot work.
    pub fn start(config: &ProcessGuestConfig) -> Result<Self> {
        let sandbox = ProcessSandbox::new();
        let spec = SandboxSpec {
            filesystem: FilesystemPolicy::Layered {
                image: config.image.clone(),
                changes: config.changes.clone(),
                work: config.work.clone(),
                binds: [
                    Bind {
                        host: config.agent.clone(),
                        inside: AGENT_INSIDE.into(),
                        writable: false,
                    },
                    Bind {
                        host: config.run_dir.clone(),
                        inside: RUN_DIR_INSIDE.into(),
                        writable: true,
                    },
                ]
                .into_iter()
                .chain(config.binds.iter().cloned())
                .collect(),
                upper: config.upper.clone(),
            },
            isolate_processes: true,
            no_new_privileges: true,
            network: config.network,
            memory_bytes: config.memory_bytes,
            max_processes: config.max_processes,
            cpu_millicores: config.cpu_millicores,
            syscall_shield: config.syscall_shield.clone(),
            denied_syscalls: config.denied_syscalls.clone(),
            id_range: config.id_range,
            ..SandboxSpec::default()
        };
        // Refused here, and not by a thread nobody is waiting on.
        spec.reconcile(&sandbox.controls())
            .map_err(|e| AgentError::Security(e.to_string()))?;

        make_private_dir(&config.run_dir)?;
        let socket = config.run_dir.join(SOCKET_NAME);
        // sun_path is 108 bytes with its NUL.
        if socket.as_os_str().len() >= 108 {
            return Err(AgentError::Script(format!(
                "the agent's socket {} is too long for a Unix socket address; use a shorter \
                 run directory",
                socket.display()
            )));
        }
        match std::fs::remove_file(&socket) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(AgentError::Script(format!(
                    "a stale socket {} could not be removed: {e}",
                    socket.display()
                )))
            }
        }

        let mut command = SandboxCommand::new(AGENT_INSIDE)
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .env("HOME", "/root")
            .env(
                ih2_guest_agent::AGENT_UNIX_ENV,
                format!("{RUN_DIR_INSIDE}/{SOCKET_NAME}"),
            )
            .working_dir("/");
        for (key, value) in &config.env {
            command = command.env(key.clone(), value.clone());
        }
        // After the caller's, so it cannot be overridden by them.
        if let Some(bytes) = config.max_file_bytes {
            command = command.env(ih2_guest_agent::AGENT_MAX_FILE_BYTES_ENV, bytes.to_string());
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let ended = Arc::new((Mutex::new(None), Condvar::new()));
        let log = Arc::new(Mutex::new(VecDeque::new()));
        let io = RunIo {
            on_output: Some({
                let log = Arc::clone(&log);
                Arc::new(move |_stream, chunk: &[u8]| {
                    let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
                    log.extend(chunk);
                    let excess = log.len().saturating_sub(LOG_BYTES);
                    log.drain(..excess);
                })
            }),
            cancel: Some(Arc::clone(&cancel)),
            on_start: Some({
                let pid = Arc::clone(&pid);
                Arc::new(move |started| pid.store(started, Ordering::Relaxed))
            }),
        };
        let thread = {
            let ended = Arc::clone(&ended);
            std::thread::Builder::new()
                .name("ih2-process-guest".to_string())
                .spawn(move || {
                    let outcome = sandbox.run_with(&command, &spec, &io);
                    let (slot, signal) = &*ended;
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Ended { outcome });
                    signal.notify_all();
                })
                .map_err(|e| AgentError::Script(format!("starting the sandbox's thread: {e}")))?
        };
        Ok(Self {
            socket,
            pid,
            cancel,
            ended,
            log,
            thread: Some(thread),
        })
    }

    /// The agent's socket on the host.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The host process every process in the sandbox descends from (the
    /// agent, PID 1 inside, is its child), while the sandbox runs.
    pub fn host_pid(&self) -> Option<u32> {
        let pid = self.pid.load(Ordering::Relaxed);
        (pid != 0 && self.running()).then_some(pid)
    }

    /// Whether the agent is still running.
    pub fn running(&self) -> bool {
        self.ended
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }

    /// Wait until the agent answers, at most `timeout`. Returns its version.
    ///
    /// # Errors
    ///
    /// [`AgentError::Script`] if the sandbox ended first, with why and what
    /// the agent printed; [`AgentError::Timeout`] if it never answered.
    pub fn wait_ready(&self, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(why) = self.why_ended() {
                return Err(AgentError::Script(why));
            }
            if let Ok(mut agent) = GuestAgent::over_unix(&self.socket) {
                if let Ok(version) = agent.ping(Duration::from_secs(2)) {
                    return Ok(version);
                }
            }
            if Instant::now() >= deadline {
                return Err(AgentError::Timeout(format!(
                    "the sandbox's agent did not answer on {} within {timeout:?}; it printed: {}",
                    self.socket.display(),
                    self.log_text()
                )));
            }
            let (slot, signal) = &*self.ended;
            let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                let _ = signal.wait_timeout(guard, Duration::from_millis(20));
            }
        }
    }

    /// A connection to the agent.
    ///
    /// # Errors
    ///
    /// The agent is not listening.
    pub fn agent(&self) -> Result<GuestAgent> {
        GuestAgent::over_unix(&self.socket)
    }

    /// End every process in the sandbox, and wait for that. Its files stay.
    ///
    /// Returns how the agent ended, or why it could not be run.
    pub fn stop(mut self) -> std::result::Result<SandboxOutput, String> {
        self.end()
    }

    fn end(&mut self) -> std::result::Result<SandboxOutput, String> {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.socket);
        match self
            .ended
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            Some(Ended { outcome: Ok(out) }) => Ok(out),
            Some(Ended { outcome: Err(e) }) => Err(e.to_string()),
            None => Err("the sandbox's thread ended without an outcome".to_string()),
        }
    }

    /// Why the agent ended, if it has.
    fn why_ended(&self) -> Option<String> {
        let slot = self.ended.0.lock().unwrap_or_else(|e| e.into_inner());
        let ended = slot.as_ref()?;
        let why = match &ended.outcome {
            Ok(out) => format!(
                "the sandbox's agent ended (exit {:?}, signal {:?})",
                out.exit_code, out.signal
            ),
            Err(e) => format!("the sandbox could not be started: {e}"),
        };
        Some(format!("{why}; it printed: {}", self.log_text()))
    }

    /// The last of what the agent printed, for an operator.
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

impl Drop for ProcessGuest {
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = self.end();
        }
    }
}

/// Make `dir` if missing, owner-only either way.
fn make_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let failed =
        |e: std::io::Error| AgentError::Script(format!("the run directory {}: {e}", dir.display()));
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(e) => return Err(failed(e)),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(failed)
}
