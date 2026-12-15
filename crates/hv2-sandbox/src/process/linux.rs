//! Linux confinement: namespaces, cgroup v2, and resource limits.
//!
//! # What is enforced, and by what
//!
//! | Control | Mechanism |
//! | --- | --- |
//! | [`Control::Memory`] | `memory.max` *and* `memory.swap.max` in a cgroup v2 the workload is placed in before `exec`, and a cgroup namespace rooted there (see below) |
//! | [`Control::ProcessCount`] | `pids.max` in the same cgroup (not `RLIMIT_NPROC`: see `Confinement`) |
//! | [`Control::CpuTime`] | `RLIMIT_CPU`, which the kernel turns into `SIGKILL` |
//! | [`Control::CpuRate`] | `cpu.max` in the same cgroup: a quota of CPU time per 100 ms period |
//! | [`Control::WallClock`] | this crate, killing the process group |
//! | [`Control::NetworkIsolation`] | `CLONE_NEWNET`: an empty network namespace with only loopback, down |
//! | [`Control::NetworkProxy`] | the same empty network namespace, with loopback up and one port on it relayed to the host's (see the `relay` module) |
//! | [`Control::FilesystemIsolation`] | `CLONE_NEWNS` plus `pivot_root` onto the root the spec names |
//! | [`Control::ProcessIsolation`] | `CLONE_NEWPID` and `CLONE_NEWIPC`: the workload is PID 1 in its own namespace and cannot see or signal anything outside |
//! | [`Control::NoNewPrivileges`] | `prctl(PR_SET_NO_NEW_PRIVS)` |
//!
//! # Why a limit comes with a cgroup namespace
//!
//! A limit is a file in the workload's cgroup, and the workload runs as the
//! user who made that cgroup, so it owns the file. Without more, a workload
//! that could see `/sys/fs/cgroup` (any run on the host's network, where the
//! sysfs is the host's) wrote `max` to its own `pids.max`, or moved itself
//! into its caller's cgroup, and was under no limit at all. Reproduced with a
//! non-root caller in a delegated subtree, the arrangement a systemd session
//! gives.
//!
//! So a limited workload is put in a cgroup namespace rooted at its cgroup
//! (`CLONE_NEWCGROUP`, in the same `unshare` as everything else, after it has
//! joined the cgroup), with a user namespace when it is not root, mapping its
//! own uid to itself so that nothing else about it changes. On a hierarchy
//! mounted `nsdelegate` (systemd's default) the kernel then refuses it both
//! ways, whatever path it writes through: a namespace's root may not write its
//! own resource files, and no process may be moved across a namespace's
//! boundary. It may still make cgroups below its own and move into them,
//! where the limit still holds, because limits are hierarchical.
//!
//! The probe rehearses both refusals and reports neither control where
//! either is not refused (no `nsdelegate`, no user namespace for a non-root
//! caller). Two things stay open: a workload running as root keeps its
//! capabilities and can `setns` out, as it can out of every namespace here;
//! and a workload that can reach the host's cgroup tree (through
//! `/proc/<pid>/root` of a process of its own user) can write the limit files
//! of *other* cgroups its user owns, such as another workload's. Its own
//! limits hold.
//!
//! # Why `pivot_root` and not `chroot`
//!
//! `chroot` moves the root a path walk starts from and leaves the old root
//! reachable: a process holding a directory descriptor from before the call
//! `fchdir`s to it and walks out, and a process that can `chroot` again does the
//! classic double-chroot escape. That is isolation as a claim and not as a
//! boundary, which is the exact shape of thing this crate exists to stop
//! repeating.
//!
//! `pivot_root` moves the root *mount*. After
//! `pivot_root(".", ".")` and `umount2(".", MNT_DETACH)` — the two-step form
//! that needs no separate `put_old` directory — the old root is not mounted
//! anywhere in this mount namespace, so there is no path to it and no mount for
//! a stale descriptor to resolve against. The remaining way out would be a
//! descriptor the child inherited; every descriptor this crate and `std` open is
//! `O_CLOEXEC`, so `exec` closes all of them and the workload starts holding
//! nothing but its three standard streams.
//!
//! # Ordering
//!
//! Everything happens in the child between `fork` and `exec`, and the order is
//! load-bearing:
//!
//! 1. **Join the cgroup**, while still the original user. After
//!    `CLONE_NEWUSER` the process no longer has permission to write the file.
//! 2. **Resource limits and `no_new_privs`**, which need no privileges.
//! 3. **`unshare`** every namespace in one call, so the kernel creates the user
//!    namespace first and grants the capabilities the others need.
//! 4. **Write the id maps**, which is only possible from inside the new user
//!    namespace and only after `setgroups` is denied.
//! 5. **Fork again**, if a PID namespace was created: `unshare(CLONE_NEWPID)`
//!    puts the *next* child in the new namespace, not the caller. Without this
//!    step the workload would run in the host's PID namespace while the code
//!    claimed otherwise.
//! 6. **`pivot_root`**, if a root was named. After this the host's filesystem
//!    has no name, so it has to come after everything that reads a host path —
//!    `/proc/self/uid_map` above, and the cgroup file above that.
//! 7. **Mount `/proc` and `/sys`**, which must land inside the new root rather
//!    than the old one.
//!    With a limit, `/sys/fs/cgroup` too: a cgroup2 mount made inside the
//!    workload's cgroup namespace, so it shows the workload's own cgroup and
//!    nothing else, and a runtime that sizes itself from `memory.max` reads
//!    the limit it is under.
//! 8. **Drop every capability**, last, because every step above that mounts
//!    needs them and the workload must not have them. It is root in its user
//!    namespace, and root with `CAP_SYS_ADMIN` there owns the mounts made
//!    above: it could remount a read-only mount writable and write through it
//!    to the host.
//!
//! # Async-signal-safety
//!
//! The code between `fork` and `exec` runs in a child that may share memory
//! with a multi-threaded parent, so it must not allocate or take locks. Every
//! string it needs is built in the parent and captured; it uses only raw
//! `libc` calls.

use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{
    Bind, Control, Controls, FilesystemPolicy, NetworkPolicy, RunIo, SandboxCommand, SandboxError,
    SandboxOutput, SandboxSpec,
};

use super::driver;

pub(crate) mod ids;
mod relay;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) mod syscall_shield;

/// Distinguishes the scratch directories this process creates — cgroups for a
/// run, and the throwaway roots the filesystem probe pivots into — from each
/// other and from another process's.
static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

/// The most common reason a namespace probe fails on a stock distribution,
/// named so an operator is not left with only its symptom.
///
/// Ubuntu 23.10 and later let an unprivileged process create a user namespace
/// but give it no capabilities inside, so the next step -- writing its id maps
/// -- is what fails. Found on GitHub's `ubuntu-latest` runner, where every
/// namespace-based control came back unenforced with nothing in the reason
/// pointing at AppArmor.
fn userns_restriction() -> Option<&'static str> {
    let value =
        std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").ok()?;
    (value.trim() == "1").then_some(
        "; this host's AppArmor restricts unprivileged user namespaces \
         (kernel.apparmor_restrict_unprivileged_userns = 1, the default since Ubuntu 23.10): \
         one can be created but holds no capabilities. Set the sysctl to 0, give the \
         calling program an AppArmor profile that allows user namespaces, or use the \
         microVM sandbox",
    )
}

/// Probe what this kernel actually allows.
///
/// Every answer comes from trying the thing. A kernel with unprivileged user
/// namespaces disabled, or a container with no writable cgroup delegation,
/// enforces less than the same code on the next machine, and a caller has to
/// be told which machine it is on.
pub(super) fn probe() -> Controls {
    let restricted = userns_restriction().unwrap_or("");
    let mut controls = Controls::none()
        // Always available: these need no privileges and no configuration.
        .with(Control::CpuTime)
        .with(Control::WallClock);

    // Path confinement is the same mechanism with a root made for the run,
    // and path denial is a mount in the same namespace, so both are there
    // exactly when filesystem isolation is.
    controls = match can_isolate_filesystem() {
        Ok(()) => controls
            .with(Control::FilesystemIsolation)
            .with(Control::PathConfinement)
            .with(Control::PathDenial),
        Err(e) => {
            let why = format!("the filesystem could not be isolated: {e}{restricted}");
            controls
                .without(Control::FilesystemIsolation, why.clone())
                .without(Control::PathConfinement, why.clone())
                .without(Control::PathDenial, why)
        }
    };

    controls = controls.without(
        Control::UiIsolation,
        "this backend puts no boundary around a display server: a workload that can reach \
         its socket can use it. Deny the network and confine its paths, or use the microVM \
         sandbox",
    );

    controls = match can_isolate_network() {
        Ok(()) => controls.with(Control::NetworkIsolation),
        Err(e) => controls.without(
            Control::NetworkIsolation,
            format!("the network could not be isolated: {e}{restricted}"),
        ),
    };

    // The same namespace with one port let through, so it is there only
    // where the namespace is, and where the port can be put in it.
    controls = match can_isolate_network().and_then(|()| relay::probe()) {
        Ok(()) => controls.with(Control::NetworkProxy),
        Err(e) => controls.without(
            Control::NetworkProxy,
            format!("the network could not be kept to one port: {e}{restricted}"),
        ),
    };

    controls = match can_isolate_processes() {
        Ok(()) => controls.with(Control::ProcessIsolation),
        Err(e) => controls.without(
            Control::ProcessIsolation,
            format!("processes could not be isolated: {e}{restricted}"),
        ),
    };

    controls = match can_set_no_new_privs() {
        Ok(()) => controls.with(Control::NoNewPrivileges),
        Err(e) => controls.without(
            Control::NoNewPrivileges,
            format!("PR_SET_NO_NEW_PRIVS was refused: {e}"),
        ),
    };

    match CgroupScope::probe() {
        Ok(Delegated {
            contained: Err(why),
            ..
        }) => {
            let reason =
                format!("a workload could lift a cgroup limit it was put under: {why}{restricted}");
            controls = controls
                .without(Control::Memory, reason.clone())
                .without(Control::ProcessCount, reason.clone())
                .without(Control::CpuRate, reason);
        }
        Ok(available) => {
            controls = if available.memory {
                controls.with(Control::Memory)
            } else {
                controls.without(
                    Control::Memory,
                    "the memory controller is not delegated here. Enabling it in the \
                     caller's own cgroup.subtree_control will not work -- cgroup v2 \
                     refuses that for any cgroup holding processes -- so either run \
                     from a cgroup that already delegates it, or grant write access \
                     to a parent that does",
                )
            };
            controls = if available.pids {
                controls.with(Control::ProcessCount)
            } else {
                controls.without(
                    Control::ProcessCount,
                    "the pids controller is not delegated here. Enabling it in the \
                     caller's own cgroup.subtree_control will not work -- cgroup v2 \
                     refuses that for any cgroup holding processes -- so either run \
                     from a cgroup that already delegates it, or grant write access \
                     to a parent that does",
                )
            };
            controls = if available.cpu {
                controls.with(Control::CpuRate)
            } else {
                controls.without(
                    Control::CpuRate,
                    "the cpu controller is not delegated here. Enabling it in the \
                     caller's own cgroup.subtree_control will not work -- cgroup v2 \
                     refuses that for any cgroup holding processes -- so either run \
                     from a cgroup that already delegates it, or grant write access \
                     to a parent that does",
                )
            };
        }
        Err(e) => {
            // The raw error ("Permission denied") says what failed and not what
            // to do. The usual cause is running as a user whose session does
            // not own a cgroup -- a CI runner, a service without Delegate=yes.
            let reason = format!(
                "no writable cgroup v2 hierarchy: {e}. Run inside a cgroup delegated to \
                 this user (for example `systemd-run --user --scope -p Delegate=yes ...`, \
                 or a service with Delegate=yes), or use the microVM sandbox"
            );
            controls = controls
                .without(Control::Memory, reason.clone())
                .without(Control::ProcessCount, reason.clone())
                .without(Control::CpuRate, reason);
        }
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        controls = match syscall_shield::probe() {
            Ok(()) => controls.with(Control::SyscallShield),
            Err(why) => controls.without(Control::SyscallShield, why),
        };
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        controls = controls.without(
            Control::SyscallShield,
            "syscall shields list call numbers for x86-64 and arm64 only",
        );
    }

    controls
}

/// Whether the full process-isolation sequence works here.
///
/// A PID namespace alone is not what [`Control::ProcessIsolation`] claims.
/// Running this on a real kernel showed why: the workload was correctly PID 1
/// in its own namespace and `/proc` still listed 48 host processes, because
/// `/proc` was mounted in the *host's* PID namespace and inherited. "Cannot
/// signal" was true and "cannot see" was not.
///
/// So the probe rehearses the whole thing — namespaces, the second fork that
/// actually enters the PID namespace, and the `/proc` remount — and reports
/// the control only if all of it worked.
fn can_isolate_processes() -> std::io::Result<()> {
    // SAFETY: the child only makes syscalls and _exit; it never allocates or
    // touches state shared with this process.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(std::io::Error::last_os_error()),
        0 => {
            let flags =
                libc::CLONE_NEWUSER | libc::CLONE_NEWPID | libc::CLONE_NEWIPC | libc::CLONE_NEWNS;
            if unsafe { libc::unshare(flags) } != 0 {
                unsafe { libc::_exit(1) };
            }
            // The PID namespace only takes effect for the next child.
            let inner = unsafe { libc::fork() };
            if inner < 0 {
                unsafe { libc::_exit(1) };
            }
            if inner > 0 {
                let mut status = 0;
                unsafe { libc::waitpid(inner, &mut status, 0) };
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    1
                };
                unsafe { libc::_exit(code) };
            }
            let ok = remount_namespaced_filesystems(true, false).is_ok();
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        _ => {
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::other(
                    "a PID namespace with its own /proc could not be created",
                ))
            }
        }
    }
}

/// Give the new namespaces the pseudo-filesystems that describe them.
///
/// `/proc` and `/sys` are not ordinary directories: each is a view of the
/// namespace it was *mounted in*. Inherit them and a workload reads the host
/// process table and the host network interfaces while being genuinely unable
/// to signal or reach either. Both halves of this were found by running on a
/// real kernel: `/proc` listed 48 host processes and `/sys/class/net` listed
/// the host interfaces, while `$$` was 1 and netlink showed only loopback.
/// Half an isolation claim is the kind this crate refuses to make.
fn remount_namespaced_filesystems(new_pid_ns: bool, new_net_ns: bool) -> std::io::Result<()> {
    if !new_pid_ns && !new_net_ns {
        return Ok(());
    }
    make_mounts_private()?;
    mount_namespaced_filesystems(new_pid_ns, new_net_ns)
}

/// Detach this mount namespace's propagation from the host's.
///
/// Without it every mount made below would be visible to the host mount
/// namespace, and `pivot_root` refuses to run at all while the root is shared.
fn make_mounts_private() -> std::io::Result<()> {
    // SAFETY: every pointer is a NUL-terminated literal that outlives the call.
    if unsafe {
        libc::mount(
            c"none".as_ptr(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Mount `/proc` and `/sys` so they describe *these* namespaces.
///
/// Split from [`make_mounts_private`] because when a root is pivoted into,
/// these go inside the new root instead (see [`pivot_into`]), at the paths the
/// plan carries, while making the mounts private still happens first.
fn mount_namespaced_filesystems(new_pid_ns: bool, new_net_ns: bool) -> std::io::Result<()> {
    mount_proc_and_sys(
        new_pid_ns.then_some(c"/proc"),
        new_net_ns.then_some(c"/sys"),
    )
}

/// Mount a fresh `proc` at `proc_at` and `sysfs` at `sys_at`, where given.
fn mount_proc_and_sys(proc_at: Option<&CStr>, sys_at: Option<&CStr>) -> std::io::Result<()> {
    if let Some(target) = proc_at {
        // SAFETY: as above.
        if unsafe {
            libc::mount(
                c"proc".as_ptr(),
                target.as_ptr(),
                c"proc".as_ptr(),
                0,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }

    if let Some(target) = sys_at {
        // sysfs is bound to the network namespace it is mounted in, which is
        // what makes /sys/class/net show the host interfaces otherwise.
        // SAFETY: as above.
        if unsafe {
            libc::mount(
                c"sysfs".as_ptr(),
                target.as_ptr(),
                c"sysfs".as_ptr(),
                0,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }

    Ok(())
}

/// Whether the full network-isolation sequence works here.
///
/// Rehearses the sysfs remount as well as the namespace, for the same reason
/// [`can_isolate_processes`] rehearses `/proc`.
fn can_isolate_network() -> std::io::Result<()> {
    // SAFETY: the child only makes syscalls and _exit.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(std::io::Error::last_os_error()),
        0 => {
            let flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNET | libc::CLONE_NEWNS;
            if unsafe { libc::unshare(flags) } != 0 {
                unsafe { libc::_exit(1) };
            }
            let ok = remount_namespaced_filesystems(false, true).is_ok();
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        _ => {
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::other(
                    "a network namespace with its own sysfs could not be created",
                ))
            }
        }
    }
}

/// One host path made visible read-only inside the new root.
///
/// Both paths are host paths, resolved and NUL-terminated in the parent,
/// because the bind happens before the pivot — at which point the host paths
/// still mean something — and the child may not allocate.
struct BindMount {
    source: CString,
    target: CString,
    /// Left writable, where the others are made read-only.
    writable: bool,
}

/// A path covered so the workload does not reach what is there.
///
/// A directory gets an empty filesystem over it that nobody may enter; a
/// file gets the null device over it, since nothing but a file can be
/// mounted on one, and reads as empty. Either way the path is still there:
/// covered, not removed.
struct Mask {
    target: CString,
    directory: bool,
}

/// Cover `mask`'s path. After [`drop_capabilities`] the workload cannot take
/// the cover off, and in a user namespace of its own the kernel locks it.
fn cover(mask: &Mask) -> std::io::Result<()> {
    // SAFETY: every pointer is a NUL-terminated string that outlives the call.
    let mounted = unsafe {
        if mask.directory {
            libc::mount(
                c"tmpfs".as_ptr(),
                mask.target.as_ptr(),
                c"tmpfs".as_ptr(),
                libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                c"size=4k,mode=000".as_ptr().cast(),
            )
        } else {
            libc::mount(
                c"/dev/null".as_ptr(),
                mask.target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        }
    };
    if mounted != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The covers for `denied`, as paths the child can mount on before any
/// pivot.
///
/// With no `root` the workload keeps the host's filesystem and each path is
/// covered where it is. With one, a path is covered where it will appear
/// inside, which is under one of its mounts. One under none of them does
/// not appear there at all, is already closed, and needs nothing.
fn plan_masks(
    denied: &[PathBuf],
    root: Option<&Path>,
    mounted: &[&PathBuf],
) -> Result<Vec<Mask>, SandboxError> {
    let mut masks = Vec::with_capacity(denied.len());
    for path in denied {
        let (target, directory) = match root {
            None => (path.clone(), path.is_dir()),
            Some(root) => {
                let inside = root.join(path.strip_prefix("/").unwrap_or(path));
                if !mounted.iter().any(|source| path.starts_with(source)) {
                    continue;
                }
                (inside, path.is_dir())
            }
        };
        masks.push(Mask {
            target: cstring_or_invalid(&target)?,
            directory,
        });
    }
    Ok(masks)
}

/// An empty directory made to be one run's root, and removed after it.
///
/// What a workload confined to its granted paths is rooted in. The mounts
/// that fill it exist only in the workload's own mount namespace, so on the
/// host it holds nothing but the empty mount points, and removing it removes
/// only those.
struct PrivateRoot(PathBuf);

impl PrivateRoot {
    fn create() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "hv2-sandbox-root-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        // Not left over from a process that had this ID before.
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for PrivateRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// [`crate::UpperMount::mount`].
type UpperMountFn = std::sync::Arc<dyn Fn() -> std::io::Result<()> + Send + Sync>;

/// Everything the child needs to build and enter the new root.
struct FilesystemPlan {
    /// The directory that becomes `/`, as a host path.
    new_root: CString,
    /// overlayfs's options, when the root is an image under a sandbox's
    /// changes ([`FilesystemPolicy::Layered`]): mounted on `new_root`, an
    /// empty directory, in place of binding it onto itself.
    overlay: Option<CString>,
    /// Mounts the file system holding the overlay's upper and work
    /// directories, just before the overlay ([`crate::UpperMount`]).
    upper_mount: Option<UpperMountFn>,
    /// A `/dev` of the sandbox's own, made before the binds: see
    /// [`mount_devices`].
    devices: Option<DevicePlan>,
    /// Binds to place inside it, in the order the caller gave: the
    /// read-only ones, then the writable ones.
    binds: Vec<BindMount>,
    /// Denied paths, covered once the binds they may be under are in place.
    masks: Vec<Mask>,
    /// Where to `chdir` once inside, interpreted in the *new* root.
    ///
    /// The caller's working directory cannot be handed to `Command::current_dir`
    /// when a root is pivoted into: `std` applies it before the `pre_exec`
    /// closure runs, so it would resolve against the host's filesystem and then
    /// be thrown away by the pivot. Silently landing the workload somewhere
    /// other than where it asked is the class of quiet substitution this crate
    /// refuses, so it is applied here instead, and a directory that does not
    /// exist inside the root fails the spawn.
    working_dir: Option<CString>,
    /// Where a fresh `/proc` and `/sys` go, as host paths inside `new_root`,
    /// when the workload has a PID or network namespace of its own. Mounted
    /// *before* the pivot: see [`pivot_into`].
    proc_target: Option<CString>,
    sys_target: Option<CString>,
}

/// The kernel's `struct mount_attr`, which `libc` does not declare.
///
/// Field order and width are the kernel's ABI; the size is passed to the
/// syscall so a future kernel that grew the struct still gets an unambiguous
/// answer about which version this is.
#[repr(C)]
#[derive(Default)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// `MOUNT_ATTR_RDONLY`.
const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
/// `MOUNT_ATTR_NOSUID`.
const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
/// `AT_RECURSIVE`: apply to every mount in the subtree, not just its top.
const AT_RECURSIVE: libc::c_long = 0x8000;

/// Make `target` and everything mounted under it read-only, and `nosuid`.
///
/// `nosuid` because a read-only mount of host paths is exactly where a setuid
/// binary would be, and a workload that was told it cannot gain privileges
/// should not be handed one — it costs nothing here and this is the only place
/// the mount flags are chosen.
fn set_subtree_read_only(target: &CString) -> std::io::Result<()> {
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID,
        ..MountAttr::default()
    };
    // The integer arguments are widened here rather than left to the variadic
    // call: `syscall` reads each as a `long`, and a 32-bit argument leaves the
    // top half of the register undefined.
    // SAFETY: `target` is NUL-terminated and outlives the call, and `attr` is
    // fully initialised with its size passed explicitly.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::c_long::from(libc::AT_FDCWD),
            target.as_ptr(),
            AT_RECURSIVE,
            std::ptr::addr_of!(attr),
            std::mem::size_of::<MountAttr>() as libc::c_long,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Build the new root and enter it, leaving the old one unmounted.
///
/// Async-signal-safe: every path is a `CString` built in the parent, and this
/// makes only syscalls.
fn pivot_into(plan: &FilesystemPlan) -> std::io::Result<()> {
    // `pivot_root` requires the new root to be a mount point. An overlay
    // mounted there is one; otherwise binding the directory onto itself makes
    // it one without the caller having to have mounted anything.
    // The writable layer's own file system first, when it has one: the
    // overlay's upper and work directories are on it.
    if let Some(mount) = &plan.upper_mount {
        mount()?;
    }
    // SAFETY: every pointer is a NUL-terminated string owned by `plan`.
    let mounted = unsafe {
        match &plan.overlay {
            Some(options) => libc::mount(
                c"overlay".as_ptr(),
                plan.new_root.as_ptr(),
                c"overlay".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV,
                options.as_ptr().cast(),
            ),
            None => libc::mount(
                plan.new_root.as_ptr(),
                plan.new_root.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND | libc::MS_REC,
                std::ptr::null(),
            ),
        }
    };
    if mounted != 0 {
        return Err(std::io::Error::last_os_error());
    }

    if let Some(devices) = &plan.devices {
        mount_devices(devices)?;
    }

    for bind in &plan.binds {
        // Recursive, and not by preference. Inside a user namespace the kernel
        // refuses to create a mount that would hide a mount the namespace's
        // creator cannot unmount, so a plain `MS_BIND` of a directory with
        // anything mounted underneath it fails outright with `EINVAL` — which
        // is how this was found: `/usr` on the kernel this was written against
        // has three submounts under `/usr/lib`.
        // SAFETY: as above.
        if unsafe {
            libc::mount(
                bind.source.as_ptr(),
                bind.target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND | libc::MS_REC,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // Now make the whole subtree read-only. `mount(MS_REMOUNT | MS_RDONLY)`
        // will not do: it changes the top mount only, so on the tree above it
        // would leave `/usr/lib/wsl/lib` writable inside a mount the caller was
        // told is read-only — the precise shape of half-true claim this crate
        // exists to stop making. `mount_setattr` with `AT_RECURSIVE` covers
        // every submount, and a kernel too old to have it (pre-5.12) is
        // reported as unable to isolate the filesystem rather than quietly
        // given the weaker version.
        if !bind.writable {
            set_subtree_read_only(&bind.target)?;
        }
    }

    for mask in &plan.masks {
        cover(mask)?;
    }

    // The new /proc and /sys go in now, inside the new root, and not after the
    // pivot. A user namespace may mount proc or sysfs only while one that is
    // fully visible already exists in its mount namespace (the kernel's
    // mount_too_revealing), and after the old root is detached none does:
    // GitHub's ubuntu-latest refused the post-pivot mount with EPERM, while a
    // WSL2 kernel happened to allow it. Mounted here, both move with the tree.
    mount_proc_and_sys(plan.proc_target.as_deref(), plan.sys_target.as_deref())?;

    // SAFETY: `new_root` is NUL-terminated and owned by `plan`.
    if unsafe { libc::chdir(plan.new_root.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    // pivot_root(".", ".") is the form that needs no separate put_old
    // directory: the old root ends up stacked over the new one at "/", and the
    // umount below removes it. The working directory is what keeps "." naming
    // the old root across the call.
    // SAFETY: raw syscall with two NUL-terminated literals.
    if unsafe { libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    // Until this succeeds the host root is still mounted and still reachable,
    // so a failure here is a failure of the whole control.
    // SAFETY: as above.
    if unsafe { libc::umount2(c".".as_ptr(), libc::MNT_DETACH) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    let destination = plan
        .working_dir
        .as_ref()
        .map_or(c"/".as_ptr(), |dir| dir.as_ptr());
    // SAFETY: as above.
    if unsafe { libc::chdir(destination) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

/// Whether this host can actually pivot into a root and lose the old one.
///
/// Rehearses the whole sequence in a throwaway child and then asks the two
/// questions that decide whether the claim is true: is a file inside the new
/// root visible, and is a file outside it gone. A probe that stopped at
/// "`pivot_root` returned 0" would report the control on a host where the old
/// root was still reachable, which is the failure mode this crate keeps
/// finding.
fn can_isolate_filesystem() -> std::io::Result<()> {
    let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let base =
        std::env::temp_dir().join(format!("hv2-sandbox-fsprobe-{}-{seq}", std::process::id()));
    let root = base.join("root");
    // A file inside the root the child should still see, and one outside it,
    // named by its absolute host path, that must have become unreachable.
    std::fs::create_dir_all(&root)?;
    std::fs::create_dir_all(root.join("ro"))?;
    std::fs::create_dir_all(root.join("covered"))?;
    std::fs::write(
        root.join("covered-file"),
        b"host
",
    )?;
    let outside = base.join("outside");
    let read_only = base.join("read-only");
    std::fs::create_dir_all(&read_only)?;
    std::fs::write(&outside, b"host\n")?;
    std::fs::write(root.join("inside"), b"sandbox\n")?;

    let result = run_filesystem_probe(&root, &outside, &read_only);
    let _ = std::fs::remove_dir_all(&base);
    result
}

/// The forking half of [`can_isolate_filesystem`], split out so the temporary
/// directory is cleaned up on every path.
fn run_filesystem_probe(root: &Path, outside: &Path, read_only: &Path) -> std::io::Result<()> {
    let plan = FilesystemPlan {
        new_root: path_to_cstring(root)?,
        overlay: None,
        upper_mount: None,
        devices: None,
        // The read-only bind is rehearsed too, because `FilesystemPolicy`
        // offers it and a host that can pivot but cannot make a subtree
        // read-only would enforce only half of what the control promises.
        binds: vec![BindMount {
            source: path_to_cstring(read_only)?,
            target: path_to_cstring(&root.join("ro"))?,
            writable: false,
        }],
        // Both covers a denied path can get are rehearsed with the rest: path
        // denial is reported with this control, so a host that refused either
        // mount must not report it.
        masks: vec![
            Mask {
                target: path_to_cstring(&root.join("covered"))?,
                directory: true,
            },
            Mask {
                target: path_to_cstring(&root.join("covered-file"))?,
                directory: false,
            },
        ],
        working_dir: None,
        proc_target: None,
        sys_target: None,
    };
    let outside = path_to_cstring(outside)?;

    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let uid_map = format!("0 {uid} 1\n").into_bytes();
    let gid_map = format!("0 {gid} 1\n").into_bytes();

    // SAFETY: the child only makes syscalls and _exit.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(std::io::Error::last_os_error()),
        0 => {
            let code = filesystem_probe_child(&plan, &outside, &uid_map, &gid_map);
            unsafe { libc::_exit(code) };
        }
        _ => {
            let mut status = 0;
            // SAFETY: `pid` is our child.
            unsafe { libc::waitpid(pid, &mut status, 0) };
            if !libc::WIFEXITED(status) {
                return Err(std::io::Error::other("the probe child died unexpectedly"));
            }
            match libc::WEXITSTATUS(status) {
                0 => Ok(()),
                1 => Err(std::io::Error::other(
                    "unshare(CLONE_NEWUSER|CLONE_NEWNS) was refused; this kernel does not \
                     permit unprivileged user namespaces (check \
                     /proc/sys/kernel/unprivileged_userns_clone and \
                     /proc/sys/user/max_user_namespaces)",
                )),
                2 => Err(std::io::Error::other(
                    "the user namespace id maps could not be written",
                )),
                3 => Err(std::io::Error::other(
                    "the mount namespace could not be detached from the host's propagation",
                )),
                4 => Err(std::io::Error::other(
                    "a read-only bind mount, or pivot_root onto the prepared directory, \
                     was refused (a kernel older than 5.12 has no mount_setattr and cannot \
                     make a mounted subtree read-only)",
                )),
                5 => Err(std::io::Error::other(
                    "a file inside the new root was not visible after pivot_root",
                )),
                6 => Err(std::io::Error::other(
                    "a file outside the new root was still reachable after pivot_root, \
                     so the old root had not gone away",
                )),
                7 => Err(std::io::Error::other(
                    "a mount asked for read-only accepted a write",
                )),
                other => Err(std::io::Error::other(format!(
                    "the probe child exited {other}"
                ))),
            }
        }
    }
}

/// The probe's child. Returns the exit code its parent decodes above.
fn filesystem_probe_child(
    plan: &FilesystemPlan,
    outside: &CString,
    uid_map: &[u8],
    gid_map: &[u8],
) -> libc::c_int {
    // SAFETY: unshare takes only flags.
    if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
        return 1;
    }
    let _ = write_path(c"/proc/self/setgroups", b"deny");
    if write_path(c"/proc/self/uid_map", uid_map).is_err()
        || write_path(c"/proc/self/gid_map", gid_map).is_err()
    {
        return 2;
    }
    if make_mounts_private().is_err() {
        return 3;
    }
    if pivot_into(plan).is_err() {
        return 4;
    }
    // SAFETY: both pointers are NUL-terminated and outlive the call.
    if unsafe { libc::access(c"/inside".as_ptr(), libc::F_OK) } != 0 {
        return 5;
    }
    // SAFETY: as above.
    if unsafe { libc::access(outside.as_ptr(), libc::F_OK) } == 0 {
        return 6;
    }
    // SAFETY: as above; the descriptor is closed on every path that opens one.
    let fd = unsafe { libc::open(c"/ro/probe".as_ptr(), libc::O_WRONLY | libc::O_CREAT, 0o600) };
    if fd >= 0 {
        // SAFETY: `fd` is open and closed exactly once.
        unsafe { libc::close(fd) };
        return 7;
    }
    0
}

/// The containment probe's child. Returns the exit code its parent decodes in
/// [`CgroupScope::rehearse_containment`].
fn containment_probe_child(
    procs: &CString,
    limit: &CString,
    parent_procs: &CString,
    id_maps: Option<(&[u8], &[u8])>,
) -> libc::c_int {
    if write_file(procs, b"0").is_err() {
        return 1;
    }
    let mut flags = libc::CLONE_NEWCGROUP | libc::CLONE_NEWNS;
    if id_maps.is_some() {
        flags |= libc::CLONE_NEWUSER;
    }
    // SAFETY: unshare takes only flags.
    if unsafe { libc::unshare(flags) } != 0 {
        return 2;
    }
    if let Some((uid_map, gid_map)) = id_maps {
        let _ = write_path(c"/proc/self/setgroups", b"deny");
        if write_path(c"/proc/self/uid_map", uid_map).is_err()
            || write_path(c"/proc/self/gid_map", gid_map).is_err()
        {
            return 3;
        }
    }
    if make_mounts_private().is_err() {
        return 4;
    }
    if write_file(limit, b"max").is_ok() {
        return 5;
    }
    if write_file(parent_procs, b"0").is_ok() {
        return 6;
    }
    if mount_own_cgroup().is_err() {
        return 7;
    }
    0
}

/// Mount cgroup2 at `/sys/fs/cgroup`, from inside the workload's cgroup
/// namespace, so that it shows the workload's own cgroup as its root and
/// nothing above or beside it. No `/sys/fs/cgroup` (a root of the caller's
/// with no `/sys`) is not an error: there is then no tree to show.
///
/// An empty tmpfs goes there first. On the host's sysfs `/sys/fs/cgroup` is
/// already the root of a cgroup2 mount, and `mount(2)` refuses a filesystem
/// on the root of a mount of the same superblock (EBUSY), which cgroup2 in a
/// namespace is. With the tmpfs under it, it is mounted on that instead.
fn mount_own_cgroup() -> std::io::Result<()> {
    for (source, fstype) in [(c"tmpfs", c"tmpfs"), (c"cgroup2", c"cgroup2")] {
        // SAFETY: every pointer is a NUL-terminated literal.
        if unsafe {
            libc::mount(
                source.as_ptr(),
                c"/sys/fs/cgroup".as_ptr(),
                fstype.as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                std::ptr::null(),
            )
        } != 0
        {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENOENT) {
                return Ok(());
            }
            return Err(e);
        }
    }
    Ok(())
}

/// Turn a [`FilesystemPolicy::Isolated`] into something the child can apply.
///
/// Everything that can be checked or created from the host side happens here,
/// where a failure is still a refusal to run rather than a half-confined
/// workload: the root must exist, every read-only source must exist, and the
/// mount points inside the root are created, because a bind mount onto a path
/// that is not there fails and `mkdir` after the pivot would be too late.
fn plan_filesystem(
    root: &Path,
    read_only: &[PathBuf],
    read_write: &[PathBuf],
    denied: &[PathBuf],
    working_dir: Option<&Path>,
    need_proc: bool,
    need_sys: bool,
) -> Result<FilesystemPlan, SandboxError> {
    let invalid = |message: String| SandboxError::InvalidSpec(message);

    if !root.is_absolute() {
        return Err(invalid(format!(
            "the sandbox root {} must be an absolute path",
            root.display()
        )));
    }
    if !root.is_dir() {
        return Err(invalid(format!(
            "the sandbox root {} does not exist or is not a directory; this backend mounts \
             a root, it does not build one",
            root.display()
        )));
    }

    let mut binds = Vec::with_capacity(read_only.len() + read_write.len());
    let mounts = read_only
        .iter()
        .map(|path| (path, false))
        .chain(read_write.iter().map(|path| (path, true)));
    for (source, writable) in mounts {
        if !source.is_absolute() {
            return Err(invalid(format!(
                "the mounted path {} must be absolute",
                source.display()
            )));
        }
        let metadata = std::fs::metadata(source).map_err(|e| {
            invalid(format!(
                "the path {} cannot be mounted: {e}",
                source.display()
            ))
        })?;

        // Mirrored at the same path inside the root, so a workload finds
        // /usr/bin/sh where it expects it and the caller does not have to
        // describe a mapping it would then have to keep in step.
        let relative = source.strip_prefix("/").map_err(|_| {
            invalid(format!(
                "the mounted path {} must be absolute",
                source.display()
            ))
        })?;
        let target = root.join(relative);
        let created = if metadata.is_dir() {
            std::fs::create_dir_all(&target)
        } else {
            target
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(&target)
                        .map(drop)
                })
        };
        created.map_err(|e| {
            invalid(format!(
                "the mount point {} could not be created: {e}",
                target.display()
            ))
        })?;

        binds.push(BindMount {
            source: cstring_or_invalid(source)?,
            target: cstring_or_invalid(&target)?,
            writable,
        });
    }

    // /proc and /sys are mounted after the pivot, so their mount points have to
    // exist inside the root by then.
    for (needed, name) in [(need_proc, "proc"), (need_sys, "sys")] {
        if needed {
            let path = root.join(name);
            std::fs::create_dir_all(&path).map_err(|e| {
                invalid(format!(
                    "the mount point {} could not be created: {e}",
                    path.display()
                ))
            })?;
        }
    }

    let mounted: Vec<&PathBuf> = read_only.iter().chain(read_write).collect();
    Ok(FilesystemPlan {
        new_root: cstring_or_invalid(root)?,
        overlay: None,
        upper_mount: None,
        devices: None,
        binds,
        masks: plan_masks(denied, Some(root), &mounted)?,
        working_dir: working_dir.map(cstring_or_invalid).transpose()?,
        proc_target: need_proc
            .then(|| cstring_or_invalid(&root.join("proc")))
            .transpose()?,
        sys_target: need_sys
            .then(|| cstring_or_invalid(&root.join("sys")))
            .transpose()?,
    })
}

/// The three directories of a [`FilesystemPolicy::Layered`] root, and what
/// is mounted inside it.
struct Layers<'a> {
    image: &'a Path,
    changes: &'a Path,
    work: &'a Path,
    binds: &'a [Bind],
    upper: Option<&'a crate::UpperMount>,
}

/// Refuse an [`crate::UpperMount`] whose paths overlayfs could not be given
/// or that point outside its mount.
fn check_upper_mount(upper: &crate::UpperMount) -> Result<(), SandboxError> {
    let invalid = |message: String| SandboxError::InvalidSpec(message);
    if !upper.target.is_absolute() {
        return Err(invalid(format!(
            "the writable layer's mount point {} must be an absolute path",
            upper.target.display()
        )));
    }
    match std::fs::symlink_metadata(&upper.target) {
        Ok(m) if m.is_dir() => {}
        _ => {
            return Err(invalid(format!(
                "the writable layer's mount point {} does not exist or is not a directory",
                upper.target.display()
            )))
        }
    }
    for (what, dir) in [("upper", &upper.upper_dir), ("work", &upper.work_dir)] {
        if !dir.starts_with(&upper.target) || dir == &upper.target {
            return Err(invalid(format!(
                "the writable layer's {what} directory {} is not under its mount point {}",
                dir.display(),
                upper.target.display()
            )));
        }
        if dir.to_string_lossy().contains([',', ':', '\\']) {
            return Err(invalid(format!(
                "the writable layer's {what} directory {} has a comma, colon or backslash, \
                 which overlayfs's options cannot carry",
                dir.display()
            )));
        }
    }
    Ok(())
}

/// Turn a [`FilesystemPolicy::Layered`] into something the child can apply:
/// overlayfs on `root`, an empty directory made for this run.
///
/// Mount points the image lacks are made in `changes`, from here, as the
/// caller. `changes` is the workload's own from an earlier run, so it may
/// hold symbolic links the workload planted to send exactly these writes
/// somewhere else on the host: a link on the way to a mount point, in the
/// changes or in the image, is refused, and nothing is followed.
fn plan_layered(
    root: &Path,
    layers: &Layers<'_>,
    working_dir: Option<&Path>,
    need_proc: bool,
    need_sys: bool,
    in_user_namespace: bool,
) -> Result<FilesystemPlan, SandboxError> {
    let invalid = |message: String| SandboxError::InvalidSpec(message);
    for (what, dir) in [
        ("image", layers.image),
        ("changes", layers.changes),
        ("work", layers.work),
    ] {
        if !dir.is_absolute() {
            return Err(invalid(format!(
                "the layered root's {what} directory {} must be an absolute path",
                dir.display()
            )));
        }
        // overlayfs's options are one string: a comma ends an option and a
        // colon separates lower directories.
        if dir.to_string_lossy().contains([',', ':', '\\']) {
            return Err(invalid(format!(
                "the layered root's {what} directory {} has a comma, colon or backslash, \
                 which overlayfs's options cannot carry",
                dir.display()
            )));
        }
        match std::fs::symlink_metadata(dir) {
            Ok(m) if m.is_dir() => {}
            _ => {
                return Err(invalid(format!(
                    "the layered root's {what} directory {} does not exist or is not a \
                     directory",
                    dir.display()
                )))
            }
        }
    }

    let mut binds = Vec::with_capacity(layers.binds.len());
    for bind in layers.binds {
        let metadata = std::fs::metadata(&bind.host).map_err(|e| {
            invalid(format!(
                "the path {} cannot be mounted: {e}",
                bind.host.display()
            ))
        })?;
        if !bind.host.is_absolute() {
            return Err(invalid(format!(
                "the mounted path {} must be absolute",
                bind.host.display()
            )));
        }
        let relative = inside_path(&bind.inside)?;
        // The sandbox's /dev is a filesystem of its own, mounted first; a
        // mount point made in the changes would be under it, and hidden.
        if relative.starts_with("dev") {
            return Err(invalid(format!(
                "nothing is mounted under /dev, which is the sandbox's own: {}",
                bind.inside.display()
            )));
        }
        make_mount_point(layers, &relative, metadata.is_dir())?;
        binds.push(BindMount {
            source: cstring_or_invalid(&bind.host)?,
            target: cstring_or_invalid(&root.join(&relative))?,
            writable: bind.writable,
        });
    }
    for (needed, name) in [(need_proc, "proc"), (need_sys, "sys")] {
        if needed {
            make_mount_point(layers, Path::new(name), true)?;
        }
    }
    make_mount_point(layers, Path::new("dev"), true)?;
    let devices = DevicePlan::under(root)?;

    // Through the mount, when the writable layer is a file system the child
    // mounts itself; the directories themselves otherwise.
    let (upper_dir, work_dir) = match layers.upper {
        Some(upper) => {
            check_upper_mount(upper)?;
            (upper.upper_dir.as_path(), upper.work_dir.as_path())
        }
        None => (layers.changes, layers.work),
    };
    let mut options = format!(
        "lowerdir={},upperdir={},workdir={}",
        layers.image.display(),
        upper_dir.display(),
        work_dir.display()
    );
    // In a user namespace overlayfs keeps what it records in `user.`
    // extended attributes: `trusted.` ones need privilege the namespace's
    // root does not have on the host's filesystem.
    if in_user_namespace {
        options.push_str(",userxattr");
    }
    Ok(FilesystemPlan {
        new_root: cstring_or_invalid(root)?,
        overlay: Some(CString::new(options).map_err(|_| {
            invalid("the layered root's directories must not contain a NUL byte".to_string())
        })?),
        upper_mount: layers.upper.map(|upper| upper.mount.clone()),
        devices: Some(devices),
        binds,
        masks: Vec::new(),
        working_dir: working_dir.map(cstring_or_invalid).transpose()?,
        proc_target: need_proc
            .then(|| cstring_or_invalid(&root.join("proc")))
            .transpose()?,
        sys_target: need_sys
            .then(|| cstring_or_invalid(&root.join("sys")))
            .transpose()?,
    })
}

/// The host's device nodes a sandbox's `/dev` borrows: the harmless ones a
/// program expects, and no disk, no `/dev/kvm`, nothing else of the host.
const BORROWED_DEVICES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];

/// A `/dev` of the sandbox's own, as an OCI runtime makes one: a small
/// tmpfs, the host's [`BORROWED_DEVICES`] bound onto files in it, a
/// private devpts for terminals, a tmpfs `/dev/shm`, and the usual links.
///
/// A tmpfs a user namespace mounts is `nodev`: a node made in it opens
/// nothing. A bind of a host node keeps the host mount's flags, which is why
/// the nodes are borrowed and not made.
struct DevicePlan {
    dev: CString,
    /// Host node, and the file in `dev` it is bound onto.
    nodes: Vec<(CString, CString)>,
    pts: CString,
    shm: CString,
    /// Link target, and the link.
    links: Vec<(CString, CString)>,
}

impl DevicePlan {
    fn under(root: &Path) -> Result<Self, SandboxError> {
        let dev = root.join("dev");
        let mut nodes = Vec::new();
        for name in BORROWED_DEVICES {
            let host = Path::new("/dev").join(name);
            if host.exists() {
                nodes.push((
                    cstring_or_invalid(&host)?,
                    cstring_or_invalid(&dev.join(name))?,
                ));
            }
        }
        let mut links = Vec::new();
        for (target, name) in [
            ("pts/ptmx", "ptmx"),
            ("/proc/self/fd", "fd"),
            ("/proc/self/fd/0", "stdin"),
            ("/proc/self/fd/1", "stdout"),
            ("/proc/self/fd/2", "stderr"),
        ] {
            links.push((
                cstring_or_invalid(Path::new(target))?,
                cstring_or_invalid(&dev.join(name))?,
            ));
        }
        Ok(Self {
            pts: cstring_or_invalid(&dev.join("pts"))?,
            shm: cstring_or_invalid(&dev.join("shm"))?,
            dev: cstring_or_invalid(&dev)?,
            nodes,
            links,
        })
    }
}

/// Mount `plan`'s `/dev`. Async-signal-safe: syscalls on prepared strings.
fn mount_devices(plan: &DevicePlan) -> std::io::Result<()> {
    let check = |rc: libc::c_int| {
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    // SAFETY: every pointer is a NUL-terminated string owned by `plan` or a
    // literal, and outlives its call.
    unsafe {
        check(libc::mount(
            c"tmpfs".as_ptr(),
            plan.dev.as_ptr(),
            c"tmpfs".as_ptr(),
            libc::MS_NOSUID | libc::MS_NOEXEC,
            c"mode=755,size=64k".as_ptr().cast(),
        ))?;
        for (host, target) in &plan.nodes {
            let fd = libc::open(
                target.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC,
                0o666,
            );
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(fd);
            check(libc::mount(
                host.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            ))?;
        }
        check(libc::mkdir(plan.pts.as_ptr(), 0o755))?;
        check(libc::mount(
            c"devpts".as_ptr(),
            plan.pts.as_ptr(),
            c"devpts".as_ptr(),
            libc::MS_NOSUID | libc::MS_NOEXEC,
            c"newinstance,ptmxmode=0666,mode=0620".as_ptr().cast(),
        ))?;
        check(libc::mkdir(plan.shm.as_ptr(), 0o755))?;
        check(libc::mount(
            c"tmpfs".as_ptr(),
            plan.shm.as_ptr(),
            c"tmpfs".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV,
            c"mode=1777".as_ptr().cast(),
        ))?;
        for (target, link) in &plan.links {
            check(libc::symlink(target.as_ptr(), link.as_ptr()))?;
        }
    }
    Ok(())
}

/// `inside`, an absolute path in a layered root, as a relative path of plain
/// names: no `..`, which would climb out of the root on the host side.
fn inside_path(inside: &Path) -> Result<PathBuf, SandboxError> {
    use std::path::Component;
    let mut relative = PathBuf::new();
    let mut components = inside.components();
    if components.next() != Some(Component::RootDir) {
        return Err(SandboxError::InvalidSpec(format!(
            "the mount point {} must be an absolute path",
            inside.display()
        )));
    }
    for component in components {
        match component {
            Component::Normal(name) => relative.push(name),
            Component::CurDir => {}
            _ => {
                return Err(SandboxError::InvalidSpec(format!(
                    "the mount point {} must not climb with `..`",
                    inside.display()
                )))
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(SandboxError::InvalidSpec(
            "nothing may be mounted over the layered root itself".to_string(),
        ));
    }
    Ok(relative)
}

/// Make sure `relative` is a directory (or a file) in the merged root, making
/// it in the changes when neither the changes nor the image have it.
fn make_mount_point(
    layers: &Layers<'_>,
    relative: &Path,
    directory: bool,
) -> Result<(), SandboxError> {
    let invalid = |message: String| SandboxError::InvalidSpec(message);
    // No link anywhere on the way, in either layer.
    let mut prefix = PathBuf::new();
    for component in relative.components() {
        prefix.push(component);
        for layer in [layers.changes, layers.image] {
            if let Ok(m) = std::fs::symlink_metadata(layer.join(&prefix)) {
                if m.file_type().is_symlink() {
                    return Err(invalid(format!(
                        "the mount point /{} passes through a symbolic link in {}; \
                         nothing is mounted through a link",
                        relative.display(),
                        layer.display()
                    )));
                }
            }
        }
    }
    let wanted = |m: &std::fs::Metadata| {
        if directory {
            m.is_dir()
        } else {
            m.is_file()
        }
    };
    for layer in [layers.changes, layers.image] {
        if let Ok(m) = std::fs::symlink_metadata(layer.join(relative)) {
            if wanted(&m) {
                return Ok(());
            }
            return Err(invalid(format!(
                "the mount point /{} exists in {} as something a {} cannot be mounted on",
                relative.display(),
                layer.display(),
                if directory { "directory" } else { "file" }
            )));
        }
    }
    let target = layers.changes.join(relative);
    let made = if directory {
        std::fs::create_dir_all(&target)
    } else {
        target
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map(drop)
            })
    };
    made.map_err(|e| {
        invalid(format!(
            "the mount point /{} could not be made in {}: {e}",
            relative.display(),
            layers.changes.display()
        ))
    })
}

/// [`path_to_cstring`], reporting a bad path as a spec the caller has to fix.
fn cstring_or_invalid(path: &Path) -> Result<CString, SandboxError> {
    path_to_cstring(path).map_err(|e| {
        SandboxError::InvalidSpec(format!("the path {} is not usable: {e}", path.display()))
    })
}

/// Whether `PR_SET_NO_NEW_PRIVS` is accepted.
///
/// Setting it on this process would be permanent and inherited, so it is tried
/// in a child like everything else.
fn can_set_no_new_privs() -> std::io::Result<()> {
    // SAFETY: as in `can_unshare`.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(std::io::Error::last_os_error()),
        0 => {
            let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
            unsafe { libc::_exit(if rc == 0 { 0 } else { 1 }) };
        }
        _ => {
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::other("prctl refused"))
            }
        }
    }
}

/// Which cgroup controllers this process can actually use, and whether a
/// workload put under one can be kept from lifting it.
struct Delegated {
    memory: bool,
    pids: bool,
    cpu: bool,
    contained: Result<(), String>,
}

/// A cgroup created for one sandboxed run, removed when the run ends.
struct CgroupScope {
    path: PathBuf,
}

impl CgroupScope {
    /// The cgroup v2 directory this process is in.
    ///
    /// `/proc/self/cgroup` on a unified hierarchy has exactly one line,
    /// `0::<path>`, and that path is relative to the cgroup2 mount.
    fn current() -> std::io::Result<PathBuf> {
        let content = std::fs::read_to_string("/proc/self/cgroup")?;
        let relative = content
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .ok_or_else(|| {
                std::io::Error::other(
                    "no unified (0::) entry in /proc/self/cgroup; this looks like cgroup v1",
                )
            })?
            .trim()
            .trim_start_matches('/')
            .to_string();

        let root = Path::new("/sys/fs/cgroup");
        if !root.exists() {
            return Err(std::io::Error::other("/sys/fs/cgroup is not mounted"));
        }
        Ok(root.join(relative))
    }

    /// Create a fresh cgroup for one sandboxed workload.
    ///
    /// A child of our own cgroup first, which is what a delegated subtree wants
    /// -- a container runtime hands you a directory and everything you make
    /// belongs inside it.
    ///
    /// That placement cannot work on an ordinary host, though, and the reason
    /// is a kernel rule rather than a misconfiguration. cgroup v2 refuses to
    /// enable a controller in `cgroup.subtree_control` for any cgroup that
    /// holds processes -- the "no internal process" rule -- and the cgroup a
    /// caller is sitting in holds, at minimum, the caller. So a child of it can
    /// never have `memory.max`. On this machine `/init.scope` holds fourteen
    /// processes and the kernel refuses the write outright.
    ///
    /// So: fall back to a *sibling*, a child of the parent. The parent holds no
    /// processes of its own in the usual arrangement, which is exactly the
    /// condition that lets it delegate. This is what makes memory and
    /// process-count limits available on a normal systemd host instead of only
    /// to a caller who has moved itself into the root cgroup.
    ///
    /// Neither attempt escapes anything: creating a cgroup requires write
    /// permission on the directory, so an unprivileged caller that cannot write
    /// the parent simply gets the same honest "not delegated" report it got
    /// before.
    fn create() -> std::io::Result<Self> {
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("hv2-sandbox-{}-{seq}", std::process::id());
        let current = Self::current()?;

        let child = current.join(&name);
        if std::fs::create_dir_all(&child).is_ok() {
            let scope = Self { path: child };
            // Delegated or not is decided by whether the controls can be
            // written, not by where the directory is. A child that cannot take
            // a limit is no better than no child.
            if scope.write("memory.max", "max").is_ok()
                || scope.write("pids.max", "max").is_ok()
                || scope.write("cpu.max", "max").is_ok()
            {
                return Ok(scope);
            }
            let _ = std::fs::remove_dir(&scope.path);
        }

        let parent = current
            .parent()
            .filter(|p| p.starts_with("/sys/fs/cgroup"))
            .ok_or_else(|| std::io::Error::other("no parent cgroup to place a sibling in"))?;
        let sibling = parent.join(&name);
        std::fs::create_dir_all(&sibling)?;
        Ok(Self { path: sibling })
    }

    /// Find out which controllers a fresh cgroup can actually use.
    fn probe() -> std::io::Result<Delegated> {
        let scope = Self::create()?;
        // Both halves, because a cap without a swap bound is not the control
        // this crate says it is. A host that can write one and not the other
        // reports `Control::Memory` as unenforced rather than as a limit a
        // workload can swap around.
        let memory = scope.write("memory.max", "max").is_ok()
            && (!scope.path.join("memory.swap.max").exists()
                || scope.write("memory.swap.max", "max").is_ok());
        let pids = scope.write("pids.max", "max").is_ok();
        let cpu = scope.write("cpu.max", "max").is_ok();
        let contained = if memory || pids || cpu {
            let limit_file = if pids {
                "pids.max"
            } else if memory {
                "memory.max"
            } else {
                "cpu.max"
            };
            scope
                .rehearse_containment(limit_file)
                .map_err(|e| e.to_string())
        } else {
            Ok(())
        };
        Ok(Delegated {
            memory,
            pids,
            cpu,
            contained,
        })
    }

    /// Put a child in this cgroup the way [`run`] puts a workload in one, and
    /// have it try to lift the limit: write `max` to `limit_file` and move
    /// itself into the parent cgroup. Both must be refused. Then the cgroup2
    /// mount the workload is given must succeed.
    fn rehearse_containment(&self, limit_file: &str) -> std::io::Result<()> {
        let procs = path_to_cstring(&self.procs_path())?;
        let limit = path_to_cstring(&self.path.join(limit_file))?;
        let parent = self
            .path
            .parent()
            .ok_or_else(|| std::io::Error::other("a cgroup with no parent"))?;
        let parent_procs = path_to_cstring(&parent.join("cgroup.procs"))?;
        // SAFETY: getuid and getgid have no preconditions and cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let user_ns = uid != 0;
        let uid_map = format!("{uid} {uid} 1\n").into_bytes();
        let gid_map = format!("{gid} {gid} 1\n").into_bytes();

        // SAFETY: the child only makes syscalls and _exit.
        let pid = unsafe { libc::fork() };
        match pid {
            -1 => Err(std::io::Error::last_os_error()),
            0 => {
                let code = containment_probe_child(
                    &procs,
                    &limit,
                    &parent_procs,
                    user_ns.then_some((uid_map.as_slice(), gid_map.as_slice())),
                );
                unsafe { libc::_exit(code) };
            }
            _ => {
                let mut status = 0;
                // SAFETY: `pid` is our child.
                unsafe { libc::waitpid(pid, &mut status, 0) };
                if !libc::WIFEXITED(status) {
                    return Err(std::io::Error::other("the probe child died unexpectedly"));
                }
                match libc::WEXITSTATUS(status) {
                    0 => Ok(()),
                    1 => Err(std::io::Error::other("the probe could not join its cgroup")),
                    2 => Err(std::io::Error::other(
                        "unshare(CLONE_NEWCGROUP) was refused (for a caller that is not \
                         root it comes with a user namespace, which this kernel did not \
                         allow)",
                    )),
                    3 => Err(std::io::Error::other(
                        "the user namespace id maps could not be written",
                    )),
                    4 => Err(std::io::Error::other(
                        "the mount namespace could not be detached from the host's propagation",
                    )),
                    5 => Err(std::io::Error::other(format!(
                        "a process in the cgroup's own namespace could still write its \
                         {limit_file}: cgroup2 is not mounted with nsdelegate here \
                         (systemd mounts it so; `mount -o remount,nsdelegate \
                         /sys/fs/cgroup` from the initial namespaces sets it)"
                    ))),
                    6 => Err(std::io::Error::other(
                        "a process in the cgroup's own namespace could still move itself \
                         out of it: cgroup2 is not mounted with nsdelegate here",
                    )),
                    7 => Err(std::io::Error::other(
                        "cgroup2 could not be mounted inside the cgroup namespace",
                    )),
                    other => Err(std::io::Error::other(format!(
                        "the probe child exited {other}"
                    ))),
                }
            }
        }
    }

    fn write(&self, file: &str, value: &str) -> std::io::Result<()> {
        let mut handle = std::fs::OpenOptions::new()
            .write(true)
            .open(self.path.join(file))?;
        handle.write_all(value.as_bytes())
    }

    /// Path of the file a process writes to join this cgroup.
    fn procs_path(&self) -> PathBuf {
        self.path.join("cgroup.procs")
    }
}

impl Drop for CgroupScope {
    fn drop(&mut self) {
        // Only succeeds once every process in it has exited, which by this
        // point they have. A leftover directory is harmless but untidy, and
        // ignoring the error is right: there is nothing to do about it.
        let _ = std::fs::remove_dir(&self.path);
    }
}

/// Run `command` under `spec`.
pub(super) fn run(
    command: &SandboxCommand,
    spec: &SandboxSpec,
    io: &RunIo,
) -> Result<SandboxOutput, SandboxError> {
    // The kernel's smallest quota is 1 ms in the 100 ms period.
    if let Some(millicores) = spec.cpu_millicores {
        if millicores < 10 {
            return Err(SandboxError::InvalidSpec(format!(
                "cpu_millicores {millicores} is below 10, the least the kernel can enforce \
                 (1 ms of CPU in every 100 ms)"
            )));
        }
    }

    // Set up the cgroup in the parent, where errors can still be reported
    // before anything has been started.
    let cgroup = if spec.memory_bytes.is_some()
        || spec.max_processes.is_some()
        || spec.cpu_millicores.is_some()
        || spec.cgroup_watch.is_some()
    {
        let scope = CgroupScope::create().map_err(|e| SandboxError::ConfinementFailed {
            control: Control::Memory,
            source: e,
        })?;
        if let Some(bytes) = spec.memory_bytes {
            scope.write("memory.max", &bytes.to_string()).map_err(|e| {
                SandboxError::ConfinementFailed {
                    control: Control::Memory,
                    source: e,
                }
            })?;
            // `memory.max` on its own is not a ceiling, it is a ceiling on
            // *resident* memory. Pages pushed past it are swapped rather than
            // refused, so on any host with swap a workload walks straight
            // through its limit: 512 MiB touched under a 64 MiB cap finished
            // normally and reported success, on a machine with 12 GiB of swap.
            //
            // `memory.swap.max` is what makes it hard. Zero, because a limit a
            // workload can exceed by being slow about it is not what
            // `Control::Memory` says it is -- "a hard ceiling on the memory the
            // workload may commit".
            //
            // A kernel built without swap accounting has no such file. That is
            // not a silent downgrade: with no swap controller there is no swap
            // to escape into on the paths this runs on, and the write is
            // allowed to fail only for that reason.
            let swap = scope.path.join("memory.swap.max");
            if swap.exists() {
                scope.write("memory.swap.max", "0").map_err(|e| {
                    SandboxError::ConfinementFailed {
                        control: Control::Memory,
                        source: e,
                    }
                })?;
            }
        }
        if let Some(max) = spec.max_processes {
            scope.write("pids.max", &max.to_string()).map_err(|e| {
                SandboxError::ConfinementFailed {
                    control: Control::ProcessCount,
                    source: e,
                }
            })?;
        }
        if let Some(millicores) = spec.cpu_millicores {
            // Microseconds of CPU in each 100,000: a thousandth of a CPU is
            // 100 of them.
            let quota = u64::from(millicores) * 100;
            scope
                .write("cpu.max", &format!("{quota} 100000"))
                .map_err(|e| SandboxError::ConfinementFailed {
                    control: Control::CpuRate,
                    source: e,
                })?;
        }
        Some(scope)
    } else {
        None
    };

    // A watcher hears of the cgroup before anything runs in it, and may stop
    // the run.
    let watched = match (&spec.cgroup_watch, &cgroup) {
        (Some(watcher), Some(scope)) => {
            let id = hv2_cgroup_id(&scope.path).map_err(|e| {
                SandboxError::Runtime(format!("the workload's cgroup has no id: {e}"))
            })?;
            watcher.0.entered(id).map_err(|e| {
                SandboxError::Runtime(format!("the cgroup watcher stopped the run: {e}"))
            })?;
            Some(Watched {
                watcher: watcher.clone(),
                id,
            })
        }
        _ => None,
    };

    // Built here: the child must not allocate.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let deny_filter = if spec.denied_syscalls.is_empty() {
        None
    } else {
        Some(
            syscall_shield::DenyFilter::new(&spec.denied_syscalls, libc::EPERM)
                .map_err(SandboxError::InvalidSpec)?,
        )
    };

    // The supervisor runs before the spawn: `exec` itself may be trapped,
    // and `spawn` does not return until it is done.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let shield = match &spec.syscall_shield {
        Some(shield) => {
            let filter =
                syscall_shield::Filter::new(&shield.syscalls).map_err(SandboxError::InvalidSpec)?;
            let (ours, theirs) =
                syscall_shield::channel().map_err(|e| SandboxError::ConfinementFailed {
                    control: Control::SyscallShield,
                    source: e,
                })?;
            let supervisor =
                syscall_shield::Supervisor::start(ours, std::sync::Arc::clone(&shield.gate))
                    .map_err(|e| SandboxError::ConfinementFailed {
                        control: Control::SyscallShield,
                        source: e,
                    })?;
            Some((filter, theirs, supervisor))
        }
        None => None,
    };
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let (shield_filter, shield_socket, supervisor) = match shield {
        Some((filter, socket, supervisor)) => (
            Some((filter, std::os::fd::AsRawFd::as_raw_fd(&socket))),
            Some(socket),
            Some(supervisor),
        ),
        None => (None, None, None),
    };

    // Everything the child needs, built here: the code between fork and exec
    // must not allocate.
    let procs_file = cgroup
        .as_ref()
        .map(|scope| path_to_cstring(&scope.procs_path()))
        .transpose()
        .map_err(|e| SandboxError::Runtime(format!("cgroup path is not usable: {e}")))?;

    let mut clone_flags = 0;
    if spec.filesystem.is_isolated() || spec.confine_paths || !spec.grants.denied.is_empty() {
        // A mount namespace of our own, and the user namespace that grants the
        // CAP_SYS_ADMIN inside it that mount and pivot_root require.
        clone_flags |= libc::CLONE_NEWUSER | libc::CLONE_NEWNS;
    }
    if spec.network != NetworkPolicy::Host {
        // CLONE_NEWNS so the workload can be given a sysfs that belongs to its
        // own network namespace rather than the host one.
        clone_flags |= libc::CLONE_NEWUSER | libc::CLONE_NEWNET | libc::CLONE_NEWNS;
    }
    // With a proxy the namespace is the same empty one, and the one port is
    // carried out of it. Dropped after the workload has ended, which is what
    // tells the process holding the port inside to leave.
    let (relay, doorway) = match spec.network {
        NetworkPolicy::Proxy { port } => {
            let (relay, doorway) =
                relay::open(port).map_err(|e| SandboxError::ConfinementFailed {
                    control: Control::NetworkProxy,
                    source: e,
                })?;
            (Some(relay), Some(doorway))
        }
        NetworkPolicy::Denied | NetworkPolicy::Host => (None, None),
    };
    if spec.isolate_processes {
        // CLONE_NEWNS comes along so the workload can be given its own /proc.
        // Without it the process table of the whole host stays readable through
        // a /proc that belongs to the host's PID namespace.
        clone_flags |=
            libc::CLONE_NEWUSER | libc::CLONE_NEWPID | libc::CLONE_NEWIPC | libc::CLONE_NEWNS;
    }
    // A workload run as another user is set up by root itself: every
    // namespace without a user namespace, which root does not need and in
    // which the user's ids would not be mapped.
    if spec.run_as.is_some() {
        clone_flags &= !libc::CLONE_NEWUSER;
    }
    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    // A limited workload gets a cgroup namespace rooted at its cgroup, or it
    // could lift the limit (see the module documentation). A caller that is
    // not root needs a user namespace for it; when nothing else asked for
    // one, the workload keeps its own uid in it rather than becoming root.
    let cgroup_ns = cgroup.is_some();
    let mut own_ids = false;
    if cgroup_ns {
        clone_flags |= libc::CLONE_NEWCGROUP | libc::CLONE_NEWNS;
        if uid != 0 && clone_flags & libc::CLONE_NEWUSER == 0 {
            clone_flags |= libc::CLONE_NEWUSER;
            own_ids = true;
        }
    }
    let new_pid_ns = clone_flags & libc::CLONE_NEWPID != 0;
    let new_net_ns = clone_flags & libc::CLONE_NEWNET != 0;
    let new_user_ns = clone_flags & libc::CLONE_NEWUSER != 0;

    let (inside_uid, inside_gid) = if own_ids { (uid, gid) } else { (0, 0) };
    // The workload's other users, mapped by the parent once it has unshared.
    let mapper = match spec.id_range {
        Some(range) if new_user_ns && !own_ids => {
            Some(ids::Mapper::new(range).map_err(|e| SandboxError::Spawn {
                program: command.program.clone(),
                source: e,
            })?)
        }
        _ => None,
    };
    let uid_map = format!("{inside_uid} {uid} 1\n").into_bytes();
    let gid_map = format!("{inside_gid} {gid} 1\n").into_bytes();

    // Kept until the workload has ended, then removed.
    let mut private_root = None;
    let filesystem = match &spec.filesystem {
        // Confined to its grants: an empty root made for this run, holding
        // them and nothing else.
        FilesystemPolicy::Host if spec.confine_paths => {
            let root = PrivateRoot::create().map_err(|e| SandboxError::ConfinementFailed {
                control: Control::PathConfinement,
                source: e,
            })?;
            let plan = plan_filesystem(
                &root.0,
                &spec.grants.read_only,
                &spec.grants.read_write,
                &spec.grants.denied,
                command.working_dir.as_deref(),
                new_pid_ns,
                new_net_ns,
            )?;
            private_root = Some(root);
            Some(plan)
        }
        FilesystemPolicy::Host => None,
        FilesystemPolicy::Isolated { root, read_only } => Some(plan_filesystem(
            root,
            read_only,
            &spec.grants.read_write,
            &spec.grants.denied,
            command.working_dir.as_deref(),
            new_pid_ns,
            new_net_ns,
        )?),
        FilesystemPolicy::Layered {
            image,
            changes,
            work,
            binds,
            upper,
        } => {
            // Host paths come in by `binds`, at paths of the caller's
            // choosing; grants name host paths at their own, which a root
            // that is an image has no place for.
            if !spec.grants.is_empty() || spec.confine_paths {
                return Err(SandboxError::InvalidSpec(
                    "a layered root takes host paths by its binds, not by grants or path confinement"
                        .to_string(),
                ));
            }
            let root = PrivateRoot::create().map_err(|e| SandboxError::ConfinementFailed {
                control: Control::FilesystemIsolation,
                source: e,
            })?;
            let plan = plan_layered(
                &root.0,
                &Layers {
                    image,
                    changes,
                    work,
                    binds,
                    upper: upper.as_ref(),
                },
                command.working_dir.as_deref(),
                new_pid_ns,
                new_net_ns,
                new_user_ns,
            )?;
            private_root = Some(root);
            Some(plan)
        }
    };

    let confinement = Confinement {
        procs_file,
        cgroup_ns,
        run_as: spec.run_as.as_ref().map(|r| RunAsPlan {
            uid: r.uid,
            gid: r.gid,
            groups: r.groups.clone(),
        }),
        cpu_seconds: spec.cpu_time.map(|d| d.as_secs().max(1)),
        // A setuid program must not make a workload run as another user root
        // again: uid 0 owns the cgroup it is in.
        no_new_privs: spec.no_new_privileges || spec.run_as.is_some(),
        clone_flags,
        new_user_ns,
        new_pid_ns,
        new_net_ns,
        uid_map,
        gid_map,
        id_handshake: mapper.as_ref().map(ids::Mapper::handshake),
        // With a root of its own the plan carries them instead.
        host_masks: if filesystem.is_none() {
            plan_masks(&spec.grants.denied, None, &[])?
        } else {
            Vec::new()
        },
        filesystem,
        doorway,
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        syscall_shield: shield_filter,
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        deny_filter,
    };

    let mut builder = Command::new(&command.program);
    builder
        .args(&command.args)
        .env_clear()
        .envs(&command.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = &command.working_dir {
        // Only when the workload keeps the host's filesystem. With a root of
        // its own the directory is entered after the pivot instead, because
        // `std` applies this one before the `pre_exec` closure runs and it
        // would name a path that is about to stop existing.
        if confinement.filesystem.is_none() {
            builder.current_dir(dir);
        }
    }

    // SAFETY: the closure runs after fork and before exec. It allocates
    // nothing, takes no locks, and calls only async-signal-safe functions.
    unsafe {
        builder.pre_exec(move || confine(&confinement));
    }

    let mapping = mapper.map(ids::Mapper::start);
    let spawned = builder.spawn();
    if let Some(Err(why)) = mapping.map(ids::Mapping::finish) {
        if let Ok(mut child) = spawned {
            let _ = child.kill();
            let _ = child.wait();
        }
        return Err(SandboxError::Runtime(format!(
            "the workload's other users could not be mapped: {why}"
        )));
    }
    let child = spawned.map_err(|e| SandboxError::Spawn {
        program: command.program.clone(),
        source: e,
    })?;
    let pid = child.id() as libc::pid_t;
    if let Some(on_start) = &io.on_start {
        on_start(child.id());
    }
    // The child has its own copy, or has sent its listener down it; with
    // ours closed, a child that never sent one is seen to have gone.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    drop(shield_socket);

    let output =
        driver::wait_with_deadline(child, command.stdin.as_deref(), spec.wall_clock, io, || {
            // SIGKILL the whole process group, not the one process: a workload
            // that spawned children would otherwise leave them running past its
            // own deadline. A PID namespace makes this exact anyway, since killing
            // its PID 1 takes the namespace with it.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::kill(pid, libc::SIGKILL);
            }
        });

    // Nothing is left to trap calls from.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if let Some(supervisor) = supervisor {
        supervisor.finish();
    }
    drop(watched);
    drop(cgroup);
    // The workload is gone; so is its way out, and the root that was made
    // for it.
    drop(relay);
    drop(private_root);
    output
}

/// Everything the child needs, prepared where allocating is still allowed.
///
/// One struct rather than a dozen arguments because it is also the list of
/// things that must be built *before* the fork: the child between `fork` and
/// `exec` may not allocate, so a `String` it needs is a bug that only shows up
/// as a deadlock under a multi-threaded parent.
struct Confinement {
    procs_file: Option<CString>,
    /// Whether the workload has a cgroup namespace, and so is given a
    /// cgroup2 mount of its own at `/sys/fs/cgroup`.
    cgroup_ns: bool,
    /// The user to become before `exec`, when it is not the caller.
    run_as: Option<RunAsPlan>,
    cpu_seconds: Option<u64>,
    // No RLIMIT_NPROC, although it looks like a second lock beside pids.max.
    // It counts every task the *user* owns, host-wide and threads included,
    // not the workload's: a caller whose user already ran more threads than
    // the limit -- 69 tokio workers and shells on the machine that found this
    // -- had every spawn refused with EAGAIN. pids.max counts only this
    // cgroup, which is the promise Control::ProcessCount makes.
    no_new_privs: bool,
    clone_flags: libc::c_int,
    new_user_ns: bool,
    new_pid_ns: bool,
    new_net_ns: bool,
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
    /// With an [`crate::IdRange`]: the parent writes the maps, not the child.
    id_handshake: Option<ids::Handshake>,
    /// Denied paths to cover on the host's filesystem, when the workload
    /// keeps it.
    host_masks: Vec<Mask>,
    filesystem: Option<FilesystemPlan>,
    /// The one port a proxied workload reaches, to be put in its network
    /// namespace.
    doorway: Option<relay::Doorway>,
    /// The seccomp filter to install last, and the socket its listener is
    /// sent to the parent on.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    syscall_shield: Option<(syscall_shield::Filter, std::os::fd::RawFd)>,
    /// The calls the kernel fails with `EPERM`, installed just before the
    /// shield.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    deny_filter: Option<syscall_shield::DenyFilter>,
}

/// Everything the child does between `fork` and `exec`.
///
/// Returns an `io::Error` to abort the spawn, which `std` reports to the
/// parent — so a confinement step that fails means no workload runs, rather
/// than one running unconfined.
fn confine(plan: &Confinement) -> std::io::Result<()> {
    // 1. Join the cgroup while still the original user. After CLONE_NEWUSER
    //    this file is no longer writable by us.
    if let Some(path) = plan.procs_file.as_ref() {
        // "0" means "the process doing the writing", which saves formatting a
        // pid here where formatting would allocate.
        write_file(path, b"0")?;
    }

    // 2. Limits that need no privileges.
    if let Some(seconds) = plan.cpu_seconds {
        set_rlimit(libc::RLIMIT_CPU, seconds)?;
    }
    if plan.no_new_privs {
        // SAFETY: prctl with this option takes no pointers.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }

    // 3. One unshare for every namespace: the kernel creates the user
    //    namespace first and grants the capabilities the rest need.
    //
    //    All but the PID namespace when a port is to be relayed. The first
    //    process forked after that one is unshared becomes its PID 1, and
    //    the relay forks: it would take the place meant for the workload,
    //    exit, and leave a namespace nothing more can be started in.
    let pid_later = if plan.doorway.is_some() {
        plan.clone_flags & libc::CLONE_NEWPID
    } else {
        0
    };
    if plan.clone_flags != 0 {
        // SAFETY: unshare takes only flags.
        if unsafe { libc::unshare(plan.clone_flags & !pid_later) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }

    // 4. Map ourselves to root inside the new user namespace. Without this the
    //    process runs as the overflow uid and most things fail confusingly.
    if let Some(handshake) = plan.id_handshake.as_ref() {
        // A range only the parent may map (see `ids`).
        handshake.await_maps()?;
    } else if plan.new_user_ns {
        // setgroups must be denied before gid_map may be written.
        let _ = write_path(c"/proc/self/setgroups", b"deny");
        write_path(c"/proc/self/uid_map", plan.uid_map.as_slice())?;
        write_path(c"/proc/self/gid_map", plan.gid_map.as_slice())?;
    }

    //    The port, while this process is alone in the network namespace and
    //    not yet in a PID namespace: the process left holding it stays
    //    outside the workload's, where one is asked for, and the workload
    //    cannot signal it there.
    if let Some(doorway) = plan.doorway.as_ref() {
        doorway.start()?;
        if pid_later != 0 {
            // SAFETY: unshare takes only flags.
            if unsafe { libc::unshare(pid_later) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }

    //    Become a process group leader, so the deadline can kill the whole
    //    group: now, before the fork below, so that the workload is in the
    //    group the parent's pid leads. Made after that fork, the workload's
    //    group was its own, and the deadline, killing the intermediate and a
    //    group that did not exist, never reached it.
    // SAFETY: setpgid on self with group 0 has no preconditions.
    unsafe { libc::setpgid(0, 0) };

    // 5. unshare(CLONE_NEWPID) puts the *next* child in the new namespace, not
    //    this process. Forking here is what makes the workload actually PID 1
    //    in it; without this the claim would be false.
    if plan.new_pid_ns {
        // SAFETY: this child is single-threaded, so a second fork is safe.
        let pid = unsafe { libc::fork() };
        match pid {
            -1 => return Err(std::io::Error::last_os_error()),
            0 => {
                // The workload continues to exec. If the intermediate is
                // killed (the deadline), so is it, even out of the group;
                // set again after a change of user, which clears it.
                set_parent_death_signal();
            }
            _ => {
                // The intermediate process holds nothing: every descriptor
                // it inherited is closed. It never execs, so the pipe std's
                // spawn reads until exec would otherwise stay open until the
                // workload ended, and the parent's spawn -- and with it the
                // deadline and the writing of stdin -- would wait that long;
                // and its copy of stdin's write end would keep the workload
                // from ever reading the end of its input.
                close_every_descriptor();
                // It waits and mirrors the outcome, so the parent's Child
                // handle reports what the workload did.
                let mut status = 0;
                // SAFETY: `pid` is our child.
                unsafe { libc::waitpid(pid, &mut status, 0) };
                if libc::WIFSIGNALED(status) {
                    let signal = libc::WTERMSIG(status);
                    // Die the same way, so a killed workload is not reported
                    // as one that exited.
                    unsafe {
                        libc::signal(signal, libc::SIG_DFL);
                        libc::raise(signal);
                    }
                }
                unsafe { libc::_exit(libc::WEXITSTATUS(status)) };
            }
        }
    }

    // 6. Detach from the host's mount propagation, then take the new root if
    //    one was named. After the pivot no host path means anything, which is
    //    why the cgroup file and the id maps above had to come first.
    if plan.clone_flags & libc::CLONE_NEWNS != 0 {
        make_mounts_private()?;
    }
    if let Some(filesystem) = plan.filesystem.as_ref() {
        pivot_into(filesystem)?;
    }
    for mask in &plan.host_masks {
        cover(mask)?;
    }

    // 7. Now that this process really is in the new PID namespace, give it a
    //    /proc and /sys that reflect it. Doing this before the fork would mount
    //    a /proc belonging to the old namespace, which is the state that made
    //    the host's whole process table readable from inside. With a new
    //    root, pivot_into has already mounted both inside it, before the
    //    pivot, because after it the kernel may refuse (see pivot_into).
    if plan.filesystem.is_none() {
        mount_namespaced_filesystems(plan.new_pid_ns, plan.new_net_ns)?;
    }
    //    And a cgroup tree that is the workload's own: its cgroup is the root
    //    of it. Over the host's on the host's sysfs, or on a fresh sysfs's
    //    empty /sys/fs/cgroup.
    if plan.cgroup_ns {
        mount_own_cgroup()?;
    }

    // 8. The capabilities the user namespace gave were for the steps above.
    //    Left in place they are the workload's, and with them it undoes those
    //    steps: `mount -o remount,rw,bind` on a read-only mount succeeded, and
    //    the write that followed reached the host's file.
    //    With an id range, root keeps what a container's root has (see
    //    `CONTAINER_CAPABILITIES`), so that its other users can be used.
    if plan.new_user_ns {
        let keep = if plan.id_handshake.is_some() {
            CONTAINER_CAPABILITIES
        } else {
            0
        };
        drop_capabilities(keep)?;
    }
    if let Some(user) = plan.run_as.as_ref() {
        become_user(user)?;
        // A change of user clears the parent-death signal.
        if plan.new_pid_ns {
            set_parent_death_signal();
        }
    }

    // 9. Last, so that nothing above is refused or trapped: the deny list,
    //    then the shield's filter, whose listener goes to the parent. The
    //    kernel refuses a filter from a process that could gain privileges,
    //    so no-new-privileges comes with them.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if let Some(filter) = plan.deny_filter.as_ref() {
        // SAFETY: prctl with this option takes no pointers.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        syscall_shield::install_deny(filter)?;
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if let Some((filter, socket)) = plan.syscall_shield.as_ref() {
        // SAFETY: prctl with this option takes no pointers.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        syscall_shield::install(filter, *socket)?;
    }

    Ok(())
}

/// The type of `setrlimit`'s resource: glibc gives it a name of its own,
/// musl (the static guest agent's libc) a plain `int`.
#[cfg(target_env = "gnu")]
type RlimitResource = libc::__rlimit_resource_t;
#[cfg(not(target_env = "gnu"))]
type RlimitResource = libc::c_int;

/// `setrlimit`, both soft and hard.
fn set_rlimit(resource: RlimitResource, value: u64) -> std::io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    // SAFETY: `limit` is fully initialised and outlives the call.
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The header `capset` takes (`struct __user_cap_header_struct`).
#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

/// One 32-bit word of the three capability sets
/// (`struct __user_cap_data_struct`). Version 3 takes two.
#[repr(C)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// `_LINUX_CAPABILITY_VERSION_3`.
const CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// Give up every capability, now and across the `exec` that follows.
///
/// Three places hold them and each has to be emptied. The bounding set is
/// what `exec` would otherwise hand back: the workload is uid 0 in its user
/// namespace, and a root `exec` regains everything the bounding set allows.
/// The ambient set survives `exec` by design. The effective, permitted and
/// inheritable sets are the ones in force until then.
///
/// A user namespace the workload makes for itself does not bring them back
/// in a way that matters: the mounts it inherits there are locked by the
/// kernel, read-only ones read-only, because they came from a namespace that
/// one does not own.
fn drop_capabilities(keep: u64) -> std::io::Result<()> {
    drop_bounding_and_ambient(keep)?;
    set_capability_sets(keep)
}

/// What root keeps in a workload given an [`crate::IdRange`]: Docker's
/// default set, which is what open-daytona's containers have, and nothing
/// that administers: never `CAP_SYS_ADMIN` (with it a workload remounted a
/// read-only bind writable; see step 8), `CAP_NET_ADMIN` or
/// `CAP_DAC_READ_SEARCH`. Each holds only in the workload's own user
/// namespace, over what is owned by ids mapped there. In order:
/// `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `FSETID`, `KILL`, `SETGID`, `SETUID`,
/// `SETPCAP`, `NET_BIND_SERVICE`, `SYS_CHROOT`.
pub(crate) const CONTAINER_CAPABILITIES: u64 =
    1 << 0 | 1 << 1 | 1 << 3 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 8 | 1 << 10 | 1 << 18;

/// Empty the bounding and ambient sets: no capability can be had again,
/// whatever is executed. Needs `CAP_SETPCAP`, so it comes before anything
/// that clears the effective set.
fn drop_bounding_and_ambient(keep: u64) -> std::io::Result<()> {
    // Capabilities are numbered from zero without gaps, and the kernel
    // answers EINVAL for the first number past its last one.
    for capability in 0..64 {
        if keep & (1 << capability) != 0 {
            continue;
        }
        // SAFETY: prctl with this option takes no pointers.
        if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, capability, 0, 0, 0) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINVAL) {
                break;
            }
            return Err(error);
        }
    }
    // SAFETY: as above.
    if unsafe {
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL,
            0,
            0,
            0,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Set the effective and permitted sets to `keep` and empty the inheritable
/// one. Kept in the permitted set, not only the bounding set: under
/// `no_new_privs` an `exec` gives at most what was permitted before it.
fn set_capability_sets(keep: u64) -> std::io::Result<()> {
    let header = CapHeader {
        version: CAPABILITY_VERSION_3,
        pid: 0,
    };
    let (low, high) = (keep as u32, (keep >> 32) as u32);
    let sets = [
        CapData {
            effective: low,
            permitted: low,
            inheritable: 0,
        },
        CapData {
            effective: high,
            permitted: high,
            inheritable: 0,
        },
    ];
    // SAFETY: both point at live values of the layout this version of the
    // call reads, and it writes to neither.
    if unsafe { libc::syscall(libc::SYS_capset, &header, sets.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Become the user a spec's `run_as` names: root's last act in the child.
/// The bounding and ambient sets go first, while `CAP_SETPCAP` is still held;
/// then the groups, the gid and the uid, which needs `CAP_SETUID` and, going
/// from 0 to another uid, clears the permitted and effective sets; then the
/// sets are cleared anyway.
/// Be sent SIGKILL when the parent ends: the workload, when its parent is
/// the intermediate of a PID namespace. Async-signal-safe.
fn set_parent_death_signal() {
    // SAFETY: prctl with integer arguments reads no memory.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };
}

/// Close every open descriptor of this process. Async-signal-safe:
/// `close_range`, or on a kernel before 5.9 a `close` of each number below
/// the descriptor limit.
fn close_every_descriptor() {
    // SAFETY: close_range takes integers only.
    if unsafe { libc::syscall(libc::SYS_close_range, 0u32, u32::MAX, 0u32) } == 0 {
        return;
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid out-pointer.
    let top = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0 {
        limit.rlim_cur.min(1 << 20) as libc::c_int
    } else {
        1024
    };
    for fd in 0..top {
        // SAFETY: closing a number that is not open is EBADF, and harmless.
        unsafe { libc::close(fd) };
    }
}

fn become_user(user: &RunAsPlan) -> std::io::Result<()> {
    drop_bounding_and_ambient(0)?;
    // SAFETY: `groups` is a live slice of its stated length.
    if unsafe { libc::setgroups(user.groups.len(), user.groups.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: setresgid and setresuid take no pointers.
    if unsafe { libc::setresgid(user.gid, user.gid, user.gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: as above.
    if unsafe { libc::setresuid(user.uid, user.uid, user.uid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    set_capability_sets(0)
}

/// A cgroup a watcher was told of: dropping it tells the watcher the
/// workload has left, on every way out of [`run`], a failed spawn included.
struct Watched {
    watcher: crate::CgroupWatcher,
    id: u64,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.watcher.0.left(self.id);
    }
}

/// A spec's `run_as`, built before the fork.
struct RunAsPlan {
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: Vec<libc::gid_t>,
}

/// Write `data` to `path`, using only async-signal-safe calls.
fn write_file(path: &CString, data: &[u8]) -> std::io::Result<()> {
    // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is open for writing and `data` outlives the call.
    let written = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
    // SAFETY: `fd` is open and closed exactly once.
    unsafe { libc::close(fd) };
    if written < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// [`write_file`] for a path known at compile time.
fn write_path(path: &std::ffi::CStr, data: &[u8]) -> std::io::Result<()> {
    // SAFETY: as in `write_file`.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let written = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
    unsafe { libc::close(fd) };
    if written < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A cgroup v2 directory's id: its inode number, which is what
/// `bpf_get_current_cgroup_id` returns for a process in it.
fn hv2_cgroup_id(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(path)?.ino())
}

/// Turn a path into a NUL-terminated string, in the parent where allocating is
/// allowed.
fn path_to_cstring(path: &Path) -> std::io::Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("path contains an interior NUL"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The root made for a confined run is the run's alone and goes with it,
    /// mount points and all. Asked of the type and not of a run, because
    /// several tests run confined workloads at once in one process and none
    /// can tell which directory was its own: a scan of the temporary
    /// directory for leftovers failed whenever another was mid-run.
    #[test]
    fn a_private_root_is_its_runs_alone_and_is_removed_with_it() {
        let (first, second) = (
            PrivateRoot::create().expect("a root"),
            PrivateRoot::create().expect("another"),
        );
        assert_ne!(first.0, second.0);
        std::fs::create_dir_all(first.0.join("usr/lib")).expect("a mount point");
        let path = first.0.clone();
        drop(first);
        assert!(!path.exists());
        assert!(second.0.is_dir());
    }
}
