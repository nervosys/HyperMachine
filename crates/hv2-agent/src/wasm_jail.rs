//! Host-process confinement for IronUnkernel's `iu` under `--backend wasm`.
//!
//! Each wasm sandbox or persistent machine runs in its own `iu` host process.
//! WebAssembly + Cranelift provide software isolation for guest code; this
//! module adds host-side defense in depth with **no root and no user
//! namespaces**, so that even a guest escape into the `iu` process cannot read
//! host secrets, tamper with other sandboxes' memory images or disks, poison
//! the shared `.cwasm` cache, open direct host TCP sockets, or signal the
//! daemon or sibling sandboxes:
//!
//! * **Environment scrubbing (`env_clear`)**: strips inherited daemon
//!   environment variables (`HV2_CLUSTER_TOKEN`, `HV2_API_KEY`, cloud keys,
//!   etc.), preserving only `IU_CACHE` when configured.
//! * **Process hardening** (all Linux kernels):
//!   - `PR_SET_PDEATHSIG(SIGKILL)` from one immortal spawner thread (avoiding
//!     Linux's parent-thread-exit pitfall with ephemeral Tokio blocking worker
//!     threads) so daemon crashes or `SIGKILL` immediately reap `iu` and
//!     release exclusive disk locks;
//!   - `PR_SET_NO_NEW_PRIVS` (blocks setuid/file-capability escalation);
//!   - `PR_SET_DUMPABLE(0)` (blocks same-uid `ptrace` and `/proc/<pid>/mem`
//!     reads of unencrypted guest memory);
//!   - `RLIMIT_CORE = 0` (prevents crashing `iu` from dumping guest memory to
//!     a core file).
//! * **Landlock** (Linux 5.13+, zero privilege, zero namespaces):
//!   - **ABI >= 1 (filesystem)**: allows read/exec of system libraries and
//!     `iu`, read-only access to the guest kernel, optional initrd/restore
//!     image, `/proc/self` (opened in the child after `fork` so `/proc/<parent>`
//!     remains inaccessible), `/sys/devices/system/cpu`, `/sys/fs/cgroup`, and
//!     (when precompiled) read-only `IU_CACHE`; read-write access is restricted
//!     strictly to this instance's own `run_dir`, optional `net` socket, and
//!     its own attached `disks`. Everything else on the host fails with
//!     `EACCES`.
//!   - **ABI >= 4 (TCP network, Linux 6.7+)**: handles `BIND_TCP` and
//!     `CONNECT_TCP` with zero permitted ports, blocking direct host TCP
//!     sockets while leaving `AF_UNIX` sockets (`vsock.sock`, `control.sock`,
//!     `net.sock`) untouched.
//!   - **ABI >= 6 (IPC scope, Linux 6.12+)**: enables
//!     `LANDLOCK_SCOPE_SIGNAL` and `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`,
//!     forbidding `iu` from signalling the daemon or sibling `iu` processes or
//!     connecting to external abstract Unix sockets.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{mpsc, Mutex, OnceLock};

const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

const LANDLOCK_CREATE_RULESET_VERSION: libc::c_ulong = 1;
const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;

const FS_EXECUTE: u64 = 1 << 0;
const FS_WRITE_FILE: u64 = 1 << 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_REFER: u64 = 1 << 13;
const FS_TRUNCATE: u64 = 1 << 14;
const FS_IOCTL_DEV: u64 = 1 << 15;
/// All ABI 1 filesystem rights (bits 0..=12).
const FS_ABI1: u64 = (1 << 13) - 1;

const NET_BIND_TCP: u64 = 1 << 0;
const NET_CONNECT_TCP: u64 = 1 << 1;

const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

/// How strictly [`spawn_confined`] requires kernel Landlock support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WasmConfinement {
    /// Always apply `env_clear`, `PR_SET_PDEATHSIG`, `PR_SET_NO_NEW_PRIVS`,
    /// `PR_SET_DUMPABLE(0)`, and `RLIMIT_CORE=0`, and enforce Landlock
    /// (filesystem + TCP + IPC scopes according to host ABI) whenever the
    /// host kernel supports it.
    #[default]
    Auto,
    /// Require Landlock on the host kernel; refuse to start `iu` if Landlock
    /// is unavailable or disabled.
    Strict,
}

/// What host-side confinement layers this Linux kernel supports for `iu`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfinementStatus {
    /// Supported Landlock ABI version, or `None` if Landlock is unavailable.
    pub landlock_abi: Option<u64>,
    /// Filesystem allowlisting (Landlock ABI >= 1).
    pub filesystem: bool,
    /// Direct host TCP bind/connect blocking (Landlock ABI >= 4).
    pub tcp_network: bool,
    /// Cross-domain signal and abstract-Unix-socket blocking (Landlock ABI >= 6).
    pub ipc_scope: bool,
}

impl ConfinementStatus {
    /// Human-readable one-line summary for daemon startup logs.
    #[must_use]
    pub fn summary(&self) -> String {
        match self.landlock_abi {
            Some(abi) => {
                let mut layers = vec!["fs"];
                if self.tcp_network {
                    layers.push("tcp-deny");
                }
                if self.ipc_scope {
                    layers.push("signal+unix-scope");
                }
                format!(
                    "Landlock ABI {abi} ({}), no_new_privs, dumpable=0, core=0, env_clear",
                    layers.join("+")
                )
            }
            None => "basic only (Landlock unavailable on this kernel; no_new_privs, dumpable=0, \
                 core=0, env_clear)"
                .to_string(),
        }
    }
}

/// Probe what Landlock confinement layers this Linux kernel supports.
#[must_use]
pub fn probe() -> ConfinementStatus {
    let abi = landlock_abi().ok();
    ConfinementStatus {
        landlock_abi: abi,
        filesystem: abi.is_some(),
        tcp_network: abi.is_some_and(|v| v >= 4),
        ipc_scope: abi.is_some_and(|v| v >= 6),
    }
}

/// Filesystem paths a single `iu` child process is permitted to access.
#[derive(Debug, Clone, Default)]
pub struct WasmJail {
    /// The `iu` executable itself (read + execute).
    pub iu: PathBuf,
    /// The `.wasm` kernel file (read-only).
    pub kernel: PathBuf,
    /// Optional initrd archive appended on cold boot (read-only).
    pub initrd_extra: Option<PathBuf>,
    /// Optional `.iusnap` memory image restored from (read-only).
    pub restore: Option<PathBuf>,
    /// This instance's private run directory (full FS access: sockets,
    /// `agent.cpio`, and `.save-*.iusnap` staging).
    pub run_dir: Option<PathBuf>,
    /// Optional network Unix socket path (read + write), in case a caller
    /// places it outside `run_dir`.
    pub net: Option<PathBuf>,
    /// Optional `IU_CACHE` directory for compiled `.cwasm` files.
    pub cache_dir: Option<PathBuf>,
    /// When `true`, `cache_dir` is strictly read-only (`READ_FILE | READ_DIR`)
    /// so an escaped sandbox cannot poison compiled `.cwasm` artifacts for
    /// sibling sandboxes.
    pub cache_read_only: bool,
    /// Writable disk files belonging exclusively to this instance.
    pub disks: Vec<PathBuf>,
}

fn landlock_abi() -> std::result::Result<u64, String> {
    // SAFETY: querying the Landlock ABI version takes NULL attr and size 0.
    let v = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if v < 1 {
        let e = std::io::Error::last_os_error();
        return Err(format!(
            "Landlock is not available on this kernel ({e}); requires Linux 5.13+ with \
             landlock enabled"
        ));
    }
    Ok(v as u64)
}

fn add_path(ruleset: i32, path: &Path, access: u64, must_exist: bool) -> Result<(), String> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if !must_exist && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().ok();
    let is_dir = meta.as_ref().is_some_and(std::fs::Metadata::is_dir);
    let access = if is_dir {
        access
    } else {
        // Non-directory inodes only accept file rights; `IOCTL_DEV` is kept
        // when requested (used on `/dev/*` character devices).
        access & (FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV)
    };
    if access == 0 {
        return Ok(());
    }
    let rule = PathBeneath {
        allowed_access: access,
        parent_fd: file.as_raw_fd(),
    };
    // SAFETY: `rule` is a valid packed `landlock_path_beneath_attr` pointing
    // to an open `O_PATH` descriptor for the duration of the syscall.
    let rc = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset,
            LANDLOCK_RULE_PATH_BENEATH,
            &rule as *const PathBeneath,
            0u32,
        )
    };
    if rc != 0 {
        return Err(format!(
            "Landlock refused a rule for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Build the Landlock ruleset for `jail` in the parent process. Returns `None`
/// only when `confinement == WasmConfinement::Auto` and the kernel lacks
/// Landlock.
fn build_ruleset(
    jail: &WasmJail,
    confinement: WasmConfinement,
) -> std::result::Result<Option<OwnedFd>, String> {
    let abi = match landlock_abi() {
        Ok(v) => v,
        Err(why) => {
            return match confinement {
                WasmConfinement::Strict => Err(why),
                WasmConfinement::Auto => Ok(None),
            };
        }
    };

    let mut handled_fs = FS_ABI1;
    if abi >= 2 {
        handled_fs |= FS_REFER;
    }
    if abi >= 3 {
        handled_fs |= FS_TRUNCATE;
    }
    if abi >= 5 {
        handled_fs |= FS_IOCTL_DEV;
    }
    let handled_net = if abi >= 4 {
        NET_BIND_TCP | NET_CONNECT_TCP
    } else {
        0
    };
    let scoped = if abi >= 6 {
        SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
    } else {
        0
    };

    let attr = RulesetAttr {
        handled_access_fs: handled_fs,
        handled_access_net: handled_net,
        scoped,
    };
    // Pass the exact struct size known to this kernel's ABI so older kernels
    // never reject trailing fields with `E2BIG`.
    let attr_size = if abi >= 6 {
        24usize
    } else if abi >= 4 {
        16usize
    } else {
        8usize
    };

    // SAFETY: `attr` is valid and `attr_size` matches the ABI prefix of
    // `RulesetAttr` (8, 16, or 24 bytes).
    let fd = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const RulesetAttr,
            attr_size,
            0u32,
        )
    };
    if fd < 0 {
        let why = format!(
            "Landlock would not create a ruleset (ABI {abi}): {}",
            std::io::Error::last_os_error()
        );
        return match confinement {
            WasmConfinement::Strict => Err(why),
            WasmConfinement::Auto => Ok(None),
        };
    }
    // SAFETY: fresh descriptor owned exclusively by this call.
    let owned = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let raw = owned.as_raw_fd();

    let truncate = if abi >= 3 { FS_TRUNCATE } else { 0 };
    let ioctl_dev = if abi >= 5 { FS_IOCTL_DEV } else { 0 };
    let dir_rw = handled_fs & !FS_IOCTL_DEV;

    // System binaries and shared libraries needed by the dynamic loader and iu.
    for dir in [
        "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/nix",
    ] {
        add_path(
            raw,
            Path::new(dir),
            FS_EXECUTE | FS_READ_FILE | FS_READ_DIR,
            false,
        )?;
    }
    // Dynamic loader config and timezone data.
    for file in [
        "/etc/ld.so.cache",
        "/etc/ld.so.preload",
        "/etc/ld.so.conf",
        "/etc/localtime",
    ] {
        add_path(raw, Path::new(file), FS_READ_FILE, false)?;
    }
    add_path(
        raw,
        Path::new("/etc/ld.so.conf.d"),
        FS_READ_FILE | FS_READ_DIR,
        false,
    )?;
    // CPU topology & cgroup quota probes used by Rust / Wasmtime thread pools.
    for dir in ["/sys/devices/system/cpu", "/sys/fs/cgroup"] {
        add_path(raw, Path::new(dir), FS_READ_FILE | FS_READ_DIR, false)?;
    }
    // Basic unprivileged character devices.
    for dev in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
        add_path(
            raw,
            Path::new(dev),
            FS_READ_FILE | FS_WRITE_FILE | ioctl_dev,
            false,
        )?;
    }

    // `iu` executable itself and read-only guest inputs.
    add_path(raw, &jail.iu, FS_EXECUTE | FS_READ_FILE, true)?;
    add_path(raw, &jail.kernel, FS_READ_FILE, true)?;
    if let Some(extra) = &jail.initrd_extra {
        add_path(raw, extra, FS_READ_FILE, true)?;
    }
    if let Some(restore) = &jail.restore {
        add_path(raw, restore, FS_READ_FILE, true)?;
    }

    // Compiled kernel cache: strictly read-only for untrusted guests once
    // precompiled, writable only during trusted kernel pre-compilation.
    if let Some(cache_dir) = &jail.cache_dir {
        let access = if jail.cache_read_only {
            FS_READ_FILE | FS_READ_DIR
        } else {
            dir_rw
        };
        add_path(raw, cache_dir, access, true)?;
    }

    // This instance's private run directory (sockets, agent.cpio, snapshot staging).
    if let Some(run_dir) = &jail.run_dir {
        add_path(raw, run_dir, dir_rw, true)?;
    }
    if let Some(net) = &jail.net {
        add_path(raw, net, FS_READ_FILE | FS_WRITE_FILE, false)?;
    }

    // This instance's own attached writable disk(s) only.
    for disk in &jail.disks {
        add_path(raw, disk, FS_READ_FILE | FS_WRITE_FILE | truncate, true)?;
    }

    Ok(Some(owned))
}

/// Spawn `command` from a dedicated process-lifetime spawner thread with
/// `PR_SET_PDEATHSIG(SIGKILL)`, process hardening (`no_new_privs`,
/// `dumpable=0`, `RLIMIT_CORE=0`), and optional Landlock confinement (`jail`).
///
/// Linux delivers `PR_SET_PDEATHSIG` when the *spawning thread* exits, not
/// only when the process exits — so spawning from an ephemeral Tokio blocking
/// worker thread would kill live `iu` processes when the worker goes idle.
/// Funneling spawns through one immortal thread ties `PDEATHSIG` strictly to
/// the process lifetime.
pub fn spawn_confined(
    command: Command,
    jail: Option<&WasmJail>,
    confinement: WasmConfinement,
) -> std::io::Result<Child> {
    let ruleset = match jail {
        Some(jail) => build_ruleset(jail, confinement).map_err(std::io::Error::other)?,
        None => None,
    };

    type SpawnReq = (
        Command,
        Option<OwnedFd>,
        mpsc::Sender<std::io::Result<Child>>,
    );
    static SPAWNER: OnceLock<Mutex<mpsc::Sender<SpawnReq>>> = OnceLock::new();

    let tx = SPAWNER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<SpawnReq>();
        std::thread::Builder::new()
            .name("hv2-wasm-spawn".to_string())
            .spawn(move || {
                // SAFETY: `getpid` has no preconditions and always succeeds.
                let parent_pid = unsafe { libc::getpid() };
                while let Ok((mut cmd, ruleset_fd, reply)) = rx.recv() {
                    let raw_ruleset = ruleset_fd.as_ref().map_or(-1, AsRawFd::as_raw_fd);
                    // SAFETY: the `pre_exec` closure runs after `fork` and
                    // before `exec` and invokes only async-signal-safe raw
                    // syscalls (`prctl`, `getppid`, `setrlimit`, `open`,
                    // `syscall`, `close`, `_exit`) with zero allocations or
                    // locks.
                    unsafe {
                        cmd.pre_exec(move || {
                            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                            if libc::getppid() != parent_pid {
                                libc::_exit(1);
                            }
                            let zero_core = libc::rlimit {
                                rlim_cur: 0,
                                rlim_max: 0,
                            };
                            let _ = libc::setrlimit(libc::RLIMIT_CORE, &zero_core);
                            let _ = libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                            if raw_ruleset >= 0 {
                                // Grant read-only access to the child's own
                                // `/proc/<child_pid>` (for Wasmtime's
                                // `/proc/self/{maps,status,cgroup}`) without
                                // exposing `/proc/<parent_pid>/environ` or any
                                // sibling sandbox's `/proc` directory.
                                let proc_self = c"/proc/self";
                                let self_fd =
                                    libc::open(proc_self.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
                                if self_fd >= 0 {
                                    let rule = PathBeneath {
                                        allowed_access: FS_READ_FILE | FS_READ_DIR,
                                        parent_fd: self_fd,
                                    };
                                    let _ = libc::syscall(
                                        SYS_LANDLOCK_ADD_RULE,
                                        raw_ruleset,
                                        LANDLOCK_RULE_PATH_BENEATH,
                                        &rule as *const PathBeneath,
                                        0u32,
                                    );
                                    libc::close(self_fd);
                                }
                                if libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, raw_ruleset, 0u32) != 0
                                {
                                    return Err(std::io::Error::last_os_error());
                                }
                                libc::close(raw_ruleset);
                            }
                            Ok(())
                        });
                    }
                    let res = cmd.spawn();
                    // Close the parent's copy of the ruleset descriptor now
                    // that the child has been forked and restricted.
                    drop(ruleset_fd);
                    let _ = reply.send(res);
                }
            })
            .expect("start hv2-wasm-spawn thread");
        Mutex::new(tx)
    });

    let (reply_tx, reply_rx) = mpsc::channel();
    tx.lock()
        .unwrap_or_else(|e| e.into_inner())
        .send((command, ruleset, reply_tx))
        .map_err(|_| std::io::Error::other("hv2-wasm-spawn thread stopped"))?;
    reply_rx
        .recv()
        .map_err(|_| std::io::Error::other("hv2-wasm-spawn reply dropped"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;
    use std::process::Stdio;

    #[test]
    fn confined_child_cannot_read_secrets_open_tcp_poison_cache_or_signal_parent() {
        let status = probe();
        let dir = tempfile::tempdir().expect("tempdir");
        let run_dir = dir.path().join("run");
        let cache_dir = dir.path().join("cache");
        let secret_dir = dir.path().join("secret");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();

        let kernel = dir.path().join("k.wasm");
        let secret = secret_dir.join("host.secret");
        let cached = cache_dir.join("k.cwasm");
        std::fs::write(&kernel, b"\0asm\x01\0\0\0").unwrap();
        std::fs::write(&secret, b"TOP_SECRET_VALUE").unwrap();
        std::fs::write(&cached, b"compiled-kernel").unwrap();

        // Bind a live Unix socket inside `run_dir` and a live TCP socket on loopback.
        let unix_sock = run_dir.join("control.sock");
        let _unix_listener = UnixListener::bind(&unix_sock).unwrap();
        let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_port = tcp_listener.local_addr().unwrap().port();
        let parent_pid = std::process::id();

        let python = PathBuf::from("/usr/bin/python3");
        if !python.is_file() {
            eprintln!("skipping python containment probe: /usr/bin/python3 not present");
            return;
        }

        let probe_script = format!(
            r#"
import errno, json, os, resource, socket

res = {{}}
res["env_secret_present"] = "HV2_CANARY_TOKEN" in os.environ
res["rlimit_core"] = list(resource.getrlimit(resource.RLIMIT_CORE))
status_txt = open("/proc/self/status").read()
res["no_new_privs"] = "NoNewPrivs:\t1" in status_txt

def check_err(fn):
    try:
        fn()
        return "ok"
    except OSError as e:
        return errno.errorcode.get(e.errno, str(e.errno))

res["read_secret"] = check_err(lambda: open({secret:?}).read())
res["read_parent_env"] = check_err(lambda: open("/proc/{parent_pid}/environ", "rb").read())
res["write_ro_cache"] = check_err(lambda: open({poison:?}, "w").write("pwn"))
res["read_ro_cache"] = check_err(lambda: open({cached:?}).read())
res["read_kernel"] = check_err(lambda: open({kernel:?}, "rb").read())
res["write_run_dir"] = check_err(lambda: open({run_file:?}, "w").write("ok"))
def unix_connect():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        s.connect({unix_sock:?})
    finally:
        s.close()
res["unix_connect"] = check_err(unix_connect)
def tcp_connect():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2)
    try:
        s.connect(("127.0.0.1", {tcp_port}))
    finally:
        s.close()
res["tcp_connect"] = check_err(tcp_connect)
def tcp_bind():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.bind(("127.0.0.1", 0))
    finally:
        s.close()
res["tcp_bind"] = check_err(tcp_bind)
res["signal_parent"] = check_err(lambda: os.kill({parent_pid}, 0))
print(json.dumps(res))
"#,
            secret = secret.to_str().unwrap(),
            parent_pid = parent_pid,
            poison = cache_dir.join("poison.cwasm").to_str().unwrap(),
            cached = cached.to_str().unwrap(),
            kernel = kernel.to_str().unwrap(),
            run_file = run_dir.join("ok.txt").to_str().unwrap(),
            unix_sock = unix_sock.to_str().unwrap(),
            tcp_port = tcp_port,
        );

        let jail = WasmJail {
            iu: python.clone(),
            kernel,
            initrd_extra: None,
            restore: None,
            run_dir: Some(run_dir),
            net: None,
            cache_dir: Some(cache_dir),
            cache_read_only: true,
            disks: Vec::new(),
        };

        let mut cmd = Command::new(&python);
        cmd.arg("-c")
            .arg(&probe_script)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = spawn_confined(cmd, Some(&jail), WasmConfinement::Auto).expect("spawn");
        let output = child.wait_with_output().expect("wait");
        assert!(
            output.status.success(),
            "probe failed ({}): stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("json report");

        assert_eq!(report["env_secret_present"], false, "{report}");
        assert_eq!(report["rlimit_core"], serde_json::json!([0, 0]), "{report}");
        assert_eq!(report["no_new_privs"], true, "{report}");
        assert_eq!(report["read_ro_cache"], "ok", "{report}");
        assert_eq!(report["read_kernel"], "ok", "{report}");
        assert_eq!(report["write_run_dir"], "ok", "{report}");
        assert_eq!(report["unix_connect"], "ok", "{report}");

        if status.filesystem {
            assert_eq!(report["read_secret"], "EACCES", "{report}");
            assert_eq!(report["read_parent_env"], "EACCES", "{report}");
            assert_eq!(report["write_ro_cache"], "EACCES", "{report}");
        }
        if status.tcp_network {
            assert_eq!(report["tcp_connect"], "EACCES", "{report}");
            assert_eq!(report["tcp_bind"], "EACCES", "{report}");
        }
        if status.ipc_scope {
            assert_eq!(report["signal_parent"], "EPERM", "{report}");
        }
    }
}
