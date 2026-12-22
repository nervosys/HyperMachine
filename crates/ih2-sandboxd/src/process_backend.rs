//! Rootless, KVM-free sandbox backend for `ih2-sandboxd`: Linux namespaces and
//! overlayfs ([`ih2_agent::process_guest::ProcessGuest`]), no microVM.
//!
//! Each sandbox runs `ih2-guest-agentd` as PID 1 inside its own user, mount,
//! PID, IPC and network namespaces, rooted in a shared read-only image
//! directory under a per-sandbox `changes/` directory. Stopping a sandbox ends
//! all of its processes and keeps `changes/`; starting it again over the same
//! directories restores its files and shell sessions (not its processes).
//!
//! Security boundary: a shared host kernel (filtered by namespaces, dropped
//! capabilities, `no_new_privs`, and cgroup limits when delegated) is a weaker
//! boundary than a microVM's guest kernel or gVisor's user-space kernel.
//!
//! `--backend wasm` shares this module's paths: every sandbox is a wasm
//! machine instead ([`ih2_agent::wasm_guest::WasmGuest`]), unkernel's Linux
//! compiled to WebAssembly and run by IronUnkernel's `iu`, with the agent
//! inside it on vsock. Its templates are kernel `.wasm` files, not image
//! directories. Its root is in its memory, so a stopped machine keeps
//! nothing: pausing one writes its memory to an image in the sandbox's
//! directory ([`save_wasm_machine`]), and resuming starts it from that
//! image, with its files and processes as they were; forks, checkpoints, and
//! named snapshots write images while the machine runs on ([`save_wasm_image`]).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ih2_agent::AgentVM;
use ih2_sandbox::Bind;

use crate::oci::{Entry, Image};

/// Maximum Unix socket path length on Linux (`sizeof(sockaddr_un.sun_path)`).
#[cfg(target_os = "linux")]
const MAX_UNIX_PATH: usize = 108;

/// Validated runtime configuration for `--backend process`.
#[derive(Clone, Debug)]
// Elsewhere than Linux one is never made (`init` refuses), so nothing reads
// the fields only a sandbox's start uses.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct ProcessConfig {
    /// Host path to `ih2-guest-agentd` (bind-mounted read-only into each sandbox).
    pub(crate) agent: PathBuf,
    /// Directory holding `images/` and `sandboxes/<id>/{changes,work}`.
    pub(crate) root_dir: PathBuf,
    /// Directory holding per-sandbox `run/` socket directories; kept short so
    /// `<run_root>/<id>/agent.sock` always fits `sun_path`.
    pub(crate) run_root: PathBuf,
    /// Extra read-only host binds configured by the operator (`--process-bind`).
    pub(crate) binds: Vec<Bind>,
    /// Set only on the configuration copy used to run a Dockerfile.
    pub(crate) build_proxy_port: Option<u16>,
    /// Whether this host enforces cgroup v2 memory limits for this user.
    pub(crate) enforce_memory: bool,
    /// Whether it enforces a CPU rate (`cpu.max`): each sandbox is then
    /// capped at its `cpuCount` cores.
    pub(crate) enforce_cpu: bool,
    /// `--process-disk-mb`, in bytes: what each sandbox may write. How it is
    /// held is `disk_hold`.
    pub(crate) disk_bytes: Option<u64>,
    /// How `disk_bytes` is held, decided at startup by rehearsing each way.
    pub(crate) disk_hold: DiskHold,
    /// Host ids for each sandbox's users beyond root, from `/etc/subuid`
    /// (`--process-ids auto`); `None` maps root alone. See
    /// [`ih2_sandbox::IdRange`].
    pub(crate) id_range: Option<ih2_sandbox::IdRange>,
    /// Present for `--backend wasm`: sandboxes are wasm machines, and
    /// `agent` is built for their aarch64 guest.
    pub(crate) wasm: Option<WasmMachines>,
}

/// How a sandbox is held to `--process-disk-mb`, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Elsewhere than Linux only `Measured` is ever made (`init` refuses).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum DiskHold {
    /// Its writable layer on an ext4 image of the cap (`crate::disk_image`);
    /// root only.
    Image,
    /// Its writable layer on `ih2_quotafs`, a file system served by this
    /// daemon that refuses a write past the cap; no root needed.
    Quotafs,
    /// Its `changes/` measured against the cap, the sandbox paused when over
    /// it, and no one file allowed past it (`crate::disk_cap`).
    Measured,
}

/// How `--backend wasm` runs its machines.
#[derive(Clone, Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct WasmMachines {
    /// IronUnkernel's `iu`.
    pub(crate) iu: PathBuf,
    /// Where `iu` keeps compiled kernels, shared by every machine.
    pub(crate) cache_dir: PathBuf,
    /// Require Landlock confinement on every `iu` process (`--require-wasm-confinement`).
    pub(crate) require_confinement: bool,
    /// Human-readable summary of the host kernel's active `iu` confinement layers.
    pub(crate) confinement_summary: String,
    /// Canonical `.wasm` kernel paths already precompiled into `cache_dir`
    /// during this daemon's lifetime, so untrusted guests can mount
    /// `cache_dir` strictly read-only in Landlock.
    compiled_kernels: Arc<parking_lot::Mutex<HashSet<PathBuf>>>,
}

/// Whether `bytes` start an ELF executable for aarch64 (`EM_AARCH64`, 183):
/// the wasm machine's guest runs aarch64 Linux programs whatever the host
/// is, and an agent built for the host would fail inside every sandbox.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_aarch64_elf(bytes: &[u8]) -> bool {
    bytes.len() >= 20
        && bytes.starts_with(b"\x7fELF")
        && bytes[5] == 1 // little-endian
        && u16::from_le_bytes([bytes[18], bytes[19]]) == 183
}

/// Probe and prepare `--backend wasm`: `iu`, the aarch64 agent, and the
/// state directories.
#[cfg(target_os = "linux")]
pub(crate) fn init_wasm(
    agent: PathBuf,
    iu: PathBuf,
    root_dir: PathBuf,
    require_confinement: bool,
) -> Result<ProcessConfig, String> {
    let confinement = ih2_agent::wasm_jail::probe();
    if require_confinement && (confinement.landlock_abi.is_none() || !confinement.seccomp) {
        return Err(
            "--require-wasm-confinement: Landlock (Linux 5.13+) and seccomp-bpf (x86_64/aarch64) \
             are required on this host"
                .to_string(),
        );
    }
    for (what, path) in [("guest agent", &agent), ("iu", &iu)] {
        if !path.is_file() {
            return Err(format!(
                "--backend wasm: {what} {} does not exist or is not a file",
                path.display()
            ));
        }
    }
    let head = std::fs::read(&agent)
        .map_err(|e| format!("--backend wasm: guest agent {}: {e}", agent.display()))?;
    if !is_aarch64_elf(&head) {
        return Err(format!(
            "--backend wasm: guest agent {} is not an aarch64 ELF executable: a wasm machine's \
             guest runs aarch64 Linux (build it with --target aarch64-unknown-linux-musl)",
            agent.display()
        ));
    }
    let agent = std::fs::canonicalize(&agent)
        .map_err(|e| format!("--backend wasm: guest agent {}: {e}", agent.display()))?;
    let iu = std::fs::canonicalize(&iu)
        .map_err(|e| format!("--backend wasm: iu {}: {e}", iu.display()))?;
    std::fs::create_dir_all(root_dir.join("sandboxes"))
        .map_err(|e| format!("{}: {e}", root_dir.join("sandboxes").display()))?;
    let root_dir =
        std::fs::canonicalize(&root_dir).map_err(|e| format!("{}: {e}", root_dir.display()))?;
    let cache_dir = root_dir.join("cache");
    make_owner_only_dir(&cache_dir)?;
    let run_root = run_root_for(&root_dir, ih2_agent::wasm_guest::CONTROL_NAME)?;
    let confinement_summary = confinement.summary();
    if confinement.landlock_abi.is_none() || !confinement.seccomp {
        tracing::warn!(
            "--backend wasm: {confinement_summary}; pass --require-wasm-confinement to refuse \
             startup without full Landlock + seccomp confinement"
        );
    }
    Ok(ProcessConfig {
        build_proxy_port: None,
        agent,
        root_dir,
        run_root,
        binds: Vec::new(),
        enforce_memory: false,
        enforce_cpu: false,
        disk_bytes: None,
        disk_hold: DiskHold::Measured,
        id_range: None,
        wasm: Some(WasmMachines {
            iu,
            cache_dir,
            require_confinement,
            confinement_summary,
            compiled_kernels: Arc::new(parking_lot::Mutex::new(HashSet::new())),
        }),
    })
}

/// Non-Linux hosts: `iu` runs on macOS too, but this backend is Linux's for
/// now, as the process backend's paths it shares are.
#[cfg(not(target_os = "linux"))]
pub(crate) fn init_wasm(
    _agent: PathBuf,
    _iu: PathBuf,
    _root_dir: PathBuf,
    _require_confinement: bool,
) -> Result<ProcessConfig, String> {
    Err("--backend wasm requires Linux".to_string())
}

/// A directory for per-sandbox socket directories under which
/// `<dir>/<32-char-id>/<socket>` fits `sun_path`: `<root_dir>/run`, or a
/// short one in `temp_dir()` when `root_dir` is deeply nested.
#[cfg(target_os = "linux")]
fn run_root_for(root_dir: &Path, socket: &str) -> Result<PathBuf, String> {
    let worst = |dir: &Path| {
        dir.join("00000000000000000000000000000000")
            .join(socket)
            .as_os_str()
            .len()
    };
    let candidate = root_dir.join("run");
    let run_root = if worst(&candidate) < MAX_UNIX_PATH {
        candidate
    } else {
        std::env::temp_dir().join(format!("ih2-p-{}", std::process::id()))
    };
    make_owner_only_dir(&run_root)?;
    let run_root =
        std::fs::canonicalize(&run_root).map_err(|e| format!("{}: {e}", run_root.display()))?;
    if worst(&run_root) >= MAX_UNIX_PATH {
        return Err(format!(
            "socket run directory {} is too long for Unix socket paths",
            run_root.display()
        ));
    }
    Ok(run_root)
}

/// Parse one `--process-bind HOST:INSIDE` specification (always read-only).
pub(crate) fn parse_bind(spec: &str) -> Result<Bind, String> {
    let (host, inside) = spec
        .split_once(':')
        .ok_or_else(|| format!("--process-bind takes HOST:INSIDE, not {spec:?}"))?;
    // Linux paths, whatever this was compiled for: the backend runs only on
    // Linux, and `Path::is_absolute` on Windows would demand a drive letter.
    if !host.starts_with('/') || !inside.starts_with('/') {
        return Err(format!(
            "--process-bind {spec:?}: both HOST and INSIDE must be absolute paths"
        ));
    }
    Ok(Bind {
        host: PathBuf::from(host),
        inside: PathBuf::from(inside),
        writable: false,
    })
}

/// Probe host capabilities and prepare directories for `--backend process`.
#[cfg(target_os = "linux")]
pub(crate) fn init(
    agent: PathBuf,
    root_dir: PathBuf,
    binds: Vec<Bind>,
    disk_bytes: Option<u64>,
    disk_fuse: bool,
    ids: bool,
) -> Result<ProcessConfig, String> {
    use ih2_sandbox::{Control, ProcessSandbox, Sandbox};

    if !agent.is_file() {
        return Err(format!(
            "--backend process: guest agent {} does not exist or is not a file",
            agent.display()
        ));
    }
    let agent = std::fs::canonicalize(&agent)
        .map_err(|e| format!("--backend process: guest agent {}: {e}", agent.display()))?;

    let controls = ProcessSandbox::new().controls();
    for required in [
        Control::FilesystemIsolation,
        Control::ProcessIsolation,
        Control::NetworkIsolation,
        Control::NoNewPrivileges,
    ] {
        if !controls.enforces(required) {
            return Err(format!(
                "--backend process: this host does not enforce {required} (unprivileged user \
                 namespaces and overlayfs are required)"
            ));
        }
    }
    // Every sandbox refuses ih2_agent::process_guest::DENIED_SYSCALLS with a
    // seccomp filter; said here, not at the first create.
    if !controls.enforces(Control::SyscallShield) {
        return Err(format!(
            "--backend process: this host cannot install a seccomp filter ({}); Linux 5.5 or \
             later with seccomp is required",
            controls
                .reason(Control::SyscallShield)
                .unwrap_or("no reason given")
        ));
    }
    let enforce_memory = controls.enforces(Control::Memory);
    let enforce_cpu = controls.enforces(Control::CpuRate);

    std::fs::create_dir_all(root_dir.join("images"))
        .map_err(|e| format!("{}: {e}", root_dir.join("images").display()))?;
    std::fs::create_dir_all(root_dir.join("sandboxes"))
        .map_err(|e| format!("{}: {e}", root_dir.join("sandboxes").display()))?;
    let root_dir =
        std::fs::canonicalize(&root_dir).map_err(|e| format!("{}: {e}", root_dir.display()))?;
    let agent = install_agent(&agent, &root_dir)?;

    let run_root = run_root_for(&root_dir, ih2_agent::process_guest::SOCKET_NAME)
        .map_err(|e| format!("--backend process: {e}"))?;

    let disk_hold = match disk_bytes {
        None => DiskHold::Measured,
        Some(bytes) => disk_hold_for(&root_dir, bytes, disk_fuse),
    };

    let id_range = if ids {
        users_beyond_root(&root_dir)
    } else {
        None
    };

    Ok(ProcessConfig {
        build_proxy_port: None,
        agent,
        root_dir,
        run_root,
        binds,
        enforce_memory,
        enforce_cpu,
        disk_bytes,
        disk_hold,
        id_range,
        wasm: None,
    })
}

/// The best way this host has to hold each sandbox to `bytes` of disk, found
/// by trying each, and said. `fuse`: whether `ih2_quotafs` may be one.
#[cfg(target_os = "linux")]
fn disk_hold_for(root_dir: &Path, bytes: u64, fuse: bool) -> DiskHold {
    let image = match crate::disk_image::rehearse(root_dir) {
        Ok(()) => {
            eprintln!(
                "ih2-sandboxd: --process-disk-mb: each sandbox writes to an ext4 image of {} MiB; \
                 a write past it fails with ENOSPC",
                bytes >> 20
            );
            return DiskHold::Image;
        }
        Err(e) => e,
    };
    let rehearsed = if fuse {
        rehearse_quotafs(root_dir)
    } else {
        Err("not with --process-disk-fuse off".to_string())
    };
    let quotafs = match rehearsed {
        Ok(()) => {
            eprintln!(
                "ih2-sandboxd: --process-disk-mb: each sandbox writes through a file system that \
                 holds it to {} MiB; a write past it fails with ENOSPC",
                bytes >> 20
            );
            return DiskHold::Quotafs;
        }
        Err(e) => e,
    };
    eprintln!(
        "ih2-sandboxd: --process-disk-mb: measured every {} s, not enforced by the kernel \
         (an image of its own: {image}; a capped file system: {quotafs})",
        crate::disk_cap::SWEEP_EVERY.as_secs()
    );
    DiskHold::Measured
}

/// Threads serving each sandbox's capped file system. More than one lets a
/// sandbox's writes and reads overlap; each is mostly asleep.
#[cfg(target_os = "linux")]
const QUOTAFS_THREADS: usize = 4;

/// A sandbox's writable layer on `ih2_quotafs`, served from this daemon and
/// held to `bytes`: its backing tree is `<base>/quota`, mounted inside the
/// sandbox at `<base>/mnt`. Returns overlayfs's `changes` and `work` as the
/// host sees them, and what the sandbox's process mounts.
///
/// The session's threads are left to serve: they end once the sandbox's
/// last process exits and the mount with it, or once the sandbox's spec is
/// dropped if it never mounted.
#[cfg(target_os = "linux")]
fn quotafs_layer(
    base: &Path,
    bytes: u64,
) -> Result<(PathBuf, PathBuf, ih2_sandbox::UpperMount), String> {
    let backing = base.join("quota");
    let target = base.join("mnt");
    // overlayfs wants a clean `work/` on each mount; cleared before the
    // session counts what the tree holds.
    let _ = remove_tree_best_effort(&backing.join(ih2_quotafs::WORK));
    ih2_quotafs::prepare(&backing).map_err(|e| format!("preparing {}: {e}", backing.display()))?;
    std::fs::create_dir_all(&target).map_err(|e| format!("creating {}: {e}", target.display()))?;
    let (_session, mounter) =
        ih2_quotafs::Session::start(&backing, &target, bytes, QUOTAFS_THREADS)
            .map_err(|e| format!("serving {}: {e}", backing.display()))?;
    let upper = ih2_sandbox::UpperMount {
        upper_dir: target.join(ih2_quotafs::UPPER),
        work_dir: target.join(ih2_quotafs::WORK),
        target,
        mount: Arc::new(move || mounter.mount()),
    };
    Ok((
        backing.join(ih2_quotafs::UPPER),
        backing.join(ih2_quotafs::WORK),
        upper,
    ))
}

/// Mount `ih2_quotafs` under overlayfs in a sandbox once, as every sandbox
/// would, and see a write arrive in its backing tree.
#[cfg(target_os = "linux")]
fn rehearse_quotafs(root_dir: &Path) -> Result<(), String> {
    use ih2_sandbox::{
        FilesystemPolicy, NetworkPolicy, ProcessSandbox, Sandbox, SandboxCommand, SandboxSpec,
    };
    let scratch = root_dir.join(".quotafs-rehearsal");
    let _ = remove_tree_best_effort(&scratch);
    let rehearse = || -> Result<(), String> {
        let image = scratch.join("image");
        std::fs::create_dir_all(&image).map_err(|e| format!("{}: {e}", image.display()))?;
        let (changes, work, upper) = quotafs_layer(&scratch, 16 << 20)?;
        // A shell, from the host's own directories, read-only.
        let binds = ["/usr", "/bin", "/lib", "/lib64", "/sbin"]
            .into_iter()
            .filter(|dir| Path::new(dir).exists())
            .map(|dir| Bind {
                host: dir.into(),
                inside: dir.into(),
                writable: false,
            })
            .collect();
        let spec = SandboxSpec {
            filesystem: FilesystemPolicy::Layered {
                image,
                changes: changes.clone(),
                work,
                binds,
                upper: Some(upper),
            },
            isolate_processes: true,
            no_new_privileges: true,
            network: NetworkPolicy::Denied,
            wall_clock: Some(std::time::Duration::from_secs(30)),
            ..SandboxSpec::default()
        };
        let out = ProcessSandbox::new()
            .run(
                &SandboxCommand::new("/bin/sh").args(["-c", "echo written >/rehearsal"]),
                &spec,
            )
            .map_err(|e| e.to_string())?;
        if !out.succeeded() {
            return Err(format!(
                "a rehearsal sandbox failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        // Through the server, and so in its backing tree.
        match std::fs::read(changes.join("rehearsal")) {
            Ok(written) if written == b"written\n" => Ok(()),
            Ok(other) => Err(format!(
                "the rehearsal's file holds {:?}",
                String::from_utf8_lossy(&other)
            )),
            Err(e) => Err(format!(
                "the rehearsal's file is not in its backing tree: {e}"
            )),
        }
    };
    let result = rehearse();
    let _ = remove_tree_best_effort(&scratch);
    result
}

/// The range `/etc/subuid` and `/etc/subgid` give this user, once a sandbox
/// has been seen to get it and what one leaves behind to be removed: `None`,
/// said why, otherwise.
#[cfg(target_os = "linux")]
fn users_beyond_root(root_dir: &Path) -> Option<ih2_sandbox::IdRange> {
    use ih2_sandbox::{
        IdRange, NetworkPolicy, ProcessSandbox, Sandbox, SandboxCommand, SandboxSpec,
    };
    let Some(range) = IdRange::of_current_user() else {
        eprintln!(
            "ih2-sandboxd: /etc/subuid and /etc/subgid give this user no range; a sandbox has \
             one user, root"
        );
        return None;
    };
    let scratch = root_dir.join(".ids-rehearsal");
    let rehearse = || -> Result<(), String> {
        std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
        let line = format!(
            "cat /proc/self/uid_map && mkdir {dir}/made && chown 1:1 {dir}/made && \
             chmod 700 {dir}/made && touch {dir}/made/file",
            dir = scratch.display()
        );
        let spec = SandboxSpec {
            isolate_processes: true,
            network: NetworkPolicy::Denied,
            id_range: Some(range),
            wall_clock: Some(std::time::Duration::from_secs(30)),
            ..SandboxSpec::default()
        };
        let out = ProcessSandbox::new()
            .run(&SandboxCommand::new("/bin/sh").args(["-c", &line]), &spec)
            .map_err(|e| e.to_string())?;
        let maps = String::from_utf8_lossy(&out.stdout).lines().count();
        if !out.succeeded() || maps != 2 {
            return Err(format!(
                "a rehearsal sandbox {} with {maps} uid map lines: {}",
                if out.succeeded() { "ran" } else { "failed" },
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        ih2_sandbox::process::remove_mapped_tree(&scratch, range).map_err(|e| e.to_string())
    };
    match rehearse() {
        Ok(()) => {
            eprintln!(
                "ih2-sandboxd: each sandbox has {} users beyond root, host ids {}.. (uids) and \
                 {}.. (gids)",
                range.count, range.uid_start, range.gid_start
            );
            Some(range)
        }
        Err(e) => {
            let _ = ih2_sandbox::process::remove_mapped_tree(&scratch, range);
            let _ = remove_tree_best_effort(&scratch);
            eprintln!("ih2-sandboxd: a sandbox has one user, root: its other users failed ({e})");
            None
        }
    }
}

/// Copy the guest agent into `root_dir` and return the copy, which every
/// sandbox runs.
///
/// The agent is started inside each sandbox's user namespace, where only
/// the daemon's own uid is mapped. There even root cannot pass a directory
/// another user owns and keeps closed (a `0750` home holding a build), so
/// an agent left there fails with `EACCES`. A copy in the daemon's own
/// directory is always reachable, and does not change under running
/// sandboxes if the original is rebuilt.
#[cfg(target_os = "linux")]
fn install_agent(agent: &Path, root_dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;

    let dir = root_dir.join("agent");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let copy = dir.join("ih2-guest-agentd");
    let staged = dir.join(format!(".ih2-guest-agentd.{}", std::process::id()));
    std::fs::copy(agent, &staged).map_err(|e| {
        format!(
            "--backend process: copying the guest agent {} to {}: {e}",
            agent.display(),
            staged.display()
        )
    })?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
        .and_then(|()| std::fs::rename(&staged, &copy))
        .map_err(|e| {
            let _ = std::fs::remove_file(&staged);
            format!(
                "--backend process: installing the guest agent at {}: {e}",
                copy.display()
            )
        })?;
    Ok(copy)
}

/// Set on the daemon once it has re-executed itself in a systemd scope, so
/// the new image does not try again.
#[cfg(target_os = "linux")]
pub(crate) const IN_SCOPE_ENV: &str = "IH2_SANDBOXD_IN_SCOPE";

/// The `systemd-run` arguments that make a transient scope delegated to the
/// caller, and the manager that would own it: the system's for root, the
/// user's own otherwise.
#[cfg(target_os = "linux")]
fn scope_command() -> std::process::Command {
    use std::os::unix::fs::MetadataExt;

    let root = std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0);
    let mut cmd = std::process::Command::new("systemd-run");
    if !root {
        cmd.arg("--user");
    }
    cmd.args(["--scope", "--quiet", "--collect", "-p", "Delegate=yes"]);
    cmd
}

/// Without a delegated cgroup the process backend enforces no memory,
/// process-count or CPU limit. systemd will delegate one to any user it runs
/// a manager for: if this daemon has none, re-execute it in a transient
/// scope with `Delegate=yes` (`systemd-run --scope`, which keeps this
/// process's pid, arguments, environment and descriptors). Returns when
/// there is nothing to do or it cannot be done, saying which.
///
/// Call it before anything is bound or spawned: on success it does not
/// return.
#[cfg(target_os = "linux")]
pub(crate) fn enter_delegated_scope() {
    use ih2_sandbox::{Control, ProcessSandbox, Sandbox};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    if std::env::var_os(IN_SCOPE_ENV).is_some() {
        let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        eprintln!(
            "ih2-sandboxd: in a delegated systemd scope ({})",
            cgroup.trim().trim_start_matches("0::")
        );
        return;
    }
    let controls = ProcessSandbox::new().controls();
    if [Control::Memory, Control::ProcessCount, Control::CpuRate]
        .into_iter()
        .all(|c| controls.enforces(c))
    {
        return;
    }

    // Ask for one first: a failed exec could not fall back.
    let made = scope_command()
        .args(["--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        eprintln!(
            "ih2-sandboxd: no delegated cgroup, and systemd-run could not make one (is a \
             systemd manager running for this user? `loginctl enable-linger` starts one); \
             sandboxes will run without memory, process-count or CPU limits"
        );
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("ih2-sandboxd: cannot find this executable to re-run in a scope: {e}");
            return;
        }
    };
    let err = scope_command()
        .arg("--")
        .arg(exe)
        .args(std::env::args_os().skip(1))
        .env(IN_SCOPE_ENV, "1")
        .exec();
    eprintln!("ih2-sandboxd: could not re-execute in a systemd scope: {err}");
}

/// Non-Linux hosts have no cgroups to delegate.
#[cfg(not(target_os = "linux"))]
pub(crate) fn enter_delegated_scope() {}

/// Non-Linux hosts cannot run Linux namespaces and overlayfs.
#[cfg(not(target_os = "linux"))]
pub(crate) fn init(
    _agent: PathBuf,
    _root_dir: PathBuf,
    _binds: Vec<Bind>,
    _disk_bytes: Option<u64>,
    _disk_fuse: bool,
    _ids: bool,
) -> Result<ProcessConfig, String> {
    Err("--backend process requires Linux (namespaces and overlayfs)".to_string())
}

/// Per-sandbox persistent directory (`changes/` + `work/`).
pub(crate) fn sandbox_dir(cfg: &ProcessConfig, sandbox_id: &str) -> PathBuf {
    cfg.root_dir.join("sandboxes").join(sandbox_id)
}

/// Allocate a fresh, short per-launch socket directory under `cfg.run_root`
/// for a wasm machine so concurrent instances for the same sandbox (such as
/// an in-place checkpoint restore or a temporary checkpoint-file reader)
/// never collide on `vsock.sock`, `control.sock`, or `net.sock`.
pub(crate) fn next_wasm_run_dir(cfg: &ProcessConfig) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    cfg.run_root.join(format!("w-{seq}"))
}

/// Start a [`ProcessGuest`](ih2_agent::process_guest::ProcessGuest) over `image_dir` and the sandbox's persistent
/// `changes/` directory, wait until its agent answers, and wrap it as an
/// [`AgentVM`].
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_sandbox(
    cfg: &ProcessConfig,
    sandbox_id: &str,
    image_dir: &Path,
    cpus: u32,
    memory_mb: u64,
    ready_timeout: Duration,
    net: Option<&Path>,
    restore: Option<&Path>,
    disk: Option<&Path>,
    run_dir: Option<&Path>,
    initrd_extra: Option<&Path>,
) -> Result<AgentVM, String> {
    use ih2_agent::process_guest::{ProcessGuest, ProcessGuestConfig};
    use ih2_agent::CapabilitySet;
    use ih2_sandbox::NetworkPolicy;

    if let Some(wasm) = &cfg.wasm {
        return start_wasm_machine(
            cfg,
            wasm,
            image_dir,
            memory_mb,
            ready_timeout,
            net,
            restore,
            disk,
            run_dir,
            initrd_extra,
        )
        .await;
    }
    if net.is_some() {
        return Err("a process sandbox has no network device to connect".to_string());
    }
    if disk.is_some() {
        return Err("a process sandbox has no block device to attach a disk to".to_string());
    }
    if restore.is_some() {
        return Err("a process sandbox has no memory image to restore".to_string());
    }
    let base = sandbox_dir(cfg, sandbox_id);
    let disk_bytes = cfg.disk_bytes;
    let disk_hold = cfg.disk_hold;
    let run_dir = cfg.run_root.join(sandbox_id);
    let image = image_dir.to_path_buf();
    let agent = cfg.agent.clone();
    let binds = cfg.binds.clone();
    let proxy = cfg.build_proxy_port;
    // Where nothing refuses the write past the cap, no one file is let past it.
    let max_file_bytes = cfg.disk_bytes.filter(|_| disk_hold == DiskHold::Measured);
    let memory_bytes = memory_mb.saturating_mul(1024 * 1024);
    let enforced_memory = cfg.enforce_memory.then_some(memory_bytes);
    let enforced_cpu = cfg.enforce_cpu.then_some(cpus.max(1).saturating_mul(1000));
    let id_range = cfg.id_range;

    tokio::task::spawn_blocking(move || {
        // The writable layer: the sandbox's own directory, its own disk, or
        // its own capped file system.
        let (changes, work, upper) = match (disk_hold, disk_bytes) {
            (DiskHold::Quotafs, Some(bytes)) => {
                let (changes, work, upper) = quotafs_layer(&base, bytes)?;
                (changes, work, Some(upper))
            }
            (hold, bytes) => {
                let layer = match bytes.filter(|_| hold == DiskHold::Image) {
                    Some(bytes) => crate::disk_image::mount(&base, bytes)?,
                    None => base,
                };
                let changes = layer.join("changes");
                let work = layer.join("work");
                // Ensure directories exist without clearing existing `changes/` on resume.
                std::fs::create_dir_all(&changes)
                    .map_err(|e| format!("creating {}: {e}", changes.display()))?;
                // overlayfs wants a clean `work/` on each mount (stale entries left by a
                // sudden stop can make mount fail).
                let _ = remove_tree_best_effort(&work);
                std::fs::create_dir_all(&work)
                    .map_err(|e| format!("creating {}: {e}", work.display()))?;
                (changes, work, None)
            }
        };
        make_owner_only_dir(&run_dir)?;

        let mut config = ProcessGuestConfig::new(image, changes, work, agent, run_dir);
        config.binds = binds;
        config.network = proxy.map_or(NetworkPolicy::Denied, |port| NetworkPolicy::Proxy { port });
        config.memory_bytes = enforced_memory;
        config.max_file_bytes = max_file_bytes;
        config.cpu_millicores = enforced_cpu;
        config.id_range = id_range;
        config.upper = upper;

        let guest = ProcessGuest::start(&config).map_err(|e| format!("starting sandbox: {e}"))?;
        if let Err(e) = guest.wait_ready(ready_timeout) {
            let _ = guest.stop();
            return Err(format!("guest never became ready: {e}"));
        }
        Ok(AgentVM::from_process(
            guest,
            CapabilitySet::all(),
            cpus,
            memory_bytes,
        ))
    })
    .await
    .map_err(|e| format!("starting process sandbox task failed: {e}"))?
}

/// Ensure `kernel` is already compiled into `wasm.cache_dir` via a trusted,
/// diskless, networkless `iu` invocation before any untrusted guest runs, so
/// every untrusted `iu` sandbox and machine can mount `cache_dir` strictly
/// read-only in Landlock (preventing `.cwasm` cache poisoning).
#[cfg(target_os = "linux")]
fn ensure_wasm_kernel_compiled(wasm: &WasmMachines, kernel: &Path) -> Result<(), String> {
    use ih2_agent::wasm_jail::{spawn_confined, WasmConfinement, WasmJail};
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let canonical = std::fs::canonicalize(kernel).unwrap_or_else(|_| kernel.to_path_buf());
    let mut compiled = wasm.compiled_kernels.lock();
    if compiled.contains(&canonical) {
        return Ok(());
    }
    let confinement = if wasm.require_confinement {
        WasmConfinement::Strict
    } else {
        WasmConfinement::Auto
    };
    let mut cmd = Command::new(&wasm.iu);
    cmd.env_clear()
        .arg("run")
        .arg(&canonical)
        .arg("--mem")
        .arg("64")
        .arg("--cmdline")
        .arg("console=hvc0 rdinit=/bin/true")
        .env("IU_CACHE", &wasm.cache_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let jail = WasmJail {
        iu: wasm.iu.clone(),
        kernel: canonical.clone(),
        initrd_extra: None,
        restore: None,
        run_dir: None,
        net: None,
        cache_dir: Some(wasm.cache_dir.clone()),
        cache_read_only: false,
        disks: Vec::new(),
    };
    let mut child = spawn_confined(cmd, Some(&jail), confinement).map_err(|e| {
        format!(
            "precompiling wasm kernel {} with {}: {e}",
            canonical.display(),
            wasm.iu.display()
        )
    })?;
    let mut err_reader = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = String::new();
        if let Some(mut r) = err_reader.take() {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let log = stderr_thread.join().unwrap_or_default();
                    return Err(format!(
                        "precompiling wasm kernel {} timed out after 60 s: {}",
                        canonical.display(),
                        log.trim()
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "waiting for wasm kernel precompile {}: {e}",
                    canonical.display()
                ));
            }
        }
    }
    let log = stderr_thread.join().unwrap_or_default();
    if !log.contains("compiled and instantiated")
        && !log.contains("kernel Cached")
        && !log.contains("kernel Compiled")
    {
        return Err(format!(
            "precompiling wasm kernel {} failed: {}",
            canonical.display(),
            log.trim()
        ));
    }
    compiled.insert(canonical);
    Ok(())
}

/// Start a wasm machine of the kernel `kernel` (a template's `.wasm`), wait
/// until its agent answers, and wrap it as an [`AgentVM`]. One vCPU. With
/// `net`, its `eth0` is that socket, which something already listens on.
/// With `restore`, it starts from that image, which a pause, fork, checkpoint,
/// or snapshot wrote, instead of booting. With `disk`, that file is its
/// writable disk, `/dev/wda`.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn start_wasm_machine(
    cfg: &ProcessConfig,
    wasm: &WasmMachines,
    kernel: &Path,
    memory_mb: u64,
    ready_timeout: Duration,
    net: Option<&Path>,
    restore: Option<&Path>,
    disk: Option<&Path>,
    run_dir: Option<&Path>,
    initrd_extra: Option<&Path>,
) -> Result<AgentVM, String> {
    use ih2_agent::wasm_guest::{WasmGuest, WasmGuestConfig};
    use ih2_agent::wasm_jail::WasmConfinement;
    use ih2_agent::CapabilitySet;

    let run_dir = run_dir.map_or_else(|| next_wasm_run_dir(cfg), Path::to_path_buf);
    let mut config = WasmGuestConfig::new(&wasm.iu, kernel, &cfg.agent, run_dir);
    config.memory_mib = u32::try_from(memory_mb).unwrap_or(u32::MAX);
    config.cache_dir = Some(wasm.cache_dir.clone());
    config.cache_read_only = true;
    config.confinement = if wasm.require_confinement {
        WasmConfinement::Strict
    } else {
        WasmConfinement::Auto
    };
    config.net = net.map(Path::to_path_buf);
    config.restore = restore.map(Path::to_path_buf);
    config.disks = disk.map(Path::to_path_buf).into_iter().collect();
    if let Some(extra) = initrd_extra {
        config.initrd_extra = Some(extra.to_path_buf());
        config.cmdline = Some(crate::initramfs::WASM_OCI_CMDLINE.to_string());
    }
    let wasm = wasm.clone();
    let memory_bytes = memory_mb.saturating_mul(1024 * 1024);
    tokio::task::spawn_blocking(move || {
        ensure_wasm_kernel_compiled(&wasm, &config.kernel)?;
        let guest = WasmGuest::start(&config).map_err(|e| format!("starting wasm machine: {e}"))?;
        if let Err(e) = guest.wait_ready(ready_timeout) {
            let _ = guest.stop();
            return Err(format!("wasm machine never became ready: {e}"));
        }
        Ok(AgentVM::from_wasm(
            guest,
            CapabilitySet::all(),
            memory_bytes,
        ))
    })
    .await
    .map_err(|e| format!("starting wasm machine task failed: {e}"))?
}

/// Write (atomically) the tiny `machine-init.cpio` archive used to boot every
/// persistent wasm machine from its ext4 root disk (`/dev/wda`).
#[cfg(target_os = "linux")]
pub(crate) fn ensure_wasm_machine_init(cfg: &ProcessConfig) -> Result<PathBuf, String> {
    let bytes = crate::initramfs::build_wasm_machine_init()?;
    let target = cfg.root_dir.join("machine-init.cpio");
    let tmp = cfg.root_dir.join(format!(
        ".machine-init-{}.cpio",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("installing {}: {e}", target.display())
    })?;
    Ok(target)
}

/// Seed a freshly formatted ext4 `disk` with the bundled initramfs of `kernel`
/// and `cfg.agent` by running `iu` once with [`crate::initramfs::build_wasm_seed_init`].
#[cfg(target_os = "linux")]
pub(crate) fn seed_wasm_root_disk(
    cfg: &ProcessConfig,
    kernel: &Path,
    disk: &Path,
) -> Result<(), String> {
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let wasm = cfg
        .wasm
        .as_ref()
        .ok_or_else(|| "seeding a wasm machine disk requires --backend wasm".to_string())?;
    ensure_wasm_kernel_compiled(wasm, kernel)?;
    let agent = std::fs::read(&cfg.agent)
        .map_err(|e| format!("reading guest agent {}: {e}", cfg.agent.display()))?;
    let cpio = crate::initramfs::build_wasm_seed_init(&agent)?;
    let run_dir = next_wasm_run_dir(cfg);
    make_owner_only_dir(&run_dir)?;
    let seed_cpio = run_dir.join("seed.cpio");
    let log_path = run_dir.join("seed.log");
    let result = (|| -> Result<(), String> {
        use ih2_agent::wasm_jail::{spawn_confined, WasmConfinement, WasmJail};
        std::fs::write(&seed_cpio, &cpio)
            .map_err(|e| format!("writing {}: {e}", seed_cpio.display()))?;
        let log_out = std::fs::File::create(&log_path)
            .map_err(|e| format!("creating {}: {e}", log_path.display()))?;
        let log_err = log_out
            .try_clone()
            .map_err(|e| format!("cloning {}: {e}", log_path.display()))?;
        let mut cmd = Command::new(&wasm.iu);
        cmd.env_clear()
            .arg("run")
            .arg(kernel)
            .arg("--mem")
            .arg("256")
            .arg("--disk")
            .arg(disk)
            .arg("--initrd-append")
            .arg(&seed_cpio)
            .arg("--cmdline")
            .arg(crate::initramfs::WASM_SEED_CMDLINE)
            .env("IU_CACHE", &wasm.cache_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));
        let jail = WasmJail {
            iu: wasm.iu.clone(),
            kernel: kernel.to_path_buf(),
            initrd_extra: Some(seed_cpio.clone()),
            restore: None,
            run_dir: Some(run_dir.clone()),
            net: None,
            cache_dir: Some(wasm.cache_dir.clone()),
            cache_read_only: true,
            disks: vec![disk.to_path_buf()],
        };
        let confinement = if wasm.require_confinement {
            WasmConfinement::Strict
        } else {
            WasmConfinement::Auto
        };
        let mut child = spawn_confined(cmd, Some(&jail), confinement)
            .map_err(|e| format!("starting {} to seed root disk: {e}", wasm.iu.display()))?;
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                        return Err(format!(
                            "seeding the wasm machine's root disk timed out after 60 s: {}",
                            log.trim()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("waiting for iu while seeding root disk: {e}"));
                }
            }
        };
        if !status.success() {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            return Err(format!(
                "seeding the wasm machine's root disk failed ({status}): {}",
                log.trim()
            ));
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&run_dir);
    result
}

/// Boot a persistent wasm machine from its ext4 root disk `disk` (`/dev/wda`)
/// and wrap it as an [`AgentVM`].
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_wasm_machine_from_disk(
    cfg: &ProcessConfig,
    kernel: &Path,
    disk: &Path,
    memory_mb: u64,
    ready_timeout: Duration,
    net: Option<&Path>,
    run_dir: Option<&Path>,
) -> Result<AgentVM, String> {
    use ih2_agent::wasm_guest::{WasmGuest, WasmGuestConfig};
    use ih2_agent::wasm_jail::WasmConfinement;
    use ih2_agent::CapabilitySet;

    let wasm = cfg
        .wasm
        .as_ref()
        .ok_or_else(|| "starting a wasm machine requires --backend wasm".to_string())?;
    let init_cpio = ensure_wasm_machine_init(cfg)?;
    let run_dir = run_dir.map_or_else(|| next_wasm_run_dir(cfg), Path::to_path_buf);
    let mut config = WasmGuestConfig::new(&wasm.iu, kernel, &cfg.agent, run_dir);
    config.memory_mib = u32::try_from(memory_mb).unwrap_or(u32::MAX);
    config.cache_dir = Some(wasm.cache_dir.clone());
    config.cache_read_only = true;
    config.confinement = if wasm.require_confinement {
        WasmConfinement::Strict
    } else {
        WasmConfinement::Auto
    };
    config.net = net.map(Path::to_path_buf);
    config.disks = vec![disk.to_path_buf()];
    config.initrd_extra = Some(init_cpio);
    config.cmdline = Some(crate::initramfs::WASM_MACHINE_CMDLINE.to_string());
    let wasm = wasm.clone();
    let memory_bytes = memory_mb.saturating_mul(1024 * 1024);
    tokio::task::spawn_blocking(move || {
        ensure_wasm_kernel_compiled(&wasm, &config.kernel)?;
        let guest = WasmGuest::start(&config).map_err(|e| format!("starting wasm machine: {e}"))?;
        if let Err(e) = guest.wait_ready(ready_timeout) {
            let _ = guest.stop();
            return Err(format!("wasm machine never became ready: {e}"));
        }
        Ok(AgentVM::from_wasm(
            guest,
            CapabilitySet::all(),
            memory_bytes,
        ))
    })
    .await
    .map_err(|e| format!("starting wasm machine task failed: {e}"))?
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_sandbox(
    _cfg: &ProcessConfig,
    _sandbox_id: &str,
    _image_dir: &Path,
    _cpus: u32,
    _memory_mb: u64,
    _ready_timeout: Duration,
    _net: Option<&Path>,
    _restore: Option<&Path>,
    _disk: Option<&Path>,
    _run_dir: Option<&Path>,
    _initrd_extra: Option<&Path>,
) -> Result<AgentVM, String> {
    Err("--backend process requires Linux".to_string())
}

/// A paused wasm machine's memory image, in its sandbox's directory.
#[cfg(target_os = "linux")]
const MEMORY_IMAGE: &str = "memory.iusnap";

/// Write a running wasm machine's memory to `image` (in an owner-only parent
/// directory) and stop it: used for pausing and pre-warming base templates.
/// Returns what `iu` said it wrote. On an error, any partial `image` is
/// removed and the machine stays running unless it had already ended.
#[cfg(target_os = "linux")]
pub(crate) async fn save_wasm_and_stop(vm: &AgentVM, image: &Path) -> Result<String, String> {
    if let Some(parent) = image.parent() {
        make_owner_only_dir(parent)?;
    }
    let _ = std::fs::remove_file(image);
    match vm.save_and_stop(image).await {
        Ok(written) => Ok(written),
        Err(e) => {
            let _ = std::fs::remove_file(image);
            Err(format!("saving the wasm machine's memory: {e}"))
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn save_wasm_and_stop(_vm: &AgentVM, _image: &Path) -> Result<String, String> {
    Err("--backend wasm requires Linux".to_string())
}

/// Pause a wasm machine: write its memory to an image in the sandbox's own
/// directory (owner-only) and stop it. Returns the image, which
/// [`start_sandbox`] restores from, and what `iu` said it wrote.
///
/// On an error the machine is running as it was, unless it had ended.
#[cfg(target_os = "linux")]
pub(crate) async fn save_wasm_machine(
    cfg: &ProcessConfig,
    sandbox_id: &str,
    vm: &AgentVM,
) -> Result<(PathBuf, String), String> {
    let dir = sandbox_dir(cfg, sandbox_id);
    make_owner_only_dir(&dir)?;
    let image = dir.join(MEMORY_IMAGE);
    let written = save_wasm_and_stop(vm, &image).await?;
    Ok((image, written))
}

/// Write a running wasm machine's memory to `image` (in an owner-only
/// parent directory) and let it run on: used for forks, checkpoints, and
/// named snapshots. Returns what `iu` said it wrote.
///
/// With `with_disk`, the machine's writable disk is copied beside `image`
/// at the exact moment memory is taken ([`checkpoint_disk`]). On an error,
/// any partial `image` and disk copy are removed.
#[cfg(target_os = "linux")]
pub(crate) async fn save_wasm_image(
    vm: &AgentVM,
    image: &Path,
    with_disk: bool,
) -> Result<String, String> {
    if let Some(parent) = image.parent() {
        make_owner_only_dir(parent)?;
    }
    match vm.save_running(image, with_disk).await {
        Ok(written) => Ok(written),
        Err(e) => {
            let _ = std::fs::remove_file(image);
            let _ = std::fs::remove_file(checkpoint_disk(image));
            Err(format!("saving the wasm machine's memory: {e}"))
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn save_wasm_image(
    _vm: &AgentVM,
    _image: &Path,
    _with_disk: bool,
) -> Result<String, String> {
    Err("--backend wasm requires Linux".to_string())
}

/// For a fork: write a running wasm machine's memory to a new image in its
/// sandbox's own directory (owner-only) and let it run on. Returns the
/// image, which every fork is restored from, and what `iu` said it wrote.
/// The caller removes the image once the forks have started: each maps it,
/// and a mapping outlives the name.
///
/// With `with_disk`, the machine's disk is copied beside the image at the
/// moment it is taken ([`ih2_agent::wasm_guest::disk_copy`] of index 0),
/// for the forks' own copies to be made from; the caller removes it.
#[cfg(target_os = "linux")]
pub(crate) async fn checkpoint_wasm_machine(
    cfg: &ProcessConfig,
    sandbox_id: &str,
    vm: &AgentVM,
    with_disk: bool,
) -> Result<(PathBuf, String), String> {
    let dir = sandbox_dir(cfg, sandbox_id);
    make_owner_only_dir(&dir)?;
    let image = dir.join(format!("fork-{}.iusnap", uuid::Uuid::new_v4().simple()));
    let written = save_wasm_image(vm, &image, with_disk).await?;
    Ok((image, written))
}

/// Where [`checkpoint_wasm_machine`] with a disk left the disk's copy.
#[cfg(target_os = "linux")]
pub(crate) fn checkpoint_disk(image: &Path) -> PathBuf {
    ih2_agent::wasm_guest::disk_copy(image, 0)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn checkpoint_disk(image: &Path) -> PathBuf {
    let mut name = image.as_os_str().to_owned();
    name.push(".wda");
    PathBuf::from(name)
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn checkpoint_wasm_machine(
    _cfg: &ProcessConfig,
    _sandbox_id: &str,
    _vm: &AgentVM,
    _with_disk: bool,
) -> Result<(PathBuf, String), String> {
    Err("--backend wasm requires Linux".to_string())
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn save_wasm_machine(
    _cfg: &ProcessConfig,
    _sandbox_id: &str,
    _vm: &AgentVM,
) -> Result<(PathBuf, String), String> {
    Err("--backend wasm requires Linux".to_string())
}

/// Remove a deleted or expired sandbox's `changes/`, `work/` and socket dir.
pub(crate) fn cleanup_sandbox(cfg: &ProcessConfig, sandbox_id: &str) {
    // Its own disk first, or the removal would empty a mounted filesystem.
    #[cfg(target_os = "linux")]
    if cfg.disk_hold == DiskHold::Image {
        crate::disk_image::unmount(&sandbox_dir(cfg, sandbox_id));
    }
    // What the sandbox's other users made, which this user cannot remove.
    #[cfg(target_os = "linux")]
    if let Some(range) = cfg.id_range {
        if let Err(e) =
            ih2_sandbox::process::remove_mapped_tree(&sandbox_dir(cfg, sandbox_id), range)
        {
            tracing::warn!("removing sandbox {sandbox_id}'s files as its users: {e}");
        }
    }
    let _ = remove_tree_best_effort(&sandbox_dir(cfg, sandbox_id));
    let _ = remove_tree_best_effort(&cfg.run_root.join(sandbox_id));
}

/// Safely unpack a pulled OCI [`Image`] into `<root_dir>/images/<name>-<tag>/`
/// so it can serve as a shared read-only `lowerdir` for overlayfs.
///
/// Atomically staged into a temporary directory and renamed into place.
/// Symlinks are resolved in memory first via [`crate::initramfs::through_links`]
/// so no write ever traverses a symlink, setuid/setgid bits are stripped, and
/// hard link targets are verified to stay within the image directory.
pub(crate) fn unpack_oci_image(
    cfg: &ProcessConfig,
    name: &str,
    digest_tag: &str,
    image: &Image,
) -> Result<PathBuf, String> {
    install_image(
        &cfg.root_dir.join("images"),
        &format!("{name}-{digest_tag}"),
        image,
    )
}

/// Host directory holding a sandbox's overlayfs upper layer (`changes`), if
/// directly inspectable on the host. Returns `None` if the directory does not
/// exist or uses a mounted loop image so callers fall back to reading via the
/// guest agent.
pub(crate) fn changes_dir(cfg: &ProcessConfig, sandbox_id: &str) -> Option<PathBuf> {
    let base = sandbox_dir(cfg, sandbox_id);
    let path = match (cfg.disk_hold, cfg.disk_bytes) {
        #[cfg(target_os = "linux")]
        (DiskHold::Quotafs, Some(_)) => base.join("quota").join(ih2_quotafs::UPPER),
        (DiskHold::Image, Some(_)) => return None,
        _ => base.join("changes"),
    };
    path.is_dir().then_some(path)
}

/// Create a fresh staging directory inside `<root_dir>/images/` for atomic
/// image publication.
pub(crate) fn stage_image_dir(cfg: &ProcessConfig) -> Result<PathBuf, String> {
    let images_dir = cfg.root_dir.join("images");
    std::fs::create_dir_all(&images_dir).map_err(|e| format!("{}: {e}", images_dir.display()))?;
    let staging = images_dir.join(format!(".unpack-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    Ok(staging)
}

/// Atomically publish a staged image directory into
/// `<root_dir>/images/<name>-<digest_tag>/`, cleaning up `staging` on error or
/// when a concurrent publisher already committed the same key.
pub(crate) fn commit_staged_image(
    cfg: &ProcessConfig,
    name: &str,
    digest_tag: &str,
    staging: &Path,
) -> Result<PathBuf, String> {
    let images_dir = cfg.root_dir.join("images");
    std::fs::create_dir_all(&images_dir).map_err(|e| format!("{}: {e}", images_dir.display()))?;
    let dest = safe_join(&images_dir, &format!("{name}-{digest_tag}"))?;
    if dest.is_dir() {
        let _ = remove_tree_best_effort(staging);
        return Ok(dest);
    }
    match std::fs::rename(staging, &dest) {
        Ok(()) => Ok(dest),
        Err(_) if dest.is_dir() => {
            let _ = remove_tree_best_effort(staging);
            Ok(dest)
        }
        Err(e) => {
            let _ = remove_tree_best_effort(staging);
            Err(format!("installing image {}: {e}", dest.display()))
        }
    }
}

/// Completion marker written inside a staged image directory before atomic
/// rename into the immutable image cache.
const COMPLETE_MARKER: &str = "etc/ih2/.image-complete";
/// Age after which a cross-process `.lock-*` file is treated as abandoned by a
/// dead/crashed puller and reclaimed.
const STALE_LOCK_AGE: Duration = Duration::from_secs(120);
/// Maximum time a concurrent puller waits for another puller holding
/// `.lock-*` (including one actively refreshing its heartbeat) before timing out.
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(600);
/// Age after which abandoned `.unpack-*` / `.broken-*` staging trees are swept.
const STALE_STAGING_AGE: Duration = Duration::from_secs(600);

fn marker_content(key: &str) -> String {
    format!("v1\nkey={key}\n")
}

/// Canonical cache directory key for an immutable shared OCI cache entry.
/// Accepts only content-addressed `sha256:<64 hex>` digests so mutable tags
/// never enter the shared cache.
pub(crate) fn shared_cache_key(digest: &str) -> Option<String> {
    let hex = digest.strip_prefix("sha256:")?;
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(format!("sha256-{}", hex.to_ascii_lowercase()))
    } else {
        None
    }
}

/// Extract a content-addressed cache key from an image reference pinned with
/// `@sha256:<64 hex>`, if present.
pub(crate) fn pinned_image_cache_key(reference: &str) -> Option<String> {
    let (_, digest) = reference.rsplit_once('@')?;
    shared_cache_key(digest)
}

/// Return the verified cached rootfs path if `images_dir/key` exists and holds
/// a valid completion marker for `key`.
pub(crate) fn cached_image(images_dir: &Path, key: &str) -> Option<PathBuf> {
    let dest = safe_join(images_dir, key).ok()?;
    is_complete_image(&dest, key).then_some(dest)
}

fn is_complete_image(dir: &Path, key: &str) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let marker = dir.join(COMPLETE_MARKER);
    if no_link_on_the_way(dir, &marker, true).is_err() {
        return false;
    }
    std::fs::read_to_string(&marker).is_ok_and(|content| content == marker_content(key))
}

fn write_complete_marker(staging: &Path, key: &str) -> Result<(), String> {
    let marker = staging.join(COMPLETE_MARKER);
    if let Some(parent) = marker.parent() {
        no_link_on_the_way(staging, parent, true)?;
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    no_link_on_the_way(staging, &marker, true)?;
    std::fs::write(&marker, marker_content(key))
        .map_err(|e| format!("writing {}: {e}", marker.display()))?;
    set_mode(&marker, 0o644)?;
    Ok(())
}

fn remove_file_best_effort(path: &Path) {
    #[cfg(windows)]
    {
        for _ in 0..8 {
            match std::fs::remove_file(path) {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
        let _ = std::fs::remove_file(path);
    }
    #[cfg(not(windows))]
    {
        let _ = std::fs::remove_file(path);
    }
}

fn fs_now(dir: &Path) -> std::time::SystemTime {
    let probe = dir.join(format!(".now-{}", uuid::Uuid::new_v4().simple()));
    let now = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|f| f.metadata())
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| std::time::SystemTime::now());
    remove_file_best_effort(&probe);
    now
}

fn elapsed_on_fs(modified: std::time::SystemTime, now: std::time::SystemTime) -> Duration {
    now.duration_since(modified).unwrap_or(Duration::ZERO)
}

fn sweep_stale_staging(images_dir: &Path, stale_age: Duration) {
    let Ok(entries) = std::fs::read_dir(images_dir) else {
        return;
    };
    let now = fs_now(images_dir);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(".unpack-") && !name.starts_with(".broken-") {
            continue;
        }
        let path = entry.path();
        let modified = std::fs::symlink_metadata(path.join(".active"))
            .or_else(|_| std::fs::symlink_metadata(&path))
            .ok()
            .and_then(|m| m.modified().ok());
        let Some(modified) = modified else {
            continue;
        };
        if elapsed_on_fs(modified, now) >= stale_age {
            let _ = remove_tree_best_effort(&path);
        }
    }
}

struct LockFileGuard {
    path: PathBuf,
    #[cfg(unix)]
    file: std::fs::File,
    token: String,
    #[cfg(unix)]
    id: Option<(u64, u64)>,
}

impl LockFileGuard {
    fn open_new(path: PathBuf) -> Result<Self, std::io::Error> {
        use std::io::Write;
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let _ = writeln!(file, "pid={}\ntoken={token}", std::process::id());
        let _ = file.flush();
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt;
            file.metadata().ok().map(|m| (m.dev(), m.ino()))
        };
        // On Windows, keeping the handle open across remove_file leaves the
        // path in STATUS_DELETE_PENDING until Drop finishes, causing concurrent
        // create_new callers to fail with PermissionDenied instead of AlreadyExists.
        #[cfg(not(unix))]
        drop(file);
        Ok(Self {
            path,
            #[cfg(unix)]
            file,
            token,
            #[cfg(unix)]
            id,
        })
    }

    fn refresh(&self) {
        #[cfg(unix)]
        {
            let _ = self.file.set_modified(std::time::SystemTime::now());
        }
        #[cfg(not(unix))]
        {
            if self.still_owns_path() {
                if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&self.path) {
                    let _ = file.set_modified(std::time::SystemTime::now());
                }
            }
        }
    }

    fn still_owns_path(&self) -> bool {
        #[cfg(unix)]
        if let Some((dev, ino)) = self.id {
            use std::os::unix::fs::MetadataExt;
            return std::fs::symlink_metadata(&self.path)
                .is_ok_and(|m| m.dev() == dev && m.ino() == ino);
        }
        std::fs::read_to_string(&self.path)
            .is_ok_and(|body| body.contains(&format!("token={}", self.token)))
    }
}

impl Drop for LockFileGuard {
    fn drop(&mut self) {
        if self.still_owns_path() {
            remove_file_best_effort(&self.path);
        }
    }
}

fn try_reclaim_stale_lock(
    images_dir: &Path,
    lock_path: &Path,
    key: &str,
    stale_lock_age: Duration,
) {
    let Ok(reclaim_path) = safe_join(images_dir, &format!(".reclaim-{key}")) else {
        return;
    };
    let reclaim_guard = match LockFileGuard::open_new(reclaim_path.clone()) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if let Ok(meta) = std::fs::symlink_metadata(&reclaim_path) {
                let now = fs_now(images_dir);
                if meta
                    .modified()
                    .ok()
                    .is_some_and(|m| elapsed_on_fs(m, now) >= stale_lock_age)
                {
                    remove_file_best_effort(&reclaim_path);
                }
            }
            return;
        }
        Err(_) => return,
    };
    // Re-check staleness inside the reclaim guard against filesystem time so
    // two waiters never delete a newly acquired lock.
    let now = fs_now(images_dir);
    if let Ok(meta) = std::fs::symlink_metadata(lock_path) {
        if meta
            .modified()
            .ok()
            .is_some_and(|m| elapsed_on_fs(m, now) >= stale_lock_age)
        {
            remove_file_best_effort(lock_path);
        }
    }
    drop(reclaim_guard);
}

fn acquire_image_lock(
    images_dir: &Path,
    dest: &Path,
    key: &str,
    stale_lock_age: Duration,
    wait_timeout: Duration,
) -> Result<Option<LockFileGuard>, String> {
    let lock_path = safe_join(images_dir, &format!(".lock-{key}"))?;
    let started = std::time::Instant::now();
    let poll = Duration::from_millis(50)
        .min(wait_timeout / 4)
        .max(Duration::from_millis(5));
    #[cfg(windows)]
    let mut perm_denied_retries = 0u32;
    loop {
        if is_complete_image(dest, key) {
            return Ok(None);
        }
        match LockFileGuard::open_new(lock_path.clone()) {
            Ok(guard) => return Ok(Some(guard)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                #[cfg(windows)]
                {
                    perm_denied_retries = 0;
                }
                if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
                    let now = fs_now(images_dir);
                    if meta
                        .modified()
                        .ok()
                        .is_some_and(|m| elapsed_on_fs(m, now) >= stale_lock_age)
                    {
                        try_reclaim_stale_lock(images_dir, &lock_path, key, stale_lock_age);
                        if started.elapsed() < wait_timeout {
                            continue;
                        }
                    }
                }
                if started.elapsed() >= wait_timeout {
                    return Err(format!(
                        "timed out waiting for concurrent image install of {key}"
                    ));
                }
                std::thread::sleep(poll);
            }
            #[cfg(windows)]
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && perm_denied_retries < 20
                    && started.elapsed() < wait_timeout =>
            {
                // On Windows, a lock file just unlinked by another thread or
                // briefly opened by a concurrent reader/scanner can return
                // ERROR_ACCESS_DENIED (STATUS_DELETE_PENDING) on create_new
                // until the last handle closes.
                perm_denied_retries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                return Err(format!("locking image cache {}: {e}", lock_path.display()));
            }
        }
    }
}

/// Publish an immutable image into a trusted, operator-provisioned cache with
/// cross-process pull coordination, completion-marker verification, and
/// automatic recovery from interrupted or unmarked entries.
pub(crate) fn install_image(
    images_dir: &Path,
    key: &str,
    image: &Image,
) -> Result<PathBuf, String> {
    install_image_with_timeouts(
        images_dir,
        key,
        image,
        STALE_LOCK_AGE,
        LOCK_WAIT_TIMEOUT,
        STALE_STAGING_AGE,
    )
}

fn install_image_with_timeouts(
    images_dir: &Path,
    key: &str,
    image: &Image,
    stale_lock_age: Duration,
    wait_timeout: Duration,
    stale_staging_age: Duration,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(images_dir).map_err(|e| format!("{}: {e}", images_dir.display()))?;
    let dest = safe_join(images_dir, key)?;
    if is_complete_image(&dest, key) {
        return Ok(dest);
    }

    let Some(lock) = acquire_image_lock(images_dir, &dest, key, stale_lock_age, wait_timeout)?
    else {
        return Ok(dest);
    };
    sweep_stale_staging(images_dir, stale_staging_age);
    if is_complete_image(&dest, key) {
        return Ok(dest);
    }
    // Recover from an interrupted or unmarked directory left at `dest`.
    if std::fs::symlink_metadata(&dest).is_ok() {
        let broken = images_dir.join(format!(".broken-{}", uuid::Uuid::new_v4().simple()));
        if std::fs::rename(&dest, &broken).is_ok() {
            let _ = remove_tree_best_effort(&broken);
        } else {
            let _ = remove_tree_best_effort(&dest);
        }
    }

    let staging = images_dir.join(format!(".unpack-{}", uuid::Uuid::new_v4().simple()));
    let active_marker = staging.join(".active");
    let res = unpack_into_with_heartbeat(&staging, image, Some(&lock), Some(&active_marker))
        .and_then(|()| {
            let _ = std::fs::remove_file(&active_marker);
            write_complete_marker(&staging, key)
        });
    if let Err(e) = res {
        let _ = remove_tree_best_effort(&staging);
        return Err(e);
    }
    match std::fs::rename(&staging, &dest) {
        Ok(()) => Ok(dest),
        Err(_) if is_complete_image(&dest, key) => {
            let _ = remove_tree_best_effort(&staging);
            Ok(dest)
        }
        Err(e) => {
            let _ = remove_tree_best_effort(&staging);
            Err(format!("installing image {}: {e}", dest.display()))
        }
    }
}

fn touch_heartbeat(
    lock: Option<&LockFileGuard>,
    active_marker: Option<&Path>,
    last: &mut std::time::Instant,
) {
    if last.elapsed() < Duration::from_secs(5) {
        return;
    }
    *last = std::time::Instant::now();
    if let Some(guard) = lock {
        guard.refresh();
    }
    if let Some(marker) = active_marker {
        let _ = std::fs::write(marker, b"");
    }
}

fn unpack_into_with_heartbeat(
    root: &Path,
    image: &Image,
    lock: Option<&LockFileGuard>,
    active_marker: Option<&Path>,
) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    if let Some(marker) = active_marker {
        let _ = std::fs::write(marker, b"");
    }
    let mut last_beat = std::time::Instant::now();
    let mut entries = crate::initramfs::through_links(&image.entries);
    for dir in ["bin", "sbin", "dev", "proc", "sys", "tmp", "etc", "root"] {
        entries
            .entry(dir.to_string())
            .or_insert(Entry::Dir { mode: 0o755 });
    }

    // Write image ENV, WORKDIR and USER to `/etc/ih2/defaults.json` so
    // `ih2-guest-agentd` applies them to every command.
    let env: BTreeMap<String, String> = image
        .env
        .iter()
        .filter_map(|line| line.split_once('='))
        .filter(|(k, _)| !k.is_empty() && !k.contains('\0'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if image.workdir.is_some() || image.user.is_some() || !env.is_empty() {
        let defaults = ih2_guest_agent::TemplateDefaults {
            cwd: image.workdir.clone(),
            user: image.user.clone(),
            env,
        };
        let bytes =
            serde_json::to_vec(&defaults).map_err(|e| format!("encoding image defaults: {e}"))?;
        let defaults_rel = crate::initramfs::resolved(&entries, "etc/ih2/defaults.json");
        entries.insert(
            defaults_rel,
            Entry::File {
                mode: 0o644,
                data: bytes,
            },
        );
    }

    // Pass 1: directories (parents before children — BTreeMap is sorted).
    let mut deferred_dir_modes: Vec<(PathBuf, u32)> = Vec::new();
    for (rel, entry) in &entries {
        let path = safe_join(root, rel)?;
        if let Entry::Dir { mode } = entry {
            no_link_on_the_way(root, &path, true)?;
            std::fs::create_dir_all(&path).map_err(|e| format!("mkdir {}: {e}", path.display()))?;
            // Keep directories writable by owner while unpacking; apply final
            // permissions after files and links are placed.
            deferred_dir_modes.push((path, mode & 0o777));
        }
    }

    // Pass 2: regular files and symlinks.
    let mut deferred_links: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (idx, (rel, entry)) in entries.iter().enumerate() {
        if idx % 128 == 0 {
            touch_heartbeat(lock, active_marker, &mut last_beat);
        }
        let path = safe_join(root, rel)?;
        no_link_on_the_way(root, &path, false)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        match entry {
            Entry::Dir { .. } => {}
            Entry::File { mode, data } => {
                // Remove any existing file or symlink at this path first.
                let _ = std::fs::remove_file(&path);
                std::fs::write(&path, data)
                    .map_err(|e| format!("writing {}: {e}", path.display()))?;
                set_mode(&path, mode & 0o777)?;
            }
            Entry::Symlink { target } => {
                let _ = std::fs::remove_file(&path);
                make_symlink(target, &path)?;
            }
            Entry::Link { target } => {
                let target_rel = target.trim_start_matches('/');
                let target_path = safe_join(root, target_rel)?;
                deferred_links.push((target_path, path));
            }
        }
    }

    // Pass 3: hard links (after all regular files exist).
    for (target, link) in deferred_links {
        no_link_on_the_way(root, &target, true)?;
        no_link_on_the_way(root, &link, false)?;
        if !std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
            return Err(format!(
                "image hard link {} points to missing or non-regular target {}",
                link.display(),
                target.display()
            ));
        }
        let _ = std::fs::remove_file(&link);
        std::fs::hard_link(&target, &link)
            .map_err(|e| format!("hard link {}: {e}", link.display()))?;
    }

    // Pass 4: directory modes (children before parents so read-only dirs still
    // let us finish setting modes on their contents, always keeping owner rwx
    // so an unprivileged overlayfs lowerdir remains readable and cleanable).
    for (dir, mode) in deferred_dir_modes.into_iter().rev() {
        // A later entry may have put a link where the directory was made;
        // chmod follows links.
        no_link_on_the_way(root, &dir, true)?;
        set_mode(&dir, (mode & 0o777) | 0o700)?;
    }

    Ok(())
}

/// Refuse `path`, under `root`, if a symbolic link on disk is on the way to
/// it (and, with `include_last`, if it is one).
///
/// The image's entries are written as the server's user, and a link an
/// earlier entry left would carry a later write anywhere on the host.
/// [`crate::initramfs::through_links`] resolves the image's links in memory,
/// but entries that resolve to one path replace each other there, so a link
/// can reach the disk that the resolution never followed; what is on disk is
/// checked as well. The staging directory is this process's alone, so
/// nothing changes it between the check and the write.
pub(crate) fn no_link_on_the_way(
    root: &Path,
    path: &Path,
    include_last: bool,
) -> Result<(), String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| format!("image entry {} is outside the image", path.display()))?;
    let components: Vec<_> = relative.components().collect();
    let checked = if include_last {
        components.len()
    } else {
        components.len().saturating_sub(1)
    };
    let mut at = root.to_path_buf();
    for component in &components[..checked] {
        at.push(component);
        if let Ok(meta) = std::fs::symlink_metadata(&at) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "image entry {} passes through the link {}; nothing is written through a link",
                    path.display(),
                    at.display()
                ));
            }
        }
    }
    Ok(())
}

/// Join a relative image entry path onto `root`, refusing absolute paths,
/// parent traversal (`..`), or NUL bytes.
pub(crate) fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') {
        return Err(format!("invalid image entry path {rel:?}"));
    }
    let mut out = root.to_path_buf();
    for component in Path::new(rel).components() {
        match component {
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::CurDir => {}
            _ => return Err(format!("image entry path {rel:?} escapes its root")),
        }
    }
    Ok(out)
}

#[cfg(unix)]
pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

#[cfg(not(unix))]
pub(crate) fn set_mode(_path: &Path, _mode: u32) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn make_symlink(target: &str, link: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(target, link)
        .map_err(|e| format!("symlink {} -> {target}: {e}", link.display()))
}

#[cfg(not(unix))]
pub(crate) fn make_symlink(_target: &str, _link: &Path) -> Result<(), String> {
    Err("unpacked OCI symlinks require Unix".to_string())
}

/// Create `dir` (and any missing parents) and restrict `dir` to the owner
/// (`0o700` on Unix), for sockets and unencrypted memory images.
#[cfg(unix)]
pub(crate) fn make_owner_only_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("creating {}: {e}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod {}: {e}", dir.display()))
}

#[cfg(not(unix))]
pub(crate) fn make_owner_only_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))
}

/// Remove a directory tree, making read-only directories owned by us writable
/// first without ever following a symbolic link.
pub(crate) fn remove_tree_best_effort(path: &Path) -> std::io::Result<()> {
    if !path.exists() && path.symlink_metadata().is_err() {
        return Ok(());
    }
    #[cfg(unix)]
    make_tree_writable_no_follow(path);
    std::fs::remove_dir_all(path)
}

#[cfg(unix)]
fn make_tree_writable_no_follow(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o700));
        }
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                make_tree_writable_no_follow(&entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_aarch64_elf_is_a_wasm_machines_agent() {
        let mut elf = vec![0u8; 64];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // 64-bit
        elf[5] = 1; // little-endian
        elf[18..20].copy_from_slice(&183u16.to_le_bytes());
        assert!(is_aarch64_elf(&elf));
        let mut x86 = elf.clone();
        x86[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        assert!(!is_aarch64_elf(&x86), "an agent built for the host");
        let mut big = elf.clone();
        big[5] = 2;
        assert!(!is_aarch64_elf(&big), "big-endian");
        assert!(!is_aarch64_elf(b"#!/bin/sh\n"), "a script");
        assert!(!is_aarch64_elf(&elf[..19]), "too short");
    }

    #[test]
    fn parse_bind_requires_colon_and_absolute_paths() {
        assert!(parse_bind("/usr:/usr").is_ok());
        let bind = parse_bind("/opt/data:/data").unwrap();
        assert_eq!(bind.host, Path::new("/opt/data"));
        assert_eq!(bind.inside, Path::new("/data"));
        assert!(!bind.writable);
        assert!(parse_bind("relative:/usr").is_err());
        assert!(parse_bind("/usr:relative").is_err());
        assert!(parse_bind("/usr").is_err());
    }

    #[test]
    fn safe_join_rejects_traversal_and_absolute_paths() {
        let root = Path::new("/tmp/img");
        assert!(safe_join(root, "../escape").is_err());
        assert!(safe_join(root, "a/../../escape").is_err());
        assert!(safe_join(root, "/etc/passwd").is_err());
        assert!(safe_join(root, "a\0b").is_err());
        assert_eq!(
            safe_join(root, "usr/bin/sh").unwrap(),
            root.join("usr/bin/sh")
        );
    }

    #[cfg(unix)]
    #[test]
    fn unpack_oci_image_writes_files_links_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ProcessConfig {
            build_proxy_port: None,
            agent: dir.path().join("agentd"),
            root_dir: dir.path().to_path_buf(),
            run_root: dir.path().join("run"),
            binds: Vec::new(),
            enforce_memory: false,
            enforce_cpu: false,
            disk_bytes: None,
            disk_hold: DiskHold::Measured,
            id_range: None,
            wasm: None,
        };
        let mut entries = BTreeMap::new();
        entries.insert("usr".to_string(), Entry::Dir { mode: 0o755 });
        entries.insert("usr/bin".to_string(), Entry::Dir { mode: 0o755 });
        entries.insert(
            "usr/bin/tool".to_string(),
            Entry::File {
                mode: 0o4755, // setuid bit must be stripped
                data: b"#!/bin/sh\necho hi\n".to_vec(),
            },
        );
        entries.insert(
            "usr/bin/tool-hard".to_string(),
            Entry::Link {
                target: "usr/bin/tool".to_string(),
            },
        );
        entries.insert(
            "bin".to_string(),
            Entry::Symlink {
                target: "usr/bin".to_string(),
            },
        );
        let image = Image {
            entries,
            env: vec!["APP=demo".to_string(), "PATH=/usr/bin:/bin".to_string()],
            workdir: Some("/workspace".to_string()),
            user: Some("1000".to_string()),
            digest: "sha256:0123456789abcdef0123456789abcdef".to_string(),
            ..Image::default()
        };

        let unpacked = unpack_oci_image(&cfg, "demo", "0123456789abcdef", &image).unwrap();
        assert_eq!(
            std::fs::read(unpacked.join("usr/bin/tool")).unwrap(),
            b"#!/bin/sh\necho hi\n"
        );
        assert_eq!(
            std::fs::read(unpacked.join("usr/bin/tool-hard")).unwrap(),
            b"#!/bin/sh\necho hi\n"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(unpacked.join("usr/bin/tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o755, "setuid bit must be stripped");
        assert_eq!(
            std::fs::read_link(unpacked.join("bin")).unwrap(),
            Path::new("usr/bin")
        );

        let defaults: ih2_guest_agent::TemplateDefaults =
            serde_json::from_slice(&std::fs::read(unpacked.join("etc/ih2/defaults.json")).unwrap())
                .unwrap();
        assert_eq!(defaults.cwd.as_deref(), Some("/workspace"));
        assert_eq!(defaults.user.as_deref(), Some("1000"));
        assert_eq!(defaults.env.get("APP").map(String::as_str), Some("demo"));
    }

    /// An image whose entries resolve onto one path in memory, so that a
    /// link reaches the disk where the resolution saw a file, cannot have a
    /// later entry written through that link to somewhere on the host.
    #[cfg(unix)]
    #[test]
    fn an_image_cannot_write_through_a_link_it_left_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let cfg = ProcessConfig {
            build_proxy_port: None,
            agent: dir.path().join("agentd"),
            root_dir: dir.path().to_path_buf(),
            run_root: dir.path().join("run"),
            binds: Vec::new(),
            enforce_memory: false,
            enforce_cpu: false,
            disk_bytes: None,
            disk_hold: DiskHold::Measured,
            id_range: None,
            wasm: None,
        };
        let mut entries = BTreeMap::new();
        // `s` is a file, so `s/passwd` resolves through nothing ...
        entries.insert(
            "s".to_string(),
            Entry::File {
                mode: 0o644,
                data: Vec::new(),
            },
        );
        entries.insert(
            "s/passwd".to_string(),
            Entry::File {
                mode: 0o644,
                data: b"owned\n".to_vec(),
            },
        );
        // ... but `w/s`, through `w -> .`, also resolves to `s`, and is a
        // link out of the image, which replaces the file there.
        entries.insert(
            "w".to_string(),
            Entry::Symlink {
                target: ".".to_string(),
            },
        );
        entries.insert(
            "w/s".to_string(),
            Entry::Symlink {
                target: outside.path().to_string_lossy().into_owned(),
            },
        );
        let image = Image {
            entries,
            digest: "sha256:feedfacefeedfacefeedfacefeedface".to_string(),
            ..Image::default()
        };

        let err = unpack_oci_image(&cfg, "evil", "feedface", &image)
            .expect_err("a write through a link is refused");
        assert!(err.contains("passes through the link"), "{err}");
        assert!(
            !outside.path().join("passwd").exists(),
            "the image wrote outside itself"
        );
    }

    #[test]
    fn shared_cache_key_accepts_only_sha256_digests() {
        let hex = "a".repeat(64);
        assert_eq!(
            shared_cache_key(&format!("sha256:{hex}")),
            Some(format!("sha256-{hex}"))
        );
        assert_eq!(
            pinned_image_cache_key(&format!("docker.io/library/alpine@sha256:{hex}")),
            Some(format!("sha256-{hex}"))
        );
        assert_eq!(shared_cache_key("latest"), None);
        assert_eq!(shared_cache_key("sha256:short"), None);
        assert_eq!(shared_cache_key("../escape"), None);
        assert_eq!(pinned_image_cache_key("alpine:3.20"), None);
    }

    #[test]
    fn install_image_writes_completion_marker_and_recovers_interrupted_entries() {
        let dir = tempfile::tempdir().unwrap();
        let key = format!("sha256-{}", "1".repeat(64));
        // Simulate an interrupted entry lacking a completion marker and an old staging dir.
        let broken = dir.path().join(&key);
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("stale.txt"), b"partial").unwrap();
        let abandoned = dir.path().join(".unpack-deadbeef");
        std::fs::create_dir_all(&abandoned).unwrap();
        std::fs::write(abandoned.join("leftover"), b"tmp").unwrap();
        assert!(cached_image(dir.path(), &key).is_none());

        let mut entries = BTreeMap::new();
        entries.insert(
            "etc/ok.txt".to_string(),
            Entry::File {
                mode: 0o644,
                data: b"complete\n".to_vec(),
            },
        );
        let image = Image {
            entries,
            digest: format!("sha256:{}", "1".repeat(64)),
            ..Image::default()
        };
        let installed = install_image_with_timeouts(
            dir.path(),
            &key,
            &image,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(installed, broken);
        assert_eq!(
            cached_image(dir.path(), &key).as_deref(),
            Some(installed.as_path())
        );
        assert!(
            !installed.join("stale.txt").exists(),
            "broken entry replaced"
        );
        assert_eq!(
            std::fs::read_to_string(installed.join("etc/ok.txt")).unwrap(),
            "complete\n"
        );
        assert!(!abandoned.exists(), "abandoned staging dir swept");
    }

    #[test]
    fn install_image_coordinates_concurrent_pulls_and_reclaims_stale_locks() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let key = format!("sha256-{}", "2".repeat(64));
        let mut entries = BTreeMap::new();
        entries.insert(
            "bin/hello".to_string(),
            Entry::File {
                mode: 0o755,
                data: b"#!/bin/sh\necho hi\n".to_vec(),
            },
        );
        let image = std::sync::Arc::new(Image {
            entries,
            digest: format!("sha256:{}", "2".repeat(64)),
            ..Image::default()
        });
        // Plant an abandoned lock file backdated past stale_lock_age so it is
        // deterministically reclaimed without risking premature expiration of
        // the winning live puller's lock under slow CI I/O.
        let lock = dir.path().join(format!(".lock-{key}"));
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&lock)
                .unwrap();
            writeln!(f, "pid=999999").unwrap();
            let stale_time = fs_now(dir.path())
                .checked_sub(Duration::from_secs(60))
                .unwrap();
            f.set_modified(stale_time).unwrap();
        }

        let mut handles = Vec::new();
        for _ in 0..6 {
            let root = dir.path().to_path_buf();
            let k = key.clone();
            let img = std::sync::Arc::clone(&image);
            handles.push(std::thread::spawn(move || {
                install_image_with_timeouts(
                    &root,
                    &k,
                    &img,
                    Duration::from_secs(30),
                    Duration::from_secs(30),
                    Duration::from_secs(60),
                )
            }));
        }
        let paths: Vec<PathBuf> = handles
            .into_iter()
            .map(|h| h.join().unwrap().unwrap())
            .collect();
        for p in &paths {
            assert_eq!(p, &dir.path().join(&key));
            assert!(is_complete_image(p, &key));
        }
        assert!(!lock.exists(), "lock removed after install");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(
            leftovers.is_empty(),
            "no staging/lock leftovers: {leftovers:?}"
        );
    }

    #[test]
    fn acquire_image_lock_wait_timeout_is_independent_of_stale_lock_age() {
        let dir = tempfile::tempdir().unwrap();
        let key = format!("sha256-{}", "3".repeat(64));
        let dest = dir.path().join(&key);
        let lock_path = dir.path().join(format!(".lock-{key}"));

        // Hold an active lock whose mtime stays non-stale (future-dated to
        // model an actively heartbeating puller without scheduler sensitivity).
        let guard = LockFileGuard::open_new(lock_path.clone()).unwrap();
        // Verify refresh() updates a backdated lock cleanly across platforms.
        {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&lock_path)
                .unwrap();
            let old = fs_now(dir.path())
                .checked_sub(Duration::from_secs(60))
                .unwrap();
            f.set_modified(old).unwrap();
        }
        guard.refresh();
        let refreshed_mtime = std::fs::symlink_metadata(&lock_path)
            .unwrap()
            .modified()
            .unwrap();
        assert!(
            elapsed_on_fs(refreshed_mtime, fs_now(dir.path())) < Duration::from_secs(10),
            "refresh() should advance lock mtime"
        );

        {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&lock_path)
                .unwrap();
            f.set_modified(fs_now(dir.path()) + Duration::from_secs(60))
                .unwrap();
        }

        // Complete the image after longer than stale_lock_age (20ms); a waiter
        // with a larger wait_timeout must wait for completion instead of failing
        // at stale_lock_age.
        let staging = dir.path().join(".unpack-active-test");
        let dest_bg = dest.clone();
        let key_bg = key.clone();
        let holder = std::thread::spawn(move || {
            let _guard = guard;
            std::thread::sleep(Duration::from_millis(60));
            std::fs::create_dir_all(&staging).unwrap();
            write_complete_marker(&staging, &key_bg).unwrap();
            std::fs::rename(&staging, &dest_bg).unwrap();
        });

        let acquired = acquire_image_lock(
            dir.path(),
            &dest,
            &key,
            Duration::from_millis(20),
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(
            acquired.is_none(),
            "waiter should observe completed image after waiting past stale_lock_age"
        );
        holder.join().unwrap();
        assert!(is_complete_image(&dest, &key));
        assert!(!lock_path.exists());

        // When no completion arrives before wait_timeout, the waiter times out.
        let key2 = format!("sha256-{}", "4".repeat(64));
        let dest2 = dir.path().join(&key2);
        let lock_path2 = dir.path().join(format!(".lock-{key2}"));
        let _guard2 = LockFileGuard::open_new(lock_path2.clone()).unwrap();
        let err = acquire_image_lock(
            dir.path(),
            &dest2,
            &key2,
            Duration::from_secs(60),
            Duration::from_millis(30),
        )
        .err()
        .expect("should time out once wait_timeout elapses");
        assert!(
            err.contains("timed out waiting for concurrent image install"),
            "unexpected timeout error: {err}"
        );
    }
}
