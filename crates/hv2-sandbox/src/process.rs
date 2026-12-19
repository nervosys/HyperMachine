//! A sandbox made of operating-system process confinement.
//!
//! One type, [`ProcessSandbox`], with a different implementation behind it per
//! platform. What differs between platforms is not just the mechanism but *how
//! much is enforced*, and that difference is reported rather than smoothed
//! over: on Linux this is namespaces and cgroups, on Windows a job object and
//! an AppContainer, on macOS resource limits and the system's sandbox, and on
//! other Unixes resource limits and nothing else.
//!
//! # Probing, not assuming
//!
//! [`ProcessSandbox::new`] probes the host by trying each control in a
//! throwaway child and keeping what worked. Two machines running this same
//! binary can report different [`Controls`]: a kernel with unprivileged user
//! namespaces disabled, or a container with no writable cgroup delegation,
//! genuinely enforces less. Code that reported its intentions would be the
//! same class of claim this crate exists to replace.
//!
//! Probing costs a few forks, once, so [`ProcessSandbox::new`] is meant to be
//! called at startup and the result kept.

use crate::{
    Control, Controls, FilesystemPolicy, OutputSink, OutputStream, RunIo, Sandbox, SandboxCommand,
    SandboxError, SandboxOutput, SandboxSpec,
};

#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
pub use linux::ids::remove_mapped_tree;

#[cfg(windows)]
mod windows;

#[cfg(all(unix, not(target_os = "linux")))]
mod unix_fallback;

/// Runs a program in a confined child process.
#[derive(Debug, Clone)]
pub struct ProcessSandbox {
    controls: Controls,
}

impl ProcessSandbox {
    /// Probe this host and build a sandbox that reports what it found.
    pub fn new() -> Self {
        Self { controls: probe() }
    }

    /// Build a sandbox that claims exactly `controls`, without probing.
    ///
    /// For tests, and for a deployment that has already probed and does not
    /// want to pay for it again. Claiming more than the host enforces makes
    /// this type lie, which is the one thing it exists not to do.
    pub fn with_controls(controls: Controls) -> Self {
        Self { controls }
    }
}

impl Default for ProcessSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Sandbox for ProcessSandbox {
    fn name(&self) -> &str {
        "process"
    }

    fn controls(&self) -> Controls {
        self.controls.clone()
    }

    fn run(
        &self,
        command: &SandboxCommand,
        spec: &SandboxSpec,
    ) -> Result<SandboxOutput, SandboxError> {
        self.run_with(command, spec, &RunIo::default())
    }

    fn run_with(
        &self,
        command: &SandboxCommand,
        spec: &SandboxSpec,
        io: &RunIo,
    ) -> Result<SandboxOutput, SandboxError> {
        if command.program.trim().is_empty() {
            return Err(SandboxError::InvalidSpec("no program to run".to_string()));
        }
        if let Some(bytes) = spec.memory_bytes {
            if bytes == 0 {
                return Err(SandboxError::InvalidSpec(
                    "a memory limit of zero would refuse every allocation, including the \
                     program's own startup"
                        .to_string(),
                ));
            }
        }

        if spec.network == (crate::NetworkPolicy::Proxy { port: 0 }) {
            return Err(SandboxError::InvalidSpec(
                "a proxy's port cannot be zero: that names nothing listening".to_string(),
            ));
        }

        for path in spec.grants.read_only.iter().chain(&spec.grants.read_write) {
            if !path.is_absolute() || !path.exists() {
                return Err(SandboxError::InvalidSpec(format!(
                    "granted path {} must be absolute and exist",
                    path.display()
                )));
            }
        }
        let mounted: &[std::path::PathBuf] = match &spec.filesystem {
            FilesystemPolicy::Isolated { read_only, .. } => read_only,
            // Refused with grants at all, below the platform check.
            FilesystemPolicy::Host | FilesystemPolicy::Layered { .. } => &[],
        };
        for denied in &spec.grants.denied {
            if !denied.is_absolute() || !denied.exists() {
                return Err(SandboxError::InvalidSpec(format!(
                    "denied path {} must be absolute and exist",
                    denied.display()
                )));
            }
            // A denial covers everything under it. Which of the two a caller
            // meant by naming both is not something to guess.
            let granted = spec
                .grants
                .read_only
                .iter()
                .chain(&spec.grants.read_write)
                .chain(mounted)
                .find(|path| path.starts_with(denied));
            if let Some(path) = granted {
                return Err(SandboxError::InvalidSpec(format!(
                    "granted path {} is under denied path {}, which closes everything under it",
                    path.display(),
                    denied.display()
                )));
            }
        }
        // A root of the caller's choosing holds what the caller mounts in it.
        // A read-only grant is such a mount. A read-write one is too where
        // the backend can mount one writable, which is Linux; elsewhere it
        // has nowhere to go, and running without it would be the quiet
        // downgrade this crate refuses to make.
        let widened;
        let spec = match &spec.filesystem {
            FilesystemPolicy::Isolated { root, read_only } if !spec.grants.is_empty() => {
                if !spec.grants.read_write.is_empty() && !cfg!(target_os = "linux") {
                    return Err(SandboxError::InvalidSpec(
                        "a read-write grant cannot be given inside an isolated root on this \
                         platform; make the path part of the root"
                            .to_string(),
                    ));
                }
                let mut mounts = read_only.clone();
                mounts.extend(spec.grants.read_only.iter().cloned());
                widened = SandboxSpec {
                    filesystem: FilesystemPolicy::Isolated {
                        root: root.clone(),
                        read_only: mounts,
                    },
                    grants: crate::PathGrants {
                        read_only: Vec::new(),
                        read_write: spec.grants.read_write.clone(),
                        denied: spec.grants.denied.clone(),
                    },
                    ..spec.clone()
                };
                &widened
            }
            _ => spec,
        };

        if let Some(run_as) = &spec.run_as {
            if !cfg!(target_os = "linux") {
                return Err(SandboxError::InvalidSpec(
                    "a workload runs as another user only on Linux".to_string(),
                ));
            }
            if run_as.uid == 0 {
                return Err(SandboxError::InvalidSpec(
                    "run_as names root, which nothing here confines".to_string(),
                ));
            }
            if !caller_is_root() {
                return Err(SandboxError::InvalidSpec(
                    "a workload runs as another user only for a caller that is root".to_string(),
                ));
            }
        }
        if spec.cgroup_watch.is_some() {
            if !cfg!(target_os = "linux") {
                return Err(SandboxError::InvalidSpec(
                    "a cgroup watch needs cgroups, which only Linux has".to_string(),
                ));
            }
            if !self.controls.enforces(Control::Memory)
                && !self.controls.enforces(Control::ProcessCount)
            {
                return Err(SandboxError::InvalidSpec(
                    "a cgroup watch needs a cgroup the workload cannot leave, and this host \
                     cannot make one: see why memory and process count are not enforced"
                        .to_string(),
                ));
            }
        }

        // Reconcile before anything is started. A workload that has already
        // begun cannot be un-started, and discovering the sandbox is weaker
        // than promised afterwards is too late to matter.
        let unenforced = spec.reconcile(&self.controls)?;

        // Hand the backend only what this host said it enforces. Passing the
        // caller's spec through would have the backend try to apply a control
        // its own probe reported unavailable, which turns best-effort from
        // "run with what we have" into "fail anyway, later and less clearly".
        let effective = spec.without_controls(&unenforced);
        if let Some(shield) = &effective.syscall_shield {
            let trappable = trappable_syscalls();
            if shield.syscalls.is_empty() {
                return Err(SandboxError::InvalidSpec(
                    "a syscall shield traps at least one call".to_string(),
                ));
            }
            if let Some(name) = shield
                .syscalls
                .iter()
                .find(|name| !trappable.contains(&name.as_str()))
            {
                return Err(SandboxError::InvalidSpec(format!(
                    "{name:?} is not a call a syscall shield can trap on this host"
                )));
            }
        }

        let mut output = run_confined(command, &effective, io)?;
        output.unenforced = unenforced;
        Ok(output)
    }
}

/// Whether this process runs as root.
fn caller_is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// The calls a syscall shield may trap on this host.
pub(crate) fn trappable_syscalls() -> Vec<&'static str> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        linux::syscall_shield::trappable().collect()
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        Vec::new()
    }
}

/// Probe what this host enforces.
fn probe() -> Controls {
    let controls = {
        #[cfg(target_os = "linux")]
        {
            linux::probe()
        }
        #[cfg(windows)]
        {
            windows::probe()
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            unix_fallback::probe()
        }
        #[cfg(not(any(unix, windows)))]
        {
            Controls::none()
        }
    };
    without_gpu_controls(controls)
}

/// ProcessSandbox confines host CPU processes, never CUDA MPS VRAM arenas; mark
/// every GPU-native control unavailable with an actionable reason.
fn without_gpu_controls(mut controls: Controls) -> Controls {
    const REASON: &str =
        "ProcessSandbox confines host CPU processes, not GPU CUDA arenas; use GpuSandbox (--backend gpu)";
    for control in Control::GPU_ALL {
        controls = controls.without(control, REASON);
    }
    controls
}

/// Run `command` under `spec` on this platform.
#[allow(unused_variables)]
fn run_confined(
    command: &SandboxCommand,
    spec: &SandboxSpec,
    io: &RunIo,
) -> Result<SandboxOutput, SandboxError> {
    #[cfg(target_os = "linux")]
    {
        linux::run(command, spec, io)
    }
    #[cfg(windows)]
    {
        windows::run(command, spec, io)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        unix_fallback::run(command, spec, io)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(SandboxError::Runtime(format!(
            "no process sandbox backend for {}",
            std::env::consts::OS
        )))
    }
}

/// Shared plumbing for the backends that drive a `std::process::Child`.
///
/// Wall-clock enforcement and output collection are identical everywhere; only
/// the confinement differs, so they live here rather than being written twice
/// and drifting.
#[cfg(any(unix, windows))]
pub(crate) mod driver {
    use super::*;
    use std::io::{Read, Write};
    use std::process::Child;
    use std::sync::mpsc;
    use std::time::Duration;

    /// How a workload ended.
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Exit {
        pub(crate) code: Option<i32>,
        pub(crate) signal: Option<i32>,
    }

    /// A started workload: its three pipes and how to wait for it.
    ///
    /// What [`wait_with_deadline`] needs of a process, and no more, so a
    /// backend that cannot start its workload through `std::process` -- one
    /// that needs a process attribute the standard library has no way to
    /// pass -- can still hand it one.
    pub(crate) struct Spawned {
        pub(crate) stdin: Option<Box<dyn Write + Send>>,
        pub(crate) stdout: Option<Box<dyn Read + Send>>,
        pub(crate) stderr: Option<Box<dyn Read + Send>>,
        /// The exit, if the workload has ended.
        pub(crate) try_wait: Box<dyn FnMut() -> std::io::Result<Option<Exit>>>,
        /// Block until it ends.
        pub(crate) wait: Box<dyn FnMut() -> std::io::Result<Exit>>,
    }

    impl From<Child> for Spawned {
        fn from(mut child: Child) -> Self {
            let exit = |status: std::process::ExitStatus| Exit {
                code: status.code(),
                signal: signal_of(&status),
            };
            let stdin = child
                .stdin
                .take()
                .map(|p| Box::new(p) as Box<dyn Write + Send>);
            let stdout = child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>);
            let stderr = child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>);
            let child = std::rc::Rc::new(std::cell::RefCell::new(child));
            let polled = std::rc::Rc::clone(&child);
            Self {
                stdin,
                stdout,
                stderr,
                try_wait: Box::new(move || Ok(polled.borrow_mut().try_wait()?.map(exit))),
                wait: Box::new(move || child.borrow_mut().wait().map(exit)),
            }
        }
    }

    /// Feed stdin, wait for the child, and enforce the wall-clock deadline.
    ///
    /// `kill` is how this platform stops the whole workload — for a job object
    /// that is terminating the job, not the one process, so a child that
    /// spawned grandchildren does not leave them running.
    pub(crate) fn wait_with_deadline(
        child: impl Into<Spawned>,
        stdin: Option<&[u8]>,
        deadline: Option<Duration>,
        io: &RunIo,
        kill: impl FnOnce(),
    ) -> Result<SandboxOutput, SandboxError> {
        let mut child: Spawned = child.into();
        if let Some(data) = stdin {
            if let Some(mut pipe) = child.stdin.take() {
                // A workload that never reads stdin would otherwise block this
                // write forever; ignoring the error lets it decide.
                let _ = pipe.write_all(data);
            }
        } else {
            // Close it, or a program that reads stdin waits for a write that is
            // never coming and then hits the deadline for the wrong reason.
            drop(child.stdin.take());
        }

        // Both pipes must be drained while the child runs, or a chatty workload
        // fills a pipe buffer and blocks forever. Threads do that; this one
        // holds the deadline.
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let (out_tx, out_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();

        let sink = io.on_output.clone();
        std::thread::spawn(move || {
            let _ = out_tx.send(drain(
                stdout_pipe.as_mut(),
                OutputStream::Stdout,
                sink.as_ref(),
            ));
        });
        let sink = io.on_output.clone();
        std::thread::spawn(move || {
            let _ = err_tx.send(drain(
                stderr_pipe.as_mut(),
                OutputStream::Stderr,
                sink.as_ref(),
            ));
        });

        let cancelled = || {
            io.cancel
                .as_ref()
                .is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst))
        };
        let (status, killed) = if deadline.is_none() && io.cancel.is_none() {
            (
                (child.wait)()
                    .map_err(|e| SandboxError::Runtime(format!("waiting for workload: {e}")))?,
                false,
            )
        } else {
            let start = std::time::Instant::now();
            let mut kill = Some(kill);
            loop {
                match (child.try_wait)() {
                    Ok(Some(status)) => break (status, false),
                    Ok(None) => {}
                    Err(e) => {
                        return Err(SandboxError::Runtime(format!("waiting for workload: {e}")))
                    }
                }
                let expired = deadline.is_some_and(|limit| start.elapsed() >= limit);
                if expired || cancelled() {
                    if let Some(kill) = kill.take() {
                        kill();
                    }
                    // Reap it, so a kill does not leave a zombie behind every
                    // time it fires.
                    let status = (child.wait)().map_err(|e| {
                        SandboxError::Runtime(format!("reaping killed workload: {e}"))
                    })?;
                    break (status, expired);
                }
                std::thread::sleep(POLL);
            }
        };

        let stdout = out_rx.recv().unwrap_or_default();
        let stderr = err_rx.recv().unwrap_or_default();

        Ok(SandboxOutput {
            exit_code: status.code,
            signal: status.signal,
            stdout,
            stderr,
            killed_by: killed.then_some(Control::WallClock),
            unenforced: Vec::new(),
        })
    }

    /// Read `pipe` to its end: into a buffer returned at the end, or, with a
    /// sink, into the sink as each chunk arrives, keeping none of it.
    fn drain(
        pipe: Option<&mut impl Read>,
        stream: OutputStream,
        sink: Option<&OutputSink>,
    ) -> Vec<u8> {
        let mut kept = Vec::new();
        let Some(pipe) = pipe else { return kept };
        let Some(sink) = sink else {
            let _ = pipe.read_to_end(&mut kept);
            return kept;
        };
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => sink(stream, &chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        kept
    }

    /// How often the deadline is checked. Small enough that a limit means what
    /// it says, large enough not to spin a core doing it.
    const POLL: Duration = Duration::from_millis(5);

    #[cfg(unix)]
    fn signal_of(status: &std::process::ExitStatus) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }

    #[cfg(not(unix))]
    fn signal_of(_status: &std::process::ExitStatus) -> Option<i32> {
        // Windows has no signals; a terminated process reports an exit code.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetworkPolicy;
    use std::sync::Arc;
    use std::time::Duration;

    /// A spec in a PID namespace of its own, with a deadline; `None`, after
    /// saying so, where this host cannot isolate processes.
    #[cfg(target_os = "linux")]
    fn isolated(sandbox: &ProcessSandbox, deadline: Duration) -> Option<SandboxSpec> {
        if !sandbox.controls().enforces(Control::ProcessIsolation) {
            eprintln!("skipping: this host gives no PID namespace to an unprivileged process");
            return None;
        }
        Some(SandboxSpec {
            isolate_processes: true,
            network: NetworkPolicy::Host,
            wall_clock: Some(deadline),
            ..SandboxSpec::default()
        })
    }

    /// In a PID namespace the workload is the child of an intermediate that
    /// waits for it. The deadline killed that intermediate and a process
    /// group the workload was not in, and std's spawn did not even return
    /// until the workload had ended, so a sleeping workload ran to the end
    /// while the deadline was reported enforced.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_deadline_ends_a_sleeping_workload_in_a_pid_namespace() {
        let sandbox = ProcessSandbox::new();
        let Some(spec) = isolated(&sandbox, Duration::from_secs(2)) else {
            return;
        };
        let started = std::time::Instant::now();
        let out = sandbox
            .run(&SandboxCommand::new("/bin/sleep").args(["30"]), &spec)
            .expect("run");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "it ran {:?} past a 2 s deadline: {out:?}",
            started.elapsed()
        );
        assert_eq!(out.killed_by, Some(Control::WallClock), "{out:?}");
    }

    /// The same when the workload leaves the process group the deadline
    /// kills: as the namespace's PID 1 it dies with its parent.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_workload_that_leaves_its_group_still_dies_at_the_deadline() {
        let sandbox = ProcessSandbox::new();
        let Some(spec) = isolated(&sandbox, Duration::from_secs(2)) else {
            return;
        };
        let started = std::time::Instant::now();
        let out = sandbox
            .run(
                &SandboxCommand::new("/bin/sh").args(["-c", "exec setsid sleep 30"]),
                &spec,
            )
            .expect("run");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "it ran {:?} past a 2 s deadline: {out:?}",
            started.elapsed()
        );
        assert_eq!(out.killed_by, Some(Control::WallClock), "{out:?}");
    }

    /// Standard input reaches its end in a PID namespace: the intermediate
    /// held a copy of the pipe's write end, so `cat` waited for more forever.
    #[cfg(target_os = "linux")]
    #[test]
    fn stdin_ends_for_a_workload_in_a_pid_namespace() {
        let sandbox = ProcessSandbox::new();
        let Some(spec) = isolated(&sandbox, Duration::from_secs(20)) else {
            return;
        };
        let out = sandbox
            .run(&SandboxCommand::new("/bin/cat").stdin("hi"), &spec)
            .expect("run");
        assert_eq!(out.killed_by, None, "{out:?}");
        assert_eq!(out.exit_code, Some(0), "{out:?}");
        assert_eq!(out.stdout, b"hi", "{out:?}");
    }

    /// Output past a pipe's buffer, on both streams, in a PID namespace:
    /// nothing drained the pipes until spawn returned, which was not until
    /// the workload ended, so a workload writing more than 64 KiB blocked
    /// for ever.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_workload_in_a_pid_namespace_can_write_megabytes() {
        let sandbox = ProcessSandbox::new();
        let Some(spec) = isolated(&sandbox, Duration::from_secs(60)) else {
            return;
        };
        let started = std::time::Instant::now();
        let out = sandbox
            .run(
                &SandboxCommand::new("/bin/sh").args([
                    "-c",
                    "head -c 2000000 /dev/zero | tr '\\000' a; \
                     head -c 2000000 /dev/zero | tr '\\000' b >&2",
                ]),
                &spec,
            )
            .expect("run");
        assert_eq!(out.killed_by, None, "after {:?}", started.elapsed());
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout.len(), 2_000_000);
        assert_eq!(out.stderr.len(), 2_000_000);
        assert!(out.stdout.iter().all(|&b| b == b'a'));
        assert!(out.stderr.iter().all(|&b| b == b'b'));
    }

    /// A layered root's three directories, an image that borrows the host's
    /// `/usr` (by a bind) for a shell, and a writable directory shared with
    /// the test.
    #[cfg(target_os = "linux")]
    struct LayeredDirs {
        base: std::path::PathBuf,
        image: std::path::PathBuf,
        changes: std::path::PathBuf,
        work: std::path::PathBuf,
        shared: std::path::PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl LayeredDirs {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir()
                .join(format!("hv2-sandbox-layered-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let dirs = Self {
                image: base.join("image"),
                changes: base.join("changes"),
                work: base.join("work"),
                shared: base.join("shared"),
                base,
            };
            for dir in [&dirs.image, &dirs.changes, &dirs.work, &dirs.shared] {
                std::fs::create_dir_all(dir).expect("scratch directory");
            }
            // A merged-/usr image: everything a shell needs is under /usr.
            for (link, target) in [
                ("bin", "usr/bin"),
                ("sbin", "usr/sbin"),
                ("lib", "usr/lib"),
                ("lib64", "usr/lib64"),
            ] {
                std::os::unix::fs::symlink(target, dirs.image.join(link)).expect("image link");
            }
            std::fs::create_dir_all(dirs.image.join("etc")).expect("image /etc");
            std::fs::write(dirs.image.join("etc/hostname"), "image\n").expect("image file");
            dirs
        }

        fn policy(&self) -> FilesystemPolicy {
            FilesystemPolicy::Layered {
                image: self.image.clone(),
                changes: self.changes.clone(),
                work: self.work.clone(),
                binds: vec![
                    crate::Bind {
                        host: "/usr".into(),
                        inside: "/usr".into(),
                        writable: false,
                    },
                    crate::Bind {
                        host: self.shared.clone(),
                        inside: "/hv2/shared".into(),
                        writable: true,
                    },
                ],
                upper: None,
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for LayeredDirs {
        fn drop(&mut self) {
            // overlayfs leaves its work directory with no permissions at all.
            let _ = std::process::Command::new("chmod")
                .args(["-R", "u+rwx"])
                .arg(&self.base)
                .status();
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[cfg(target_os = "linux")]
    fn layered(sandbox: &ProcessSandbox, dirs: &LayeredDirs) -> Option<SandboxSpec> {
        let controls = sandbox.controls();
        for control in [Control::FilesystemIsolation, Control::ProcessIsolation] {
            if !controls.enforces(control) {
                eprintln!("skipping: this host does not enforce {control}");
                return None;
            }
        }
        if !std::path::Path::new("/usr/bin/sh").exists() {
            eprintln!("skipping: no /usr/bin/sh to borrow for the image");
            return None;
        }
        Some(SandboxSpec {
            filesystem: dirs.policy(),
            isolate_processes: true,
            network: NetworkPolicy::Host,
            wall_clock: Some(Duration::from_secs(30)),
            ..SandboxSpec::default()
        })
    }

    /// The workload writes and deletes in its root; the image is untouched,
    /// what it did is in its changes, and a second run over the same
    /// directories finds it so. The host's filesystem is out of sight but for
    /// the binds, and a read-only bind is read-only.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_layered_root_keeps_its_changes_apart_from_the_image_and_across_runs() {
        let sandbox = ProcessSandbox::new();
        let dirs = LayeredDirs::new("keeps");
        let Some(spec) = layered(&sandbox, &dirs) else {
            return;
        };
        let first = "echo added > /etc/added && rm /etc/hostname && \
                     echo out > /hv2/shared/out && test ! -e /etc/hostname && echo first";
        let out = sandbox
            .run(&SandboxCommand::new("/bin/sh").args(["-c", first]), &spec)
            .expect("first run");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "first\n",
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap_or_default();
        assert_eq!(read(dirs.image.join("etc/hostname")), "image\n");
        assert!(!dirs.image.join("etc/added").exists());
        assert_eq!(read(dirs.changes.join("etc/added")), "added\n");
        assert_eq!(read(dirs.shared.join("out")), "out\n");

        let second = format!(
            "cat /etc/added; test -e /etc/hostname || echo gone; \
             test -e {} || echo sealed; \
             echo x 2>/dev/null > /usr/hv2-sandbox-probe || echo read-only",
            dirs.base.display()
        );
        let out = sandbox
            .run(&SandboxCommand::new("/bin/sh").args(["-c", &second]), &spec)
            .expect("second run");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "added\ngone\nsealed\nread-only\n",
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A layered root's `/dev` is its own: the harmless nodes, working, a
    /// terminal to be had, and none of the host's disks or devices.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_layered_root_has_a_dev_of_its_own() {
        let sandbox = ProcessSandbox::new();
        let dirs = LayeredDirs::new("dev");
        let Some(spec) = layered(&sandbox, &dirs) else {
            return;
        };
        let script = "ls /dev | tr '\\n' ' '; echo; \
                      echo gone > /dev/null && head -c 16 /dev/urandom | wc -c && \
                      exec 3<>/dev/ptmx && ls /dev/pts | tr '\\n' ' ' && echo && \
                      echo shared > /dev/shm/x && cat /dev/shm/x";
        let out = sandbox
            .run(&SandboxCommand::new("/bin/sh").args(["-c", script]), &spec)
            .expect("run");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "fd full null ptmx pts random shm stderr stdin stdout tty urandom zero \n\
             16\n0 ptmx \nshared\n",
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A workload that leaves a link in its changes where a mount point will
    /// be made next time cannot have the host make it somewhere else.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_planted_in_a_layered_roots_changes_is_not_followed() {
        let sandbox = ProcessSandbox::new();
        let dirs = LayeredDirs::new("planted");
        let Some(spec) = layered(&sandbox, &dirs) else {
            return;
        };
        let elsewhere = dirs.base.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, dirs.changes.join("hv2")).expect("plant");

        let err = sandbox
            .run(&SandboxCommand::new("/bin/true"), &spec)
            .expect_err("a link on the way to a mount point is refused");
        assert!(
            matches!(&err, SandboxError::InvalidSpec(m) if m.contains("symbolic link")),
            "{err}"
        );
        assert!(
            std::fs::read_dir(&elsewhere)
                .expect("elsewhere")
                .next()
                .is_none(),
            "something was made through the link"
        );
    }

    /// Under this variable, [`slow_helper`] is the workload: it prints
    /// `first`, waits this many milliseconds, prints `second`, then waits as
    /// long again before exiting.
    const SLOW_HELPER_MS: &str = "HV2_SANDBOX_SLOW_HELPER_MS";

    #[test]
    fn slow_helper() {
        use std::io::Write;
        let Ok(ms) = std::env::var(SLOW_HELPER_MS) else {
            return;
        };
        let pause = Duration::from_millis(ms.parse().expect("milliseconds"));
        println!("first");
        std::io::stdout().flush().unwrap();
        std::thread::sleep(pause);
        eprintln!("second");
        std::thread::sleep(pause);
    }

    /// This test binary, re-run as [`slow_helper`] with `pause_ms`.
    fn slow_command(pause_ms: u64) -> SandboxCommand {
        let exe = std::env::current_exe().expect("this test binary's own path");
        let command = SandboxCommand::new(exe.to_string_lossy())
            .args(["--exact", "process::tests::slow_helper", "--nocapture"])
            .env(SLOW_HELPER_MS, pause_ms.to_string());
        #[cfg(windows)]
        let command = command
            .env("SystemRoot", r"C:\Windows")
            .env("PATH", r"C:\Windows\System32");
        command
    }

    /// A grant that cannot be honoured refuses the run, on every platform and
    /// before anything starts: a path that is not absolute or not there, and
    /// a read-write grant inside a root of the caller's choosing where the
    /// platform has nowhere to put it, which is everywhere but Linux.
    #[test]
    fn a_grant_that_cannot_be_honoured_refuses_the_run() {
        let here = std::env::temp_dir();
        let run = |spec: SandboxSpec| ProcessSandbox::new().run(&SandboxCommand::new("x"), &spec);
        let grants = |read_only: Vec<std::path::PathBuf>, read_write| crate::PathGrants {
            read_only,
            read_write,
            denied: Vec::new(),
        };
        for bad in [
            std::path::PathBuf::from("relative"),
            here.join("hv2-not-there"),
        ] {
            let refused = run(SandboxSpec {
                grants: grants(vec![bad], Vec::new()),
                ..SandboxSpec::unconfined()
            });
            assert!(
                matches!(&refused, Err(SandboxError::InvalidSpec(why)) if why.contains("granted path")),
                "{refused:?}"
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            let refused = run(SandboxSpec {
                filesystem: FilesystemPolicy::Isolated {
                    root: here.clone(),
                    read_only: Vec::new(),
                },
                grants: grants(Vec::new(), vec![here.clone()]),
                best_effort: true,
                ..SandboxSpec::unconfined()
            });
            assert!(
                matches!(&refused, Err(SandboxError::InvalidSpec(why)) if why.contains("read-write grant")),
                "{refused:?}"
            );
        }
    }

    /// A denied path that cannot be honoured refuses the run, on every
    /// platform and before anything starts: one that is not absolute or not
    /// there, and one with a granted path under it.
    #[test]
    fn a_denial_that_cannot_be_honoured_refuses_the_run() {
        let here = std::env::temp_dir();
        let run = |grants: crate::PathGrants| {
            ProcessSandbox::new().run(
                &SandboxCommand::new("x"),
                &SandboxSpec {
                    grants,
                    best_effort: true,
                    ..SandboxSpec::unconfined()
                },
            )
        };
        for bad in [
            std::path::PathBuf::from("relative"),
            here.join("hv2-not-there"),
        ] {
            let refused = run(crate::PathGrants {
                denied: vec![bad],
                ..crate::PathGrants::default()
            });
            assert!(
                matches!(&refused, Err(SandboxError::InvalidSpec(why)) if why.contains("denied path")),
                "{refused:?}"
            );
        }
        // The same path both ways, and a grant beneath a denial.
        let parent = here.parent().expect("the temporary directory has a parent");
        for denied in [here.clone(), parent.to_path_buf()] {
            let refused = run(crate::PathGrants {
                read_only: vec![here.clone()],
                read_write: Vec::new(),
                denied: vec![denied],
            });
            assert!(
                matches!(&refused, Err(SandboxError::InvalidSpec(why)) if why.contains("is under denied path")),
                "{refused:?}"
            );
        }

        // Asking for one is asking for the control that enforces it, and
        // giving that control up gives the denial up where it can be seen.
        let spec = SandboxSpec {
            grants: crate::PathGrants {
                denied: vec![here],
                ..crate::PathGrants::default()
            },
            ..SandboxSpec::unconfined()
        };
        assert_eq!(spec.required(), vec![Control::PathDenial]);
        assert!(spec
            .without_controls(&[Control::PathDenial])
            .grants
            .denied
            .is_empty());
    }

    /// Output reaches the sink while the workload is still running -- the
    /// point of streaming -- and is not also collected.
    #[test]
    fn output_is_streamed_as_it_arrives_not_after_the_exit() {
        use std::sync::Mutex;
        type Seen = Vec<(std::time::Instant, OutputStream, Vec<u8>)>;
        let seen: Arc<Mutex<Seen>> = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        let io = RunIo {
            on_output: Some(Arc::new(move |stream, bytes: &[u8]| {
                sink_seen
                    .lock()
                    .unwrap()
                    .push((std::time::Instant::now(), stream, bytes.to_vec()));
            })),
            cancel: None,
            on_start: None,
        };
        let output = ProcessSandbox::new()
            .run_with(&slow_command(1500), &SandboxSpec::unconfined(), &io)
            .expect("run");
        let ended = std::time::Instant::now();
        assert_eq!(output.exit_code, Some(0));
        assert!(
            output.stdout.is_empty() && output.stderr.is_empty(),
            "collected as well"
        );

        let seen = seen.lock().unwrap();
        let text = |want: OutputStream| -> String {
            seen.iter()
                .filter(|(_, s, _)| *s == want)
                .map(|(_, _, b)| String::from_utf8_lossy(b).into_owned())
                .collect()
        };
        assert!(text(OutputStream::Stdout).contains("first"), "{seen:?}");
        assert!(text(OutputStream::Stderr).contains("second"), "{seen:?}");
        let first_at = seen
            .iter()
            .find(|(_, _, b)| String::from_utf8_lossy(b).contains("first"))
            .map(|(t, _, _)| *t)
            .unwrap();
        assert!(
            ended.duration_since(first_at) >= Duration::from_millis(2000),
            "`first` arrived only {:?} before the run ended",
            ended.duration_since(first_at)
        );
    }

    /// Setting the cancel flag stops the workload, and the run returns.
    #[test]
    fn a_cancelled_run_stops_the_workload_and_returns() {
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let io = RunIo {
            on_output: None,
            cancel: Some(Arc::clone(&cancel)),
            on_start: None,
        };
        let flag = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        let output = ProcessSandbox::new()
            .run_with(&slow_command(60_000), &SandboxSpec::unconfined(), &io)
            .expect("run");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        assert!(!output.succeeded(), "{output:?}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("second"),
            "it ran on past the cancel"
        );
    }

    /// The trait's default, for a backend with no streaming of its own:
    /// the output still reaches the sink, once the run is over.
    #[test]
    fn the_default_run_with_hands_collected_output_to_the_sink() {
        struct Canned;
        impl Sandbox for Canned {
            fn name(&self) -> &str {
                "canned"
            }
            fn controls(&self) -> Controls {
                Controls::none()
            }
            fn run(
                &self,
                _: &SandboxCommand,
                _: &SandboxSpec,
            ) -> Result<SandboxOutput, SandboxError> {
                Ok(SandboxOutput {
                    exit_code: Some(0),
                    signal: None,
                    stdout: b"out".to_vec(),
                    stderr: b"err".to_vec(),
                    killed_by: None,
                    unenforced: Vec::new(),
                })
            }
        }
        let got = Arc::new(std::sync::Mutex::new(Vec::new()));
        let g = Arc::clone(&got);
        let io = RunIo {
            on_output: Some(Arc::new(move |s, b: &[u8]| {
                g.lock().unwrap().push((s, b.to_vec()));
            })),
            cancel: None,
            on_start: None,
        };
        let out = Canned
            .run_with(&SandboxCommand::new("x"), &SandboxSpec::unconfined(), &io)
            .unwrap();
        assert!(out.stdout.is_empty());
        assert_eq!(
            *got.lock().unwrap(),
            vec![
                (OutputStream::Stdout, b"out".to_vec()),
                (OutputStream::Stderr, b"err".to_vec())
            ]
        );
    }

    /// A program that exists on every platform CI runs on, printing its
    /// argument.
    fn echo() -> SandboxCommand {
        #[cfg(windows)]
        {
            SandboxCommand::new("cmd.exe").args(["/C", "echo", "hello"])
        }
        #[cfg(not(windows))]
        {
            SandboxCommand::new("/bin/echo").args(["hello"])
        }
    }

    #[test]
    fn a_probe_reports_something_about_every_control() {
        let sandbox = ProcessSandbox::new();
        let controls = sandbox.controls();

        // Every control is either enforced or explained. Silence about one
        // would leave a caller unable to tell "not supported" from "nobody
        // checked".
        for control in Control::ALL {
            assert!(
                controls.enforces(control) || controls.reason(control).is_some(),
                "{control} is neither enforced nor explained"
            );
        }
    }

    #[test]
    fn an_unconfined_program_runs_and_its_output_comes_back() {
        let sandbox = ProcessSandbox::new();
        let output = sandbox
            .run(&echo(), &SandboxSpec::unconfined())
            .expect("an unconfined run should work anywhere");

        assert!(output.succeeded(), "got: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("hello"),
            "stdout was {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(output.unenforced.is_empty());
    }

    #[test]
    fn a_control_this_host_lacks_refuses_the_run() {
        // Built to claim nothing, so every spec that asks for something is
        // refused. This is the behaviour that matters most: silently running
        // unconfined is how a caller comes to believe the opposite of the
        // truth.
        let sandbox = ProcessSandbox::with_controls(Controls::none());
        let spec = SandboxSpec {
            network: NetworkPolicy::Denied,
            ..SandboxSpec::default()
        };

        let err = sandbox
            .run(&echo(), &spec)
            .expect_err("a sandbox enforcing nothing must refuse to pretend");
        assert!(
            matches!(err, SandboxError::Unsupported { .. }),
            "got: {err}"
        );
    }

    #[test]
    fn best_effort_runs_and_reports_what_it_could_not_enforce() {
        let sandbox = ProcessSandbox::with_controls(Controls::none());
        let spec = SandboxSpec {
            network: NetworkPolicy::Denied,
            no_new_privileges: true,
            ..SandboxSpec::default()
        }
        .best_effort();

        let output = sandbox.run(&echo(), &spec).expect("best effort runs");
        assert_eq!(
            output.unenforced,
            vec![Control::NetworkIsolation, Control::NoNewPrivileges],
            "a caller that opted into best-effort still has to be able to find out what it got"
        );
    }

    #[test]
    fn a_program_that_does_not_exist_is_a_spawn_error() {
        let sandbox = ProcessSandbox::new();
        let err = sandbox
            .run(
                &SandboxCommand::new("this-program-does-not-exist-anywhere"),
                &SandboxSpec::unconfined(),
            )
            .expect_err("a missing program is not an exit code");
        assert!(matches!(err, SandboxError::Spawn { .. }), "got: {err}");
    }

    #[test]
    fn an_empty_program_is_refused_before_anything_is_spawned() {
        let sandbox = ProcessSandbox::new();
        assert!(matches!(
            sandbox.run(&SandboxCommand::new("   "), &SandboxSpec::unconfined()),
            Err(SandboxError::InvalidSpec(_))
        ));
    }

    #[test]
    fn a_zero_memory_limit_is_refused_rather_than_starving_the_program() {
        let sandbox = ProcessSandbox::new();
        let spec = SandboxSpec {
            memory_bytes: Some(0),
            ..SandboxSpec::unconfined()
        };
        assert!(matches!(
            sandbox.run(&echo(), &spec),
            Err(SandboxError::InvalidSpec(_))
        ));
    }

    /// Before the host is asked anything: a port of zero names no listener
    /// on any platform.
    #[test]
    fn a_proxy_at_port_zero_is_refused() {
        let sandbox = ProcessSandbox::new();
        let spec = SandboxSpec {
            network: NetworkPolicy::Proxy { port: 0 },
            ..SandboxSpec::unconfined()
        };
        assert!(matches!(
            sandbox.run(&echo(), &spec.best_effort()),
            Err(SandboxError::InvalidSpec(_))
        ));
    }

    /// Turns this test binary into an allocator when the memory-limit test
    /// re-executes it.
    ///
    /// The workload has to fit under the cap it is testing. PowerShell, which
    /// this used to run, spends most of a 256 MiB budget starting up, and on a
    /// cold CI runner it spent the whole wall-clock deadline doing so -- a
    /// timeout that said nothing either way about the memory limit.
    #[cfg(windows)]
    const ALLOC_HELPER_BYTES: &str = "HV2_SANDBOX_ALLOC_HELPER_BYTES";

    #[cfg(windows)]
    #[test]
    fn alloc_helper() {
        // Does nothing when run as an ordinary test. Under the variable it is
        // the workload: ask Windows to commit the requested bytes and say
        // which answer came back. `try_reserve_exact` rather than a plain
        // allocation, so a refusal is a value this process can print instead
        // of an abort with nothing in it to assert on.
        let Ok(requested) = std::env::var(ALLOC_HELPER_BYTES) else {
            return;
        };
        let bytes: usize = requested.parse().expect("a byte count");
        let mut buffer: Vec<u8> = Vec::new();
        match buffer.try_reserve_exact(bytes) {
            Ok(()) => println!("COMMITTED {bytes}"),
            Err(err) => eprintln!("REFUSED {bytes}: {err}"),
        }
    }

    /// Run [`alloc_helper`] confined to `cap` bytes, asking it for `ask`.
    #[cfg(windows)]
    fn allocate_confined(sandbox: &ProcessSandbox, cap: u64, ask: usize) -> SandboxOutput {
        let exe = std::env::current_exe().expect("this test binary's own path");
        let command = SandboxCommand::new(exe.to_string_lossy())
            .args(["--exact", "process::tests::alloc_helper", "--nocapture"])
            .env(ALLOC_HELPER_BYTES, ask.to_string())
            .env("SystemRoot", r"C:\Windows")
            .env("PATH", r"C:\Windows\System32");
        let spec = SandboxSpec {
            memory_bytes: Some(cap),
            wall_clock: Some(Duration::from_secs(60)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        sandbox.run(&command, &spec).expect("run")
    }

    /// Turns this test binary into a memory hog when the Linux memory-limit
    /// test re-executes it.
    ///
    /// It *touches* what it allocates, which is the whole point on Linux:
    /// `memory.max` does not refuse a mapping, it accounts pages as they are
    /// faulted in and kills the cgroup when the charge exceeds the cap. A
    /// helper that only called `malloc` would sail past any limit.
    #[cfg(target_os = "linux")]
    const HOG_HELPER_MIB: &str = "HV2_SANDBOX_HOG_HELPER_MIB";

    #[cfg(target_os = "linux")]
    #[test]
    fn hog_helper() {
        let Ok(requested) = std::env::var(HOG_HELPER_MIB) else {
            return;
        };
        let mib: usize = requested.parse().expect("a megabyte count");
        let mut held: Vec<Vec<u8>> = Vec::new();
        for _ in 0..mib {
            // One megabyte at a time, written to, so every page is charged to
            // the cgroup rather than left as an untouched reservation.
            let mut chunk = vec![0u8; 1024 * 1024];
            for page in chunk.chunks_mut(4096) {
                page[0] = 1;
            }
            held.push(chunk);
        }
        println!("COMMITTED {mib}");
    }

    /// Run [`hog_helper`] under `cap` bytes, asking it to touch `ask` MiB.
    #[cfg(target_os = "linux")]
    fn hog_confined(sandbox: &ProcessSandbox, cap: u64, ask: usize) -> SandboxOutput {
        let exe = std::env::current_exe().expect("this test binary's own path");
        let command = SandboxCommand::new(exe.to_string_lossy())
            .args(["--exact", "process::tests::hog_helper", "--nocapture"])
            .env(HOG_HELPER_MIB, ask.to_string());
        let spec = SandboxSpec {
            memory_bytes: Some(cap),
            wall_clock: Some(Duration::from_secs(60)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        sandbox.run(&command, &spec).expect("run")
    }

    /// The Linux half of the memory limit, which had no test at all.
    ///
    /// `linux.rs` implements namespaces, `pivot_root` and the cgroup v2 caps,
    /// and every confinement test in this module that touches memory or
    /// process count was `#[cfg(windows)]`. So `Control::Memory` was reported
    /// as enforced here on the strength of a successful write to `memory.max`
    /// and nothing else -- the same shape of evidence the Windows test was
    /// written to replace.
    ///
    /// Skips honestly where the controller is not delegated, which is most
    /// unprivileged hosts; see `CgroupScope::create` for why that happens and
    /// what it now does about it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_memory_limit_kills_a_workload_that_touches_past_it() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::Memory) {
            eprintln!("skipping: the memory controller is not delegated to this cgroup");
            return;
        }

        // Well over the cap, and touched, so the charge is real.
        let over = hog_confined(&sandbox, 64 * 1024 * 1024, 512);
        assert!(
            !String::from_utf8_lossy(&over.stdout).contains("COMMITTED"),
            "a workload 8x over its cap should not have finished: {over:?}"
        );
        assert!(
            over.signal.is_some() || over.exit_code.is_some_and(|c| c != 0),
            "it should have been killed or have failed, not succeeded: {over:?}"
        );

        // The other direction, and the reason this is evidence rather than a
        // coincidence: the same helper under a cap above what it asks for is
        // allowed to finish. A one-sided test also passes on a machine that
        // simply could not allocate.
        let under = hog_confined(&sandbox, 256 * 1024 * 1024, 16);
        assert!(
            String::from_utf8_lossy(&under.stdout).contains("COMMITTED 16"),
            "16 MiB under a 256 MiB cap should have been allowed: {under:?}"
        );
    }

    /// A busy loop for one second, and the CPU its cgroup used, read from
    /// the `cpu.stat` of the cgroup2 mount the workload is given:
    /// `(usage_usec, nr_throttled)`.
    #[cfg(target_os = "linux")]
    fn spin_for_a_second(sandbox: &ProcessSandbox, millicores: u32) -> (u64, u64) {
        let command = SandboxCommand::new("/bin/sh").args([
            "-c",
            "timeout 1 sh -c 'while :; do :; done'; cat /sys/fs/cgroup/cpu.stat",
        ]);
        let spec = SandboxSpec {
            cpu_millicores: Some(millicores),
            wall_clock: Some(Duration::from_secs(30)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        let out = sandbox.run(&command, &spec).expect("run");
        let stat = String::from_utf8_lossy(&out.stdout).to_string();
        let field = |name: &str| {
            stat.lines()
                .find_map(|l| l.strip_prefix(name)?.trim().parse::<u64>().ok())
                .unwrap_or_else(|| panic!("no {name} in cpu.stat: {out:?}"))
        };
        (field("usage_usec "), field("nr_throttled "))
    }

    /// The cpu controller: a busy loop under a tenth of a CPU gets about a
    /// tenth of a second of it in a second, and is throttled; under four
    /// CPUs the same loop gets most of a second. Both directions, so a host
    /// that could not run the loop does not pass.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cpu_rate_limit_throttles_a_busy_workload_on_linux() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::CpuRate) {
            eprintln!("skipping: the cpu controller is not delegated to this cgroup");
            return;
        }
        let (capped, throttled) = spin_for_a_second(&sandbox, 100);
        assert!(capped < 300_000, "{capped} us of CPU under a 0.1 CPU cap");
        assert!(throttled > 0, "never throttled under a 0.1 CPU cap");
        let (free, _) = spin_for_a_second(&sandbox, 4000);
        assert!(free > 500_000, "only {free} us of CPU under a 4 CPU cap");

        // Below what the kernel can enforce: refused, not rounded up.
        let spec = SandboxSpec {
            cpu_millicores: Some(5),
            ..SandboxSpec::default()
        };
        assert!(matches!(
            sandbox.run(&SandboxCommand::new("/bin/true"), &spec),
            Err(SandboxError::InvalidSpec(_))
        ));
    }

    /// With an id range, a workload's root can make another user's files and
    /// become that user, and the host sees them owned by the range: which
    /// the caller cannot remove itself, and `remove_mapped_tree` can.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_workload_given_an_id_range_has_other_users_and_they_can_be_cleaned_up() {
        use std::os::unix::fs::MetadataExt;
        if !ProcessSandbox::new()
            .controls()
            .enforces(Control::ProcessIsolation)
        {
            eprintln!("skipping: processes cannot be isolated here");
            return;
        }
        let Some(range) = crate::IdRange::of_current_user() else {
            eprintln!("skipping: /etc/subuid and /etc/subgid give this user no range");
            return;
        };
        // SAFETY: getuid has no preconditions.
        let root = unsafe { libc::getuid() } == 0;
        let dir = std::env::temp_dir().join(format!("hv2-ids-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let sub = dir.join("sub");
        let line = format!(
            "grep CapEff /proc/self/status; cat /proc/self/uid_map; mkdir {sub} && chown 1000:1000 {sub} && chmod 755 {sub} && \
             setpriv --reuid=1000 --regid=1000 --clear-groups sh -c 'id -u; touch {sub}/f' && \
             echo made",
            sub = sub.display()
        );
        let spec = SandboxSpec {
            isolate_processes: true,
            network: NetworkPolicy::Host,
            id_range: Some(range),
            wall_clock: Some(Duration::from_secs(30)),
            ..SandboxSpec::default()
        };
        let out = ProcessSandbox::new()
            .run(&SandboxCommand::new("/bin/sh").args(["-c", &line]), &spec)
            .expect("run");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.ends_with("1000\nmade\n"), "{out:?}");
        assert_eq!(stdout.lines().count(), 5, "two map lines: {out:?}");
        // Docker's set and nothing more: no CAP_SYS_ADMIN (21).
        assert_eq!(
            stdout.lines().next(),
            Some(format!("CapEff:\t{:016x}", super::linux::CONTAINER_CAPABILITIES).as_str()),
            "{out:?}"
        );
        assert_eq!(super::linux::CONTAINER_CAPABILITIES, 0x405fb);
        let owner = |path: &std::path::Path| std::fs::metadata(path).expect("stat").uid();
        assert_eq!(owner(&sub), range.uid_start + 999);
        assert_eq!(owner(&sub.join("f")), range.uid_start + 999);
        if !root {
            assert!(
                std::fs::remove_dir_all(&sub).is_err(),
                "removable without the range"
            );
        }
        crate::process::remove_mapped_tree(&sub, range).expect("remove");
        assert!(!sub.exists());
        std::fs::remove_dir(&dir).expect("rmdir");
    }

    /// The pids controller, same reasoning.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_limit_stops_the_workload_spawning_past_it_on_linux() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::ProcessCount) {
            eprintln!("skipping: the pids controller is not delegated to this cgroup");
            return;
        }

        // `sh` itself is one process; the `sh -c` it tries to start is the
        // second, and pids.max=1 is what refuses it. Nothing in this crate is
        // consulted at that moment, which is the point.
        let command = SandboxCommand::new("/bin/sh").args(["-c", "/bin/sh -c 'echo nested'"]);
        let spec = SandboxSpec {
            max_processes: Some(1),
            wall_clock: Some(Duration::from_secs(30)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        let out = sandbox.run(&command, &spec).expect("run");
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("nested"),
            "the nested shell should not have run under pids.max=1: {out:?}"
        );
    }

    /// A workload cannot lift the limit it runs under. On the host's network
    /// it sees a sysfs with the cgroup tree in it, and it runs as the user
    /// who owns its cgroup's files: before the cgroup namespace it wrote
    /// `max` to its own `pids.max` and moved itself into its caller's
    /// cgroup, both through the caller's root at `/proc/<pid>/root`, and was
    /// under no limit. Now it sees its own cgroup as the root of the tree,
    /// with its limit in it, and both writes are refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_workload_cannot_lift_the_limit_it_runs_under() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::ProcessCount) {
            eprintln!("skipping: the pids controller is not delegated to this cgroup");
            return;
        }
        let ours = std::fs::read_to_string("/proc/self/cgroup").expect("our cgroup");
        let ours = ours.trim().trim_start_matches("0::").to_string();

        let script = r#"
exec 2>&1
host=/proc/$CALLER/root/sys/fs/cgroup
echo "sees $(cat /proc/self/cgroup) limit $(cat /sys/fs/cgroup/pids.max)"
echo max > /sys/fs/cgroup/pids.max && echo RAISED
echo $$ > "$host$CALLER_CGROUP/cgroup.procs" && echo LEFT
echo "after $(cat /proc/self/cgroup) limit $(cat /sys/fs/cgroup/pids.max) uid $(id -u)"
"#;
        let mut command = SandboxCommand::new("/bin/sh").args(["-c", script]);
        command
            .env
            .insert("CALLER".into(), std::process::id().to_string());
        command.env.insert("CALLER_CGROUP".into(), ours);
        let spec = SandboxSpec {
            max_processes: Some(16),
            wall_clock: Some(Duration::from_secs(30)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        let out = sandbox.run(&command, &spec).expect("run");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("sees 0::/ limit 16"),
            "the workload should see its own cgroup as the root, with its limit: {text}"
        );
        assert!(!text.contains("RAISED"), "it raised its own limit: {text}");
        assert!(!text.contains("LEFT"), "it left its cgroup: {text}");
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        assert!(
            text.contains(&format!("after 0::/ limit 16 uid {uid}")),
            "it should end where it started, as the caller's uid: {text}"
        );
    }

    /// A root caller runs the workload as the user it names, holding no
    /// capability, with namespaces made by root and no user namespace; a
    /// caller that is not root is refused, never quietly run as itself.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_workload_runs_as_the_user_it_is_given() {
        let sandbox = ProcessSandbox::new();
        let script = r#"
exec 2>&1
echo "ids $(id -u) $(id -g) [$(id -G)]"
grep -E "CapEff|NoNewPrivs" /proc/self/status
[ -w /sys/fs/cgroup/pids.max ] && echo max > /sys/fs/cgroup/pids.max && echo RAISED
echo ran
"#;
        let command = SandboxCommand::new("/bin/sh").args(["-c", script]);
        let nobody = crate::RunAs {
            uid: 65534,
            gid: 65534,
            groups: Vec::new(),
        };
        let spec = SandboxSpec {
            run_as: Some(nobody.clone()),
            wall_clock: Some(Duration::from_secs(30)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        if !caller_is_root() {
            let refused = sandbox.run(&command, &spec).expect_err("refused");
            assert!(refused.to_string().contains("root"), "{refused}");
            return;
        }
        let out = sandbox.run(&command, &spec).expect("run");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("ids 65534 65534 [65534]"), "{text}");
        assert!(text.contains("CapEff:\t0000000000000000"), "{text}");
        assert!(
            text.contains("NoNewPrivs:\t1"),
            "a setuid program would give root back: {text}"
        );
        assert!(text.contains("ran"), "{text}");

        // With the namespaces a confined spec asks for, made by root, and a
        // limit in a cgroup root owns.
        let confined = SandboxSpec {
            run_as: Some(nobody),
            max_processes: sandbox
                .controls()
                .enforces(Control::ProcessCount)
                .then_some(16),
            network: NetworkPolicy::Denied,
            isolate_processes: true,
            no_new_privileges: true,
            wall_clock: Some(Duration::from_secs(30)),
            best_effort: true,
            ..SandboxSpec::default()
        };
        let out = sandbox.run(&command, &confined).expect("run confined");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("ids 65534 65534 [65534]"), "{text}");
        assert!(text.contains("CapEff:\t0000000000000000"), "{text}");
        assert!(!text.contains("RAISED"), "it raised its limit: {text}");
        assert!(text.contains("ran"), "{text}");
    }

    /// A watcher is told the cgroup's id before the workload starts and
    /// again when it has ended, and it is the cgroup the workload is in: the
    /// root of the cgroup tree the workload sees. A spec with a watcher and no
    /// limit still gets one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cgroup_watcher_hears_of_the_workloads_cgroup_first() {
        #[derive(Default)]
        struct Seen(std::sync::Mutex<Vec<(&'static str, u64)>>);
        impl crate::CgroupWatch for Seen {
            fn entered(&self, id: u64) -> Result<(), String> {
                self.0.lock().unwrap().push(("entered", id));
                Ok(())
            }
            fn left(&self, id: u64) {
                self.0.lock().unwrap().push(("left", id));
            }
        }
        let seen = Arc::new(Seen::default());
        let sandbox = ProcessSandbox::new();
        let command = SandboxCommand::new("/bin/sh").args(["-c", "stat -c %i /sys/fs/cgroup"]);
        let spec = SandboxSpec {
            cgroup_watch: Some(crate::CgroupWatcher(seen.clone())),
            wall_clock: Some(Duration::from_secs(30)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        let controls = sandbox.controls();
        if !controls.enforces(Control::Memory) && !controls.enforces(Control::ProcessCount) {
            let refused = sandbox.run(&command, &spec).expect_err("refused");
            assert!(refused.to_string().contains("cgroup"), "{refused}");
            assert!(seen.0.lock().unwrap().is_empty());
            return;
        }
        let out = sandbox.run(&command, &spec).expect("run");
        let inode: u64 = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("an inode number");
        assert_eq!(
            *seen.0.lock().unwrap(),
            vec![("entered", inode), ("left", inode)]
        );

        // A watcher that refuses stops the run before anything starts.
        struct No;
        impl crate::CgroupWatch for No {
            fn entered(&self, _: u64) -> Result<(), String> {
                Err("not this one".into())
            }
            fn left(&self, _: u64) {
                panic!("left without having entered");
            }
        }
        let refused = SandboxSpec {
            cgroup_watch: Some(crate::CgroupWatcher(Arc::new(No))),
            ..spec
        };
        let err = sandbox.run(&command, &refused).expect_err("stopped");
        assert!(err.to_string().contains("not this one"), "{err}");
    }

    /// The limit is the workload's, not the user's. With `RLIMIT_NPROC` set
    /// beside `pids.max`, a caller whose user already owned more threads than
    /// the limit -- counted host-wide -- had every spawn refused with EAGAIN.
    /// The caller here makes sure of that by holding 80 threads itself.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_limit_counts_the_workload_not_everything_the_user_runs() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::ProcessCount) {
            eprintln!("skipping: the pids controller is not delegated to this cgroup");
            return;
        }

        let release = std::sync::Arc::new(std::sync::Barrier::new(81));
        let held: Vec<_> = (0..80)
            .map(|_| {
                let release = std::sync::Arc::clone(&release);
                std::thread::spawn(move || {
                    release.wait();
                })
            })
            .collect();

        // One fork, well inside the limit of 8. It has to fork: the per-user
        // count was checked at fork, so a workload that only execs would pass
        // with the bug in place -- which is how this test's first draft did.
        let command = SandboxCommand::new("/bin/sh").args(["-c", "/bin/true && echo ran"]);
        let spec = SandboxSpec {
            max_processes: Some(8),
            wall_clock: Some(Duration::from_secs(30)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        let result = sandbox.run(&command, &spec);

        release.wait();
        for thread in held {
            thread.join().unwrap();
        }
        let out = result.expect("a limit of 8 must not count the caller's own 80 threads");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ran");
    }

    #[cfg(windows)]
    #[test]
    fn a_memory_limit_stops_the_workload_allocating_past_it() {
        // The process-count test proves the kernel refuses a second process.
        // This proves the other half of the job object: the workload asks for
        // memory past the cap and Windows refuses that too. Without it,
        // Control::Memory was reported as enforced on the strength of
        // SetInformationJobObject returning success.
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::Memory) {
            eprintln!("skipping: this host has no usable job objects");
            return;
        }

        const ASK: usize = 512 * 1024 * 1024;

        let capped = allocate_confined(&sandbox, 128 * 1024 * 1024, ASK);
        assert!(
            String::from_utf8_lossy(&capped.stderr).contains("REFUSED"),
            "the allocation should have been refused by the job limit: {capped:?}"
        );

        // The other direction, and the reason this is evidence rather than a
        // coincidence: the same request under a cap above it is granted. A
        // one-sided test also passes on a machine that simply had no memory to
        // spare, which would say nothing about whether the cap did anything.
        let roomy = allocate_confined(&sandbox, 2 * 1024 * 1024 * 1024, ASK);
        assert!(
            String::from_utf8_lossy(&roomy.stdout).contains("COMMITTED"),
            "the same request under a larger cap should have been granted: {roomy:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_process_limit_stops_the_workload_spawning_past_it() {
        // The evidence that this is a kernel limit and not a policy object:
        // the workload asks Windows for a second process and Windows refuses.
        // Nothing in this crate is consulted at that moment.
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::ProcessCount) {
            eprintln!("skipping: this host has no usable job objects");
            return;
        }

        let command = SandboxCommand::new("cmd.exe")
            .args(["/C", "cmd.exe /C echo nested"])
            .env("SystemRoot", r"C:\Windows")
            .env("PATH", r"C:\Windows\System32");
        let spec = SandboxSpec {
            // One process: the shell itself, and nothing it tries to start.
            max_processes: Some(1),
            wall_clock: Some(Duration::from_secs(10)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };

        let output = sandbox.run(&command, &spec).expect("run");
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("nested"),
            "the nested process ran, so the limit did not bind: {output:?}"
        );
        assert!(!output.succeeded(), "got: {output:?}");
    }

    /// Run `sh -c script` confined, returning trimmed stdout.
    ///
    /// These ask the workload what it can see, which is the only question that
    /// settles whether an isolation claim is true. A test that read
    /// `controls()` back would pass on a backend that reported the set and
    /// applied none of it.
    #[cfg(target_os = "linux")]
    fn confined_shell(sandbox: &ProcessSandbox, script: &str, spec: &SandboxSpec) -> String {
        let command = SandboxCommand::new("/bin/sh").args(["-c", script]);
        let output = sandbox.run(&command, spec).expect("run");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_isolated_workload_is_pid_1_and_cannot_see_the_host() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::ProcessIsolation) {
            eprintln!(
                "skipping: {}",
                sandbox
                    .controls()
                    .reason(Control::ProcessIsolation)
                    .unwrap_or("process isolation unavailable")
            );
            return;
        }

        let mut spec = SandboxSpec::untrusted(64 * 1024 * 1024, Duration::from_secs(10));
        spec.best_effort = true;

        // unshare(CLONE_NEWPID) moves the *next* child into the namespace, not
        // the caller. Without the second fork this reads as the host's pid,
        // and the isolation claim would be false in a way nothing else shows.
        assert_eq!(
            confined_shell(&sandbox, "echo $$", &spec),
            "1",
            "the workload should be PID 1 in its own namespace"
        );

        // A PID namespace alone does not hide the process table: /proc is
        // inherited from the host's namespace unless it is remounted. Before
        // that remount this counted 48 on the machine it was first run on.
        let visible: usize = confined_shell(&sandbox, "ls /proc | grep -c '^[0-9]'", &spec)
            .parse()
            .expect("a count");
        let on_host = std::fs::read_dir("/proc")
            .expect("/proc")
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .chars()
                    .all(|c| c.is_ascii_digit())
            })
            .count();

        assert!(
            visible <= 5,
            "the workload can see {visible} processes; the host has {on_host}"
        );
        assert!(
            on_host > visible,
            "the host should have more processes than the sandbox, or this proves nothing"
        );
    }

    /// A proxied workload has one address: the port its caller listens on.
    /// It talks to what is there, reaches no other port of the host's
    /// loopback, and has no interface but its own loopback.
    ///
    /// Three ways, because each sets the namespace up differently: the
    /// network by itself; with the processes isolated, where the relay must
    /// be started before the PID namespace exists; and confined to granted
    /// paths, where the root made for the run is removed afterwards.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_proxied_workload_reaches_its_one_port_and_no_other() {
        use std::io::{BufRead, BufReader, Write};

        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::NetworkProxy) {
            eprintln!(
                "skipping: {}",
                sandbox
                    .controls()
                    .reason(Control::NetworkProxy)
                    .unwrap_or("a network kept to one port is unavailable")
            );
            return;
        }

        // What stands in for the caller's proxy: it answers each line it is
        // sent, so reaching it is shown by the answer and not by a connect.
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = proxy.local_addr().expect("address").port();
        std::thread::spawn(move || {
            for stream in proxy.incoming().flatten() {
                let mut line = String::new();
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                if reader.read_line(&mut line).is_ok() {
                    let mut stream = stream;
                    let _ = write!(stream, "heard {line}");
                }
            }
        });
        // And a port that is not the proxy's, on the same loopback.
        let other = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let elsewhere = other.local_addr().expect("address").port();
        other.set_nonblocking(true).expect("nonblocking");

        let script = format!(
            "exec 3<>/dev/tcp/127.0.0.1/{port} && echo ping >&3 && head -n1 <&3; exec 3>&-; \
             if (echo > /dev/tcp/127.0.0.1/{elsewhere}) 2>/dev/null; then echo OPEN; else echo CLOSED; fi; \
             ls /sys/class/net | wc -l; \
             wait; echo waited"
        );
        let said = |spec: &SandboxSpec| {
            let command = SandboxCommand::new("/bin/bash")
                .args(["-c", script.as_str()])
                .env("PATH", "/usr/bin:/bin");
            let output = sandbox.run(&command, spec).expect("run");
            assert_eq!(output.killed_by, None, "{output:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };

        // With the host's network both ports answer, so CLOSED below is the
        // sandbox and not a listener nobody could reach.
        let host = SandboxSpec {
            wall_clock: Some(Duration::from_secs(20)),
            ..SandboxSpec::unconfined()
        };
        let open = said(&host);
        assert!(open.starts_with("heard ping\nOPEN\n"), "{open}");
        assert!(other.accept().is_ok(), "the other listener saw nothing");

        let alone = SandboxSpec {
            network: NetworkPolicy::Proxy { port },
            ..host.clone()
        };
        assert_eq!(
            alone.required(),
            vec![Control::WallClock, Control::NetworkProxy]
        );
        // `wait` returns: the process relaying the port is not the
        // workload's child, and a workload that waits is not kept by it.
        let expected = "heard ping\nCLOSED\n1\nwaited";
        assert_eq!(said(&alone), expected);

        let mut isolated = SandboxSpec::untrusted(64 * 1024 * 1024, Duration::from_secs(20));
        isolated.network = NetworkPolicy::Proxy { port };
        isolated.best_effort = true;
        assert_eq!(said(&isolated), expected);

        if sandbox.controls().enforces(Control::PathConfinement) {
            let confined = SandboxSpec {
                confine_paths: true,
                grants: crate::PathGrants {
                    read_only: ["/bin", "/usr", "/lib", "/lib64", "/sbin"]
                        .iter()
                        .map(std::path::PathBuf::from)
                        .filter(|path| path.exists())
                        .collect(),
                    ..crate::PathGrants::default()
                },
                ..alone
            };
            assert_eq!(said(&confined), expected);
        }

        assert!(
            other.accept().is_err(),
            "a proxied workload reached a port that was not its proxy's"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_network_isolated_workload_has_only_loopback() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::NetworkIsolation) {
            eprintln!("skipping: this host cannot isolate the network");
            return;
        }

        let mut spec = SandboxSpec::untrusted(64 * 1024 * 1024, Duration::from_secs(10));
        spec.best_effort = true;

        // An empty network namespace has loopback and nothing else, and
        // loopback comes up down. Anything more means the workload kept the
        // host's interfaces.
        let interfaces = confined_shell(&sandbox, "ls /sys/class/net | wc -l", &spec);
        assert_eq!(
            interfaces, "1",
            "a network-isolated workload should see only loopback"
        );
    }

    /// A scratch directory holding a root to pivot into and a file outside it.
    ///
    /// Both halves matter: the file outside is the one the workload must not be
    /// able to reach, and it has to be a real file on the host or its absence
    /// inside proves nothing.
    #[cfg(target_os = "linux")]
    struct ScratchRoot {
        base: std::path::PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl ScratchRoot {
        fn new(label: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("a clock after 1970")
                .as_nanos();
            let base = std::env::temp_dir().join(format!(
                "hv2-sandbox-{label}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(base.join("root")).expect("a scratch root");
            let scratch = Self { base };
            std::fs::write(scratch.outside(), b"host-only\n").expect("a file outside the root");
            scratch
        }

        fn root(&self) -> std::path::PathBuf {
            self.base.join("root")
        }

        /// A file that exists on the host and is not under the root.
        fn outside(&self) -> std::path::PathBuf {
            self.base.join("host-only-secret")
        }

        /// The policy that gives the workload this root, with enough of the
        /// host mounted read-only for `/bin/sh` to run inside it.
        fn policy(&self) -> crate::FilesystemPolicy {
            let read_only = ["/bin", "/usr", "/lib", "/lib64", "/sbin"]
                .iter()
                .map(std::path::PathBuf::from)
                .filter(|path| path.exists())
                .collect();
            crate::FilesystemPolicy::Isolated {
                root: self.root(),
                read_only,
            }
        }

        /// A spec asking for the filesystem control and nothing else that could
        /// be unavailable here and turn a failure into a different story.
        fn spec(&self) -> SandboxSpec {
            SandboxSpec {
                filesystem: self.policy(),
                network: NetworkPolicy::Host,
                wall_clock: Some(Duration::from_secs(20)),
                ..SandboxSpec::default()
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ScratchRoot {
        fn drop(&mut self) {
            // The mounts lived in the workload's own mount namespace and died
            // with it, so nothing here is still mounted in ours.
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// The reason to skip, or `None` when this host can isolate a filesystem.
    #[cfg(target_os = "linux")]
    fn filesystem_isolation_unavailable(sandbox: &ProcessSandbox) -> Option<String> {
        let controls = sandbox.controls();
        if controls.enforces(Control::FilesystemIsolation) {
            return None;
        }
        Some(
            controls
                .reason(Control::FilesystemIsolation)
                .unwrap_or("filesystem isolation unavailable")
                .to_string(),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_filesystem_isolated_workload_cannot_see_a_file_outside_its_root() {
        // The claim, stated as the workload's own view: this is the assertion
        // that would fail if `pivot_root` were swapped for a `chroot` that left
        // the old root mounted, or if the pivot silently did nothing. Reading
        // `controls()` back would pass in both of those cases.
        let sandbox = ProcessSandbox::new();
        if let Some(why) = filesystem_isolation_unavailable(&sandbox) {
            eprintln!("skipping: {why}");
            return;
        }

        let scratch = ScratchRoot::new("outside");
        assert!(
            scratch.outside().exists(),
            "the file has to exist on the host, or its absence inside proves nothing"
        );

        let script = format!(
            "if [ -e '{}' ]; then echo VISIBLE; else echo HIDDEN; fi",
            scratch.outside().display()
        );
        assert_eq!(
            confined_shell(&sandbox, &script, &scratch.spec()),
            "HIDDEN",
            "the workload reached a host file outside the root it was given"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_filesystem_isolated_workload_can_read_a_file_inside_its_root() {
        // The other direction, and the reason the test above is evidence rather
        // than a coincidence: a sandbox that showed the workload an empty or
        // broken filesystem would also hide the outside file, and would be
        // useless. The root has to be the one the spec named.
        let sandbox = ProcessSandbox::new();
        if let Some(why) = filesystem_isolation_unavailable(&sandbox) {
            eprintln!("skipping: {why}");
            return;
        }

        let scratch = ScratchRoot::new("inside");
        std::fs::write(scratch.root().join("inside-marker"), b"sandbox\n").expect("a file inside");

        assert_eq!(
            confined_shell(&sandbox, "cat /inside-marker", &scratch.spec()),
            "sandbox",
            "the directory the spec named should be the workload's root"
        );
    }

    /// The workload is root in its own user namespace, and must be root with
    /// no capabilities: the ones that namespace gives are what mounted its
    /// filesystem, and would unmake it. This is the test that failed before
    /// they were dropped: the remount succeeded and the write reached the host.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_workload_cannot_remount_a_read_only_grant_writable() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::PathConfinement) {
            eprintln!(
                "skipping: {}",
                sandbox
                    .controls()
                    .reason(Control::PathConfinement)
                    .unwrap_or("path confinement unavailable")
            );
            return;
        }

        let scratch = ScratchRoot::new("remount");
        let readable = scratch.base.join("readable");
        std::fs::create_dir_all(&readable).expect("a directory to read");
        let mut read_only: Vec<std::path::PathBuf> = ["/bin", "/usr", "/lib", "/lib64", "/sbin"]
            .iter()
            .map(std::path::PathBuf::from)
            .filter(|path| path.exists())
            .collect();
        read_only.push(readable.clone());
        let spec = SandboxSpec {
            grants: crate::PathGrants {
                read_only,
                read_write: Vec::new(),
                denied: Vec::new(),
            },
            confine_paths: true,
            network: NetworkPolicy::Host,
            wall_clock: Some(Duration::from_secs(20)),
            ..SandboxSpec::default()
        };

        // No redirect of mount's complaint: there is no /dev/null in there to
        // send it to, and a redirect that fails would skip the command.
        let script = format!(
            "command -v mount || echo NO-MOUNT-PROGRAM; \
             if mount -o remount,rw,bind '{readable}'; then echo REMOUNTED; else echo KEPT; fi; \
             if echo x > '{readable}/made'; then echo WROTE; else echo REFUSED; fi",
            readable = readable.display(),
        );
        let said = confined_shell(&sandbox, &script, &spec);
        assert!(
            !said.contains("NO-MOUNT-PROGRAM"),
            "without a mount program inside, nothing was attempted: {said}"
        );
        assert!(said.ends_with("KEPT\nREFUSED"), "{said}");
        assert!(
            !readable.join("made").exists(),
            "the write reached the host through a read-only grant"
        );
    }

    /// Every capability set is empty, in any user namespace the crate makes,
    /// and the bounding set with them, so nothing the workload runs gets one
    /// back.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_workload_in_a_user_namespace_holds_no_capabilities() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::ProcessIsolation) {
            eprintln!(
                "skipping: {}",
                sandbox
                    .controls()
                    .reason(Control::ProcessIsolation)
                    .unwrap_or("process isolation unavailable")
            );
            return;
        }
        // Process isolation is what gives it a /proc of its own to read.
        let spec = SandboxSpec {
            isolate_processes: true,
            network: NetworkPolicy::Host,
            wall_clock: Some(Duration::from_secs(20)),
            ..SandboxSpec::default()
        };
        let said = confined_shell(
            &sandbox,
            "while read name value; do case $name in Cap*) echo $name $value;; esac; done \
             < /proc/self/status",
            &spec,
        );
        let sets: Vec<&str> = said.lines().collect();
        assert_eq!(sets.len(), 5, "{said}");
        for set in sets {
            assert!(set.ends_with(" 0000000000000000"), "{said}");
        }
    }

    /// A denied path is closed on the host's own filesystem, with nothing
    /// else taken away: the directory cannot be entered, the file reads as
    /// empty, a write to it goes nowhere, and what is beside them is as it
    /// was.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_denied_path_is_closed_on_the_hosts_filesystem() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::PathDenial) {
            eprintln!(
                "skipping: {}",
                sandbox
                    .controls()
                    .reason(Control::PathDenial)
                    .unwrap_or("path denial unavailable")
            );
            return;
        }

        let scratch = ScratchRoot::new("deny-host");
        let secrets = scratch.base.join("secrets");
        std::fs::create_dir_all(&secrets).expect("a directory to deny");
        std::fs::write(secrets.join("key"), b"private\n").expect("a file under it");
        let token = scratch.base.join("token");
        std::fs::write(&token, b"private\n").expect("a file to deny");

        let spec = SandboxSpec {
            grants: crate::PathGrants {
                denied: vec![secrets.clone(), token.clone()],
                ..crate::PathGrants::default()
            },
            network: NetworkPolicy::Host,
            wall_clock: Some(Duration::from_secs(20)),
            ..SandboxSpec::default()
        };
        let script = format!(
            "if cat '{secrets}/key'; then echo READ; else echo CLOSED; fi; \
             if ls '{secrets}'; then echo LISTED; else echo CLOSED; fi; \
             echo \"[$(cat '{token}')]\"; \
             echo overwritten > '{token}'; \
             cat '{outside}'",
            secrets = secrets.display(),
            token = token.display(),
            outside = scratch.outside().display(),
        );
        assert_eq!(
            confined_shell(&sandbox, &script, &spec),
            "CLOSED\nCLOSED\n[]\nhost-only",
            "the denied directory and file should be closed and their neighbour open"
        );
        assert_eq!(
            std::fs::read_to_string(&token).expect("the host's file"),
            "private\n",
            "a write to a denied file reached the host"
        );
        assert_eq!(
            std::fs::read_to_string(secrets.join("key")).expect("the host's file"),
            "private\n"
        );
    }

    /// A denied path under a grant is closed inside a workload confined to
    /// its grants, and the rest of the grant is not.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_denied_path_is_carved_out_of_a_grant() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::PathDenial) {
            eprintln!(
                "skipping: {}",
                sandbox
                    .controls()
                    .reason(Control::PathDenial)
                    .unwrap_or("path denial unavailable")
            );
            return;
        }

        let scratch = ScratchRoot::new("deny-grant");
        let work = scratch.root();
        std::fs::create_dir_all(work.join("private")).expect("a directory to deny");
        std::fs::write(work.join("private/key"), b"private\n").expect("a file under it");
        std::fs::write(work.join("notes"), b"open\n").expect("a file beside it");
        let mut read_only: Vec<std::path::PathBuf> = ["/bin", "/usr", "/lib", "/lib64", "/sbin"]
            .iter()
            .map(std::path::PathBuf::from)
            .filter(|path| path.exists())
            .collect();
        read_only.sort();

        let spec = SandboxSpec {
            grants: crate::PathGrants {
                read_only,
                read_write: vec![work.clone()],
                // The second is not under any grant, so is closed already and
                // must not stop the run.
                denied: vec![work.join("private"), scratch.outside()],
            },
            confine_paths: true,
            network: NetworkPolicy::Host,
            wall_clock: Some(Duration::from_secs(20)),
            ..SandboxSpec::default()
        };
        let script = format!(
            "cat '{work}/notes'; \
             if cat '{work}/private/key'; then echo READ; else echo CLOSED; fi; \
             if echo x > '{work}/private/made'; then echo WROTE; else echo CLOSED; fi; \
             if echo y > '{work}/made'; then echo WROTE; else echo CLOSED; fi",
            work = work.display(),
        );
        assert_eq!(
            confined_shell(&sandbox, &script, &spec),
            "open\nCLOSED\nCLOSED\nWROTE"
        );
        assert!(!work.join("private/made").exists());
        assert!(work.join("made").exists());
    }

    /// A read-write grant inside a root of the caller's choosing is mounted
    /// there writable, at the path it has on the host.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_write_grant_is_writable_inside_an_isolated_root() {
        let sandbox = ProcessSandbox::new();
        if let Some(why) = filesystem_isolation_unavailable(&sandbox) {
            eprintln!("skipping: {why}");
            return;
        }

        let scratch = ScratchRoot::new("rw-grant");
        let shared = scratch.base.join("shared");
        std::fs::create_dir_all(shared.join("private")).expect("a directory to share");
        std::fs::write(
            shared.join("private/key"),
            b"private
",
        )
        .expect("a file to deny");
        // A denied path under it is closed here as anywhere else.
        let spec = SandboxSpec {
            grants: crate::PathGrants {
                read_only: Vec::new(),
                read_write: vec![shared.clone()],
                denied: vec![shared.join("private")],
            },
            ..scratch.spec()
        };
        let script = format!(
            "if echo z > '{0}/made'; then echo WROTE; else echo REFUSED; fi; if cat '{0}/private/key'; then echo READ; else echo CLOSED; fi",
            shared.display()
        );
        assert_eq!(
            confined_shell(&sandbox, &script, &spec),
            "WROTE
CLOSED"
        );
        assert_eq!(
            std::fs::read_to_string(shared.join("made")).expect("the file it made"),
            "z\n"
        );
    }

    /// Confined to its grants with no root of the caller's making: what was
    /// granted is there, read-only or writable as it was granted, and nothing
    /// else of the host is.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_workload_confined_to_its_grants_reaches_them_and_nothing_else() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::PathConfinement) {
            eprintln!(
                "skipping: {}",
                sandbox
                    .controls()
                    .reason(Control::PathConfinement)
                    .unwrap_or("path confinement unavailable")
            );
            return;
        }

        // The scratch root is not used as a root here: it is a directory to
        // grant, beside a file that is not granted.
        let scratch = ScratchRoot::new("confine");
        let writable = scratch.root();
        let mut read_only: Vec<std::path::PathBuf> = ["/bin", "/usr", "/lib", "/lib64", "/sbin"]
            .iter()
            .map(std::path::PathBuf::from)
            .filter(|path| path.exists())
            .collect();
        let readable = scratch.base.join("readable");
        std::fs::create_dir_all(&readable).expect("a directory to read");
        std::fs::write(readable.join("note"), b"granted\n").expect("a file to read");
        read_only.push(readable.clone());
        assert!(
            std::path::Path::new("/etc/passwd").exists(),
            "the file has to exist on the host, or its absence inside proves nothing"
        );

        let spec = SandboxSpec {
            grants: crate::PathGrants {
                read_only,
                read_write: vec![writable.clone()],
                denied: Vec::new(),
            },
            confine_paths: true,
            network: NetworkPolicy::Host,
            wall_clock: Some(Duration::from_secs(20)),
            ..SandboxSpec::default()
        };
        assert_eq!(
            spec.required(),
            vec![Control::WallClock, Control::PathConfinement]
        );

        let script = format!(
            "if [ -e /etc/passwd ]; then echo VISIBLE; else echo HIDDEN; fi; \
             if [ -e '{outside}' ]; then echo VISIBLE; else echo HIDDEN; fi; \
             cat '{readable}/note'; \
             if echo x > '{readable}/made'; then echo WROTE; else echo REFUSED; fi; \
             if echo y > '{writable}/made'; then echo WROTE; else echo REFUSED; fi",
            outside = scratch.outside().display(),
            readable = readable.display(),
            writable = writable.display(),
        );
        assert_eq!(
            confined_shell(&sandbox, &script, &spec),
            "HIDDEN\nHIDDEN\ngranted\nREFUSED\nWROTE",
            "ungranted paths should be absent, and each grant what it was granted as"
        );
        assert!(
            !readable.join("made").exists(),
            "a read-only grant was written"
        );
        assert_eq!(
            std::fs::read_to_string(writable.join("made")).expect("the file it made"),
            "y\n",
            "a file made in a read-write grant should be on the host"
        );

        // Without the flag the same grants open and close nothing: the host's
        // filesystem is the workload's.
        let open = SandboxSpec {
            confine_paths: false,
            ..spec
        };
        assert_eq!(
            confined_shell(
                &sandbox,
                "if [ -e /etc/passwd ]; then echo VISIBLE; else echo HIDDEN; fi",
                &open
            ),
            "VISIBLE"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_only_mount_refuses_writes_while_the_root_itself_accepts_them() {
        // A bind mount is created read-write whatever flags the first mount
        // call carried; making it read-only is a second call that can fail. If
        // its failure were ignored the workload would get a writable /usr while
        // `FilesystemPolicy::read_only` said otherwise. The writable half is
        // here so a workload that simply could not write anything — a wrong
        // uid, say — cannot pass this by failing twice.
        let sandbox = ProcessSandbox::new();
        if let Some(why) = filesystem_isolation_unavailable(&sandbox) {
            eprintln!("skipping: {why}");
            return;
        }

        let scratch = ScratchRoot::new("readonly");
        // No `2>/dev/null` on these redirects. An isolated root has no /dev
        // unless the caller mounts one, so suppressing stderr that way makes
        // *both* writes fail on the redirect and the test passes for a reason
        // that has nothing to do with the mount — which is what it did.
        let script = "if echo x > /usr/hv2-write-probe; then echo WROTE; else echo REFUSED; fi; \
                      if echo y > /writable-probe; then echo WROTE; else echo REFUSED; fi";

        assert_eq!(
            confined_shell(&sandbox, script, &scratch.spec()),
            "REFUSED\nWROTE",
            "a read-only bind should refuse the write and the root itself should not"
        );
        assert!(
            !std::path::Path::new("/usr/hv2-write-probe").exists(),
            "the write escaped into the host's /usr"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_root_and_a_new_pid_namespace_hold_at_the_same_time() {
        // The ordering is load-bearing and only this combination exercises it:
        // /proc has to be mounted after the pivot or it lands in the root that
        // is thrown away, and the pivot has to come after the id maps are
        // written or /proc/self/uid_map has no name any more. Each control
        // tested alone passes with the order wrong.
        let sandbox = ProcessSandbox::new();
        if let Some(why) = filesystem_isolation_unavailable(&sandbox) {
            eprintln!("skipping: {why}");
            return;
        }
        if !sandbox.controls().enforces(Control::ProcessIsolation) {
            eprintln!("skipping: this host cannot isolate processes");
            return;
        }

        let scratch = ScratchRoot::new("both");
        std::fs::write(scratch.root().join("inside-marker"), b"sandbox\n").expect("a file inside");
        let mut spec = scratch.spec();
        spec.isolate_processes = true;

        assert_eq!(
            confined_shell(&sandbox, "echo $$; cat /inside-marker", &spec),
            "1\nsandbox",
            "the workload should be PID 1 and in the root it was given, at the same time"
        );

        // A /proc mounted before the pivot would have been discarded with the
        // old root, and the shell would report the host's process table or
        // nothing at all.
        let visible: usize = confined_shell(&sandbox, "ls /proc | grep -c '^[0-9]'", &spec)
            .parse()
            .expect("a count");
        assert!(
            (1..=5).contains(&visible),
            "the workload sees {visible} processes through a /proc inside its own root"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_working_directory_is_resolved_inside_the_new_root() {
        // `std` applies `Command::current_dir` before the `pre_exec` closure
        // runs, so a working directory left to it would be resolved against the
        // host and then thrown away by the pivot — the workload would start
        // somewhere it did not ask for and nothing would say so.
        let sandbox = ProcessSandbox::new();
        if let Some(why) = filesystem_isolation_unavailable(&sandbox) {
            eprintln!("skipping: {why}");
            return;
        }

        let scratch = ScratchRoot::new("workdir");
        std::fs::create_dir_all(scratch.root().join("work")).expect("a directory inside the root");
        let command = SandboxCommand::new("/bin/sh")
            .args(["-c", "pwd"])
            .working_dir("/work");
        let output = sandbox.run(&command, &scratch.spec()).expect("run");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "/work",
            "got: {output:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_isolated_root_that_does_not_exist_is_refused_before_anything_runs() {
        // The failure has to land in the parent, where it is a refusal. A root
        // checked only in the child would surface as an opaque spawn failure
        // after the workload had already been committed to.
        let sandbox = ProcessSandbox::new();
        if let Some(why) = filesystem_isolation_unavailable(&sandbox) {
            eprintln!("skipping: {why}");
            return;
        }

        let spec = SandboxSpec {
            filesystem: crate::FilesystemPolicy::Isolated {
                root: std::path::PathBuf::from("/no/such/sandbox/root"),
                read_only: Vec::new(),
            },
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };
        let err = sandbox
            .run(&SandboxCommand::new("/bin/echo"), &spec)
            .expect_err("a root that is not there cannot be pivoted into");
        assert!(matches!(err, SandboxError::InvalidSpec(_)), "got: {err}");
    }

    #[test]
    fn a_host_that_cannot_isolate_the_filesystem_refuses_to_pretend_it_did() {
        // Runs everywhere, including the platforms where this control is never
        // available: asking for a root on a backend that cannot give one is a
        // refusal naming the control, not a workload quietly seeing the host.
        let sandbox = ProcessSandbox::with_controls(Controls::none());
        let spec = SandboxSpec {
            filesystem: crate::FilesystemPolicy::Isolated {
                root: std::env::temp_dir(),
                read_only: Vec::new(),
            },
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };

        let err = sandbox
            .run(&SandboxCommand::new("/bin/echo"), &spec)
            .expect_err("a backend enforcing nothing must refuse");
        assert!(
            err.to_string().contains("filesystem isolation"),
            "got: {err}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn best_effort_does_not_attempt_a_control_the_probe_rejected() {
        // Found by running on a real kernel: `untrusted` asks for a memory
        // ceiling, this host has no writable cgroup, and the backend tried to
        // create one anyway — so best-effort failed rather than running with
        // what was available. The backend must be handed only what the probe
        // said it enforces.
        let sandbox = ProcessSandbox::new();
        let mut spec = SandboxSpec::untrusted(64 * 1024 * 1024, Duration::from_secs(10));
        spec.best_effort = true;

        let command = SandboxCommand::new("/bin/echo").args(["ok"]);
        let output = sandbox.run(&command, &spec).expect("best effort must run");
        assert!(output.succeeded(), "got: {output:?}");

        for control in &output.unenforced {
            assert!(
                !sandbox.controls().enforces(*control),
                "{control} was reported unenforced but the host does enforce it"
            );
        }
    }

    /// A deadline that kills the workload has to kill what the workload
    /// started, or an agent platform accumulates orphans.
    ///
    /// The existing deadline test runs a single `sleep` and checks that it
    /// dies. That says nothing about a workload with children, which is the
    /// case that leaks: the shell is killed, the process it forked is
    /// reparented to init, and nothing is left holding a reference to it. Ten
    /// thousand agent runs later the host has ten thousand strays.
    ///
    /// Marked with a distinctive argument so the check can find exactly the
    /// process this test started and nothing else on the machine.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_deadline_kill_takes_the_workload_s_children_with_it() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::WallClock) {
            eprintln!("skipping: this host does not enforce a wall-clock deadline");
            return;
        }

        // The marker is the *duration*, not an extra argument: `sleep` treats
        // anything after the interval as another interval and exits, so a
        // workload tagged that way dies instantly and the deadline never
        // fires. An implausible number of seconds, derived from this process
        // so two test runs cannot collide, is both unique and something sleep
        // will accept.
        let marker = 30_000 + (std::process::id() % 10_000);
        // A shell that forks a child and then waits. The deadline fires while
        // both are alive.
        let script = format!("/bin/sleep {marker} & /bin/sleep {marker}");
        let command = SandboxCommand::new("/bin/sh").args(["-c", &script]);
        let spec = SandboxSpec {
            wall_clock: Some(Duration::from_millis(300)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };

        let out = sandbox.run(&command, &spec).expect("run");
        assert_eq!(
            out.killed_by,
            Some(Control::WallClock),
            "the workload should have been killed by its deadline: {out:?}"
        );

        // Give the kernel a moment to reap, then look for anything left.
        std::thread::sleep(Duration::from_millis(400));
        let survivors = std::process::Command::new("/bin/ps")
            .args(["-eo", "args"])
            .output()
            .expect("ps");
        let listing = String::from_utf8_lossy(&survivors.stdout);
        // The whole command line, not the digits anywhere in one: another
        // process on the machine can carry the same digits in its name.
        let ours = format!("/bin/sleep {marker}");
        let strays: Vec<&str> = listing.lines().filter(|l| l.trim() == ours).collect();
        assert!(
            strays.is_empty(),
            "the deadline killed the workload and left {} of its processes \
             behind: {strays:?}",
            strays.len()
        );
    }

    #[test]
    fn a_workload_that_overruns_its_deadline_is_killed_and_says_so() {
        let sandbox = ProcessSandbox::new();
        if !sandbox.controls().enforces(Control::WallClock) {
            eprintln!("skipping: this host does not enforce a wall-clock deadline");
            return;
        }

        // The environment is empty by design, so anything the workload needs
        // to find its own tools has to be handed to it — which is the point,
        // and is why this reads as more setup than a plain spawn would.
        #[cfg(windows)]
        let command = SandboxCommand::new("cmd.exe")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .env("SystemRoot", "C:\\Windows")
            .env("PATH", "C:\\Windows\\System32");
        #[cfg(not(windows))]
        let command = SandboxCommand::new("/bin/sleep").args(["30"]);

        let spec = SandboxSpec {
            wall_clock: Some(Duration::from_millis(300)),
            network: NetworkPolicy::Host,
            ..SandboxSpec::default()
        };

        let start = std::time::Instant::now();
        let output = sandbox.run(&command, &spec).expect("run");

        assert!(
            start.elapsed() >= Duration::from_millis(250),
            "the workload exited on its own, so this proves nothing about the deadline: {output:?}"
        );
        assert_eq!(
            output.killed_by,
            Some(Control::WallClock),
            "a killed workload has to say it was killed, or its empty output reads as success"
        );
        assert!(!output.succeeded());
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the deadline did not actually bind"
        );
    }
}
