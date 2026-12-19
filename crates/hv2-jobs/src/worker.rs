//! A worker: claims jobs from a [`Store`] and runs them under
//! [`hv2_sandbox::ProcessSandbox`], one per slot.
//!
//! While a job runs, a watcher beside it renews the worker's lease and
//! watches for a cancel. A cancel with a [`GracefulStop`](crate::GracefulStop) creates the stop
//! file first and gives the program its grace period; then, or without one,
//! the whole process tree is killed. A worker that finds its lease taken --
//! it was too slow, and the job was requeued -- kills its run at once, so a
//! job never runs twice at the same time.
//!
//! # Shields
//!
//! A worker given a shield directory ([`WorkerShields`]) runs every job with
//! the trappable system calls trapped, and each trapped call asks the shields
//! in force at that moment, for a sandbox named by the job's id. It does not
//! write the shields: it follows the registry the directory's writer (`hm
//! jobs serve --shield-dir`) keeps, checking it again on every read and
//! refusing one that rolls the log back, and it writes what it matched to
//! `hits/<worker>.json` there for the writer to report. Trapping needs Linux
//! (seccomp user-notify); elsewhere a job lists the control as not enforced,
//! or with `strict` does not start.
//!
//! A shield's hook rules (BPF LSM) need more: a worker that runs as root and
//! runs its jobs as another user ([`WorkerConfig::run_as`], `hm jobs worker
//! --run-as USER`), on a kernel with BPF LSM. That worker holds the hook
//! engine and puts the rules on each job's own cgroup before the job starts
//! (see the `hooks` module). Any other worker runs a job that a shield with
//! hook rules covers with "hook shield" listed as not enforced, or, with
//! `strict`, does not start it.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hv2_sandbox::{
    CgroupWatch, CgroupWatcher, Control, FilesystemPolicy, NetworkPolicy, OutputStream,
    ProcessSandbox, RunAs, RunIo, Sandbox, SandboxCommand, SandboxError, SandboxSpec,
    SyscallShield,
};
use hv2_shield::dir::Follower;
use hv2_shield::Live;

use crate::hooks::JobHooks;
use crate::{now_ms, parse_size, JobSpec, JobState, Phase, Store, HEARTBEAT};

/// How a worker runs.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// How this worker names itself in job states.
    pub name: String,
    /// Labels it offers; it takes jobs whose labels are all among them.
    pub labels: Vec<String>,
    /// Jobs it runs at once.
    pub concurrency: usize,
    /// How long it waits between looks at an empty queue.
    pub poll: Duration,
    /// The shields it enforces on its jobs, if any.
    pub shields: Option<Arc<WorkerShields>>,
    /// The user its jobs run as, for a worker that runs as root. See
    /// [`hv2_sandbox::RunAs`]; [`user_named`] makes one.
    pub run_as: Option<RunAs>,
}

/// What a job lists as not enforced when a shield with hook rules covers it
/// and its worker holds no hook engine.
pub const HOOKS_UNENFORCED: &str = "hook shield: its worker cannot put BPF LSM rules on a job \
     (that needs a root worker with --run-as, on a kernel with BPF LSM)";

/// The user `name` names, as a job's [`RunAs`]: its uid and primary group,
/// and no supplementary group. `name` is a user name, or `UID:GID`. Root is
/// refused: a job run as root is not confined.
///
/// # Errors
///
/// If there is no such user, it is root, or this is not Linux.
pub fn user_named(name: &str) -> Result<RunAs, String> {
    let (uid, gid) = match name.split_once(':') {
        Some((uid, gid)) => (
            uid.parse::<u32>()
                .map_err(|_| format!("{name}: not UID:GID"))?,
            gid.parse::<u32>()
                .map_err(|_| format!("{name}: not UID:GID"))?,
        ),
        None => lookup_user(name)?,
    };
    if uid == 0 || gid == 0 {
        return Err(format!(
            "{name} is root, or in root's group: a job run so is not confined"
        ));
    }
    Ok(RunAs {
        uid,
        gid,
        groups: vec![gid],
    })
}

#[cfg(target_os = "linux")]
fn lookup_user(name: &str) -> Result<(u32, u32), String> {
    let c_name = std::ffi::CString::new(name).map_err(|_| format!("{name:?}: not a user name"))?;
    let mut buf = vec![0u8; 16 * 1024];
    // SAFETY: an all-zero passwd is a valid value of the plain C struct.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is to a live value of its type, and `buf` is
    // `buf.len()` bytes the call may write the strings to.
    let rc = unsafe {
        libc::getpwnam_r(
            c_name.as_ptr(),
            &mut entry,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut found,
        )
    };
    if rc != 0 {
        return Err(format!(
            "looking up user {name}: {}",
            std::io::Error::from_raw_os_error(rc)
        ));
    }
    if found.is_null() {
        return Err(format!("no user {name}"));
    }
    Ok((entry.pw_uid, entry.pw_gid))
}

#[cfg(not(target_os = "linux"))]
fn lookup_user(name: &str) -> Result<(u32, u32), String> {
    Err(format!("{name}: a job runs as another user only on Linux"))
}

/// How often a worker reads its shield directory again, and writes its hits.
pub const SHIELD_REFRESH: Duration = Duration::from_secs(2);

/// The shields a worker enforces: followed from a directory another process
/// writes. See the module's "Shields".
pub struct WorkerShields {
    follower: Mutex<Follower>,
    live: Arc<Live>,
    /// What its hits file is named by.
    name: String,
    /// The hook engine, for a worker that holds one.
    hooks: Option<Mutex<JobHooks>>,
}

impl std::fmt::Debug for WorkerShields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerShields")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl WorkerShields {
    /// Follow the shields in `dir`, as the worker `name`.
    ///
    /// # Errors
    ///
    /// If what is in `dir` does not check out: a worker that started with no
    /// shields because the registry was bad would enforce nothing.
    pub fn open(dir: impl Into<PathBuf>, name: impl Into<String>) -> Result<Self, String> {
        let follower = Follower::new(
            dir,
            hv2_shield::registry::Policy::default(),
            hv2_shield::now_secs(),
        )?;
        Ok(Self {
            live: follower.live(),
            follower: Mutex::new(follower),
            name: name.into(),
            hooks: None,
        })
    }

    /// Hold a hook engine, and put the shields' hook rules on every job's
    /// cgroup. For a worker that runs as root and runs its jobs as another
    /// user: see the module's "Shields".
    ///
    /// # Errors
    ///
    /// If `run_as` is `None` (a job run as root could undo the rules), if
    /// the engine cannot be made here (not Linux, not root, no BPF LSM), or if
    /// this host cannot give a job a cgroup of its own.
    pub fn hold_hooks(&mut self, run_as: Option<&RunAs>) -> Result<(), String> {
        if run_as.is_none() {
            return Err(
                "hook rules need the jobs run as another user (--run-as): a job run as root \
                 could undo them"
                    .into(),
            );
        }
        let controls = ProcessSandbox::new().controls();
        if !controls.enforces(Control::Memory) && !controls.enforces(Control::ProcessCount) {
            return Err(
                "hook rules are put on a job's own cgroup, and this host cannot make one".into(),
            );
        }
        self.hooks = Some(Mutex::new(JobHooks::new()?));
        Ok(())
    }

    /// Whether this worker puts hook rules on its jobs.
    pub fn holds_hooks(&self) -> bool {
        self.hooks.is_some()
    }

    /// Whether a shield in force for job `id` has hook rules.
    fn hooks_cover(&self, id: &str) -> bool {
        let registry = self.live.registry();
        let now = hv2_shield::now_secs();
        let covered = registry
            .in_force(id, now)
            .any(|(entry, _)| !entry.spec().hooks.is_empty());
        covered
    }

    /// What the worker adds to job `id`'s sandbox, as `run_as`.
    fn controls_for(self: &Arc<Self>, id: &str, run_as: Option<&RunAs>) -> JobControls {
        let mut controls = JobControls {
            syscall_shield: Some(self.shield_for(id)),
            run_as: run_as.cloned(),
            ..JobControls::default()
        };
        if self.hooks.is_some() {
            controls.cgroup_watch = Some(CgroupWatcher(Arc::new(JobWatch {
                shields: Arc::clone(self),
                job: id.to_string(),
            })));
        } else if self.hooks_cover(id) {
            controls.unenforced.push(HOOKS_UNENFORCED.to_string());
        }
        controls
    }

    /// Put the hook rules in force now on the running jobs, and record what
    /// the kernel counted.
    fn refresh_hooks(&self) {
        if let Some(hooks) = &self.hooks {
            let now = hv2_shield::now_secs();
            let mut hooks = hooks.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = hooks.apply(&self.live, now) {
                tracing::error!("{}: hook shields: {e}", self.name);
            }
            hooks.collect(&self.live, now);
        }
    }

    /// The shields in force.
    pub fn live(&self) -> Arc<Live> {
        Arc::clone(&self.live)
    }

    /// The control that traps job `id`'s calls and asks these shields.
    pub fn shield_for(&self, id: &str) -> SyscallShield {
        hv2_shield::live::SandboxGate::shield(self.live(), id)
    }

    /// Read the directory again. A refusal keeps what was in force, and is
    /// logged when it differs from the last one.
    fn refresh(&self, last_error: &mut Option<String>) {
        let mut follower = self.follower.lock().unwrap_or_else(|e| e.into_inner());
        match follower.refresh(hv2_shield::now_secs()) {
            Ok(changed) => {
                if changed {
                    tracing::info!("{}: shields read again", self.name);
                }
                *last_error = None;
            }
            Err(e) => {
                if last_error.as_deref() != Some(e.as_str()) {
                    tracing::error!("{}: shields: {e}", self.name);
                }
                *last_error = Some(e);
            }
        }
    }

    /// Write the hits, if there are new ones since `written`.
    fn report(&self, written: &mut Option<u64>) {
        let hits = self.live.hits();
        let seen = hits.recorded.saturating_add(hits.lost);
        if *written == Some(seen) {
            return;
        }
        let dir = self
            .follower
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dir()
            .to_path_buf();
        match hv2_shield::dir::write_hits(&dir, &self.name, &hits) {
            Ok(()) => *written = Some(seen),
            Err(e) => tracing::warn!("{}: writing shield hits: {e}", self.name),
        }
    }

    /// Follow and report until `stop`, then report once more.
    fn keep(&self, stop: &AtomicBool) {
        let mut last_error = None;
        let mut written = None;
        let mut since = Instant::now();
        while !stop.load(Ordering::SeqCst) {
            if since.elapsed() >= SHIELD_REFRESH {
                self.refresh(&mut last_error);
                self.refresh_hooks();
                self.report(&mut written);
                since = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.report(&mut written);
    }
}

impl WorkerConfig {
    /// A worker named after this host and process.
    pub fn named_for_this_process(labels: Vec<String>, concurrency: usize) -> Self {
        let host = std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .unwrap_or_else(|_| "host".into());
        Self {
            name: format!("{host}-{}", std::process::id()),
            labels,
            concurrency: concurrency.max(1),
            poll: Duration::from_secs(1),
            shields: None,
            run_as: None,
        }
    }
}

/// A job's cgroup, told to the worker's hook engine.
struct JobWatch {
    shields: Arc<WorkerShields>,
    job: String,
}

impl CgroupWatch for JobWatch {
    fn entered(&self, cgroup_id: u64) -> Result<(), String> {
        let Some(hooks) = &self.shields.hooks else {
            return Ok(());
        };
        hooks.lock().unwrap_or_else(|e| e.into_inner()).enter(
            &self.shields.live,
            &self.job,
            cgroup_id,
            hv2_shield::now_secs(),
        )
    }

    fn left(&self, _cgroup_id: u64) {
        if let Some(hooks) = &self.shields.hooks {
            hooks.lock().unwrap_or_else(|e| e.into_inner()).leave(
                &self.shields.live,
                &self.job,
                hv2_shield::now_secs(),
            );
        }
    }
}

/// What a worker adds to a job's own sandbox settings.
#[derive(Debug, Default)]
pub struct JobControls {
    /// Its trappable calls, trapped and asked of the shields.
    pub syscall_shield: Option<SyscallShield>,
    /// The user it runs as.
    pub run_as: Option<RunAs>,
    /// Told of the job's cgroup.
    pub cgroup_watch: Option<CgroupWatcher>,
    /// Controls the worker cannot give it, listed with what the sandbox
    /// could not; with `strict` the job does not start.
    pub unenforced: Vec<String>,
}

/// Run until `stop` is set, then finish the jobs in hand and return.
pub fn run(store: &Store, config: &WorkerConfig, stop: &AtomicBool) {
    std::thread::scope(|scope| {
        if let Some(shields) = &config.shields {
            scope.spawn(move || shields.keep(stop));
        }
        for slot in 0..config.concurrency {
            let name = if config.concurrency == 1 {
                config.name.clone()
            } else {
                format!("{}/{slot}", config.name)
            };
            scope.spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match store.claim(&name, &config.labels) {
                        Ok(Some(claim)) => {
                            tracing::info!("{name}: running job {}", claim.id);
                            let controls = match &config.shields {
                                Some(s) => s.controls_for(&claim.id, config.run_as.as_ref()),
                                None => JobControls {
                                    run_as: config.run_as.clone(),
                                    ..JobControls::default()
                                },
                            };
                            let state = run_job_controlled(
                                store,
                                &claim.id,
                                &claim.spec,
                                &claim.token,
                                controls,
                            );
                            tracing::info!("{name}: job {} {}", claim.id, state.state.as_str());
                        }
                        Ok(None) => std::thread::sleep(config.poll),
                        Err(e) => {
                            tracing::warn!("{name}: {e}");
                            std::thread::sleep(config.poll);
                        }
                    }
                }
            });
        }
    });
}

/// The sandbox spec a job's settings ask for.
pub fn sandbox_spec(spec: &JobSpec) -> std::result::Result<SandboxSpec, String> {
    let s = &spec.sandbox;
    let filesystem = match s.fs.as_deref().unwrap_or("host") {
        "host" => FilesystemPolicy::Host,
        other => FilesystemPolicy::Isolated {
            root: PathBuf::from(other.strip_prefix("isolated:").unwrap_or(other)),
            read_only: s.ro.clone(),
        },
    };
    Ok(SandboxSpec {
        memory_bytes: s.memory.as_deref().map(parse_size).transpose()?,
        max_processes: s.max_processes,
        cpu_time: s.cpu_time_secs.map(Duration::from_secs),
        cpu_millicores: None,
        wall_clock: s.wall_clock_secs.map(Duration::from_secs),
        network: if s.net.as_deref() == Some("host") {
            NetworkPolicy::Host
        } else {
            NetworkPolicy::Denied
        },
        filesystem,
        grants: hv2_sandbox::PathGrants::default(),
        confine_paths: false,
        isolate_processes: s.isolate_processes,
        no_new_privileges: s.no_new_privileges,
        isolate_ui: false,
        best_effort: !s.strict,
        syscall_shield: None,
        denied_syscalls: Vec::new(),
        run_as: None,
        id_range: None,
        cgroup_watch: None,
        gpu: None,
    })
}

/// Run claimed job `id` to its end, and record the end.
pub fn run_job(store: &Store, id: &str, spec: &JobSpec, worker: &str) -> JobState {
    run_job_with(store, id, spec, worker, None)
}

/// [`run_job`], with its trappable calls trapped and asked of `shield`.
pub fn run_job_with(
    store: &Store,
    id: &str,
    spec: &JobSpec,
    worker: &str,
    shield: Option<SyscallShield>,
) -> JobState {
    let controls = JobControls {
        syscall_shield: shield,
        ..JobControls::default()
    };
    run_job_controlled(store, id, spec, worker, controls)
}

/// [`run_job`], with what the worker adds to the job's sandbox.
pub fn run_job_controlled(
    store: &Store,
    id: &str,
    spec: &JobSpec,
    worker: &str,
    controls: JobControls,
) -> JobState {
    let fail = |message: String| {
        store
            .finish(id, |s| {
                s.state = Phase::Failed;
                s.message = Some(message.clone());
            })
            .unwrap_or_else(|_| lost_state(id))
    };
    if spec.sandbox.strict && !controls.unenforced.is_empty() {
        return fail(format!(
            "not enforced here: {} (the spec has sandbox.strict)",
            controls.unenforced.join("; ")
        ));
    }
    let worker_unenforced = controls.unenforced;
    let sandbox_spec = match sandbox_spec(spec) {
        Ok(s) => SandboxSpec {
            syscall_shield: controls.syscall_shield,
            run_as: controls.run_as,
            id_range: None,
            cgroup_watch: controls.cgroup_watch,
            ..s
        },
        Err(e) => return fail(e),
    };
    let (program, args) = match spec.command.split_first() {
        Some(split) => split,
        None => return fail("command is empty".into()),
    };
    let mut command = SandboxCommand::new(program.clone()).args(args.iter().cloned());
    command.env = hv2_sandbox::host_base_env();
    command.env.extend(spec.env.clone());
    command.env.insert("HM_JOB_ID".into(), id.to_string());
    command.working_dir = spec.workdir.clone();

    let open = |stream: &str| {
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(store.log_path(id, stream))
    };
    let (stdout, stderr) = match (open("stdout"), open("stderr")) {
        (Ok(o), Ok(e)) => (Arc::new(Mutex::new(o)), Arc::new(Mutex::new(e))),
        (Err(e), _) | (_, Err(e)) => return fail(format!("opening its logs: {e}")),
    };
    let sink = {
        let (stdout, stderr) = (Arc::clone(&stdout), Arc::clone(&stderr));
        Arc::new(move |stream: OutputStream, bytes: &[u8]| {
            let file: &Mutex<File> = match stream {
                OutputStream::Stdout => &stdout,
                OutputStream::Stderr => &stderr,
            };
            if let Ok(mut f) = file.lock() {
                let _ = f.write_all(bytes);
            }
        })
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let lease_lost = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (store, id, worker) = (store.clone(), id.to_string(), worker.to_string());
        let (cancel, done, lease_lost, cancelled) = (
            Arc::clone(&cancel),
            Arc::clone(&done),
            Arc::clone(&lease_lost),
            Arc::clone(&cancelled),
        );
        let graceful = spec.graceful_stop.clone().map(|g| {
            let file = match &spec.workdir {
                Some(dir) if g.create_file.is_relative() => dir.join(&g.create_file),
                _ => g.create_file.clone(),
            };
            (file, Duration::from_secs(g.grace_secs))
        });
        std::thread::spawn(move || {
            watch(
                &store,
                &id,
                &worker,
                graceful,
                &cancel,
                &done,
                &lease_lost,
                &cancelled,
            );
        })
    };

    let io = RunIo {
        on_output: Some(sink),
        cancel: Some(Arc::clone(&cancel)),
        on_start: None,
    };
    let result = ProcessSandbox::new().run_with(&command, &sandbox_spec, &io);
    done.store(true, Ordering::SeqCst);
    let _ = watcher.join();

    if lease_lost.load(Ordering::SeqCst) {
        // The job is no longer ours; whoever took it records its fate.
        return store.state(id).unwrap_or_else(|_| lost_state(id));
    }
    let was_cancelled = cancelled.load(Ordering::SeqCst) || store.cancel_requested(id);
    let finished = store.finish(id, |s| match &result {
        Ok(output) => {
            s.exit_code = output.exit_code;
            s.signal = output.signal;
            s.killed_by = output.killed_by.map(|c| c.to_string());
            s.unenforced = output.unenforced.iter().map(ToString::to_string).collect();
            s.unenforced.extend(worker_unenforced.iter().cloned());
            s.cancel_requested |= was_cancelled;
            // A graceful stop can end in exit 0; it is still a cancel.
            s.state = if was_cancelled {
                Phase::Cancelled
            } else if output.succeeded() {
                Phase::Succeeded
            } else {
                Phase::Failed
            };
        }
        Err(e) => {
            s.state = if was_cancelled {
                Phase::Cancelled
            } else {
                Phase::Failed
            };
            s.message = Some(match e {
                SandboxError::Unsupported { .. } => format!("{e} (the spec has sandbox.strict)"),
                other => other.to_string(),
            });
        }
    });
    finished.unwrap_or_else(|_| lost_state(id))
}

/// Renew the lease and watch for a cancel, until the run is `done`.
#[allow(clippy::too_many_arguments)]
fn watch(
    store: &Store,
    id: &str,
    worker: &str,
    graceful: Option<(PathBuf, Duration)>,
    cancel: &AtomicBool,
    done: &AtomicBool,
    lease_lost: &AtomicBool,
    cancelled: &AtomicBool,
) {
    let tick = Duration::from_millis(200);
    let mut last_beat = Instant::now();
    let mut stopping_since: Option<Instant> = None;
    while !done.load(Ordering::SeqCst) {
        std::thread::sleep(tick);
        if last_beat.elapsed() >= HEARTBEAT {
            last_beat = Instant::now();
            if store.heartbeat(id, worker).is_err() {
                tracing::warn!("{worker}: lost the lease on {id}; stopping it");
                lease_lost.store(true, Ordering::SeqCst);
                cancel.store(true, Ordering::SeqCst);
                return;
            }
        }
        if stopping_since.is_none() && store.cancel_requested(id) {
            cancelled.store(true, Ordering::SeqCst);
            match &graceful {
                Some((file, _)) => {
                    if let Err(e) = File::create(file) {
                        tracing::warn!("{worker}: creating {}: {e}; killing {id}", file.display());
                        cancel.store(true, Ordering::SeqCst);
                    }
                    stopping_since = Some(Instant::now());
                }
                None => cancel.store(true, Ordering::SeqCst),
            }
        }
        if let (Some(since), Some((_, grace))) = (stopping_since, &graceful) {
            if since.elapsed() >= *grace {
                cancel.store(true, Ordering::SeqCst);
            }
        }
    }
}

fn lost_state(id: &str) -> JobState {
    JobState {
        id: id.to_string(),
        state: Phase::Failed,
        submitted_ms: 0,
        attempts: 0,
        worker: None,
        started_ms: None,
        heartbeat_ms: None,
        finished_ms: Some(now_ms()),
        exit_code: None,
        signal: None,
        killed_by: None,
        unenforced: Vec::new(),
        cancel_requested: false,
        message: Some("its state could not be read".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GracefulStop, SandboxSettings};
    use std::collections::BTreeMap;

    /// Under this variable, [`job_helper`] is the workload.
    const HELPER: &str = "HV2_JOBS_HELPER";

    /// The workload: `print` prints and exits; `fail` exits 3; `env` prints
    /// HM_JOB_ID; `wait STOPFILE` waits for the file, then exits 0;
    /// `unshare` calls `unshare(0)`, which changes nothing, and prints
    /// `errno=<n>`; `sleep` sleeps a minute.
    #[test]
    fn job_helper() {
        let Ok(mode) = std::env::var(HELPER) else {
            return;
        };
        let arg = std::env::var("HV2_JOBS_ARG").unwrap_or_default();
        match mode.as_str() {
            "print" => {
                println!("hello from the job");
                eprintln!("and its stderr");
            }
            "fail" => std::process::exit(3),
            "env" => println!("{}", std::env::var("HM_JOB_ID").unwrap_or_default()),
            #[cfg(target_os = "linux")]
            "unshare" => {
                // SAFETY: unshare(0) takes no pointers and unshares nothing.
                let rc = unsafe { libc::unshare(0) };
                let errno = if rc == 0 {
                    0
                } else {
                    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
                };
                println!("errno={errno}");
            }
            #[cfg(target_os = "linux")]
            "socket" => {
                // SAFETY: socket takes no pointers; a descriptor it returns
                // is closed at once.
                let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
                let errno = if fd >= 0 {
                    // SAFETY: fd was just opened here.
                    unsafe { libc::close(fd) };
                    0
                } else {
                    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
                };
                // SAFETY: getuid cannot fail.
                println!("errno={errno} uid={}", unsafe { libc::getuid() });
            }
            "wait" => {
                for _ in 0..600 {
                    if std::path::Path::new(&arg).exists() {
                        println!("stopping cleanly");
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            _ => std::thread::sleep(Duration::from_secs(60)),
        }
    }

    fn helper_spec(mode: &str, arg: &str) -> JobSpec {
        let exe = std::env::current_exe().unwrap();
        let mut env = BTreeMap::new();
        env.insert(HELPER.to_string(), mode.to_string());
        env.insert("HV2_JOBS_ARG".to_string(), arg.to_string());
        JobSpec {
            not_before_ms: None,
            name: Some(mode.into()),
            command: vec![
                exe.to_string_lossy().into_owned(),
                "--exact".into(),
                "worker::tests::job_helper".into(),
                "--nocapture".into(),
            ],
            workdir: None,
            env,
            sandbox: SandboxSettings {
                net: Some("host".into()),
                ..SandboxSettings::default()
            },
            labels: Vec::new(),
            max_attempts: 1,
            graceful_stop: None,
        }
    }

    fn run_one(store: &Store, spec: &JobSpec) -> JobState {
        store.submit(spec).unwrap();
        let c = store.claim("t", &[]).unwrap().unwrap();
        run_job(store, &c.id, &c.spec, &c.token)
    }

    #[test]
    fn a_job_runs_and_its_output_and_exit_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let st = run_one(&store, &helper_spec("print", ""));
        assert_eq!(
            (st.state, st.exit_code),
            (Phase::Succeeded, Some(0)),
            "{st:?}"
        );
        let out = std::fs::read_to_string(store.log_path(&st.id, "stdout")).unwrap();
        let err = std::fs::read_to_string(store.log_path(&st.id, "stderr")).unwrap();
        assert!(out.contains("hello from the job"), "{out}");
        assert!(err.contains("and its stderr"), "{err}");
    }

    #[test]
    fn a_non_zero_exit_is_a_failure_with_its_code() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let st = run_one(&store, &helper_spec("fail", ""));
        assert_eq!((st.state, st.exit_code), (Phase::Failed, Some(3)), "{st:?}");
    }

    #[test]
    fn the_job_knows_its_own_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let st = run_one(&store, &helper_spec("env", ""));
        let out = std::fs::read_to_string(store.log_path(&st.id, "stdout")).unwrap();
        assert!(
            out.contains(&st.id),
            "HM_JOB_ID was {out:?}, want {}",
            st.id
        );
    }

    #[test]
    fn a_cancel_without_a_graceful_stop_kills_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.submit(&helper_spec("sleep", "")).unwrap();
        let c = store.claim("t", &[]).unwrap().unwrap();
        let (id, spec, token) = (c.id, c.spec, c.token);
        let s2 = store.clone();
        let id2 = id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            s2.cancel(&id2).unwrap();
        });
        let started = Instant::now();
        let st = run_job(&store, &id, &spec, &token);
        assert_eq!(st.state, Phase::Cancelled, "{st:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// AWAKE's contract: the stop file appears, the program exits 0 on its
    /// own, and the job is recorded as cancelled, not succeeded.
    #[test]
    fn a_graceful_stop_creates_the_file_and_ends_as_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        let stop_file = dir.path().join("STOP");
        let mut spec = helper_spec("wait", &stop_file.to_string_lossy());
        spec.graceful_stop = Some(GracefulStop {
            create_file: stop_file.clone(),
            grace_secs: 30,
        });
        store.submit(&spec).unwrap();
        let c = store.claim("t", &[]).unwrap().unwrap();
        let (id, spec, token) = (c.id, c.spec, c.token);
        let s2 = store.clone();
        let id2 = id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            s2.cancel(&id2).unwrap();
        });
        let st = run_job(&store, &id, &spec, &token);
        assert!(stop_file.exists(), "the stop file was never created");
        assert_eq!(
            (st.state, st.exit_code),
            (Phase::Cancelled, Some(0)),
            "{st:?}"
        );
        let out = std::fs::read_to_string(store.log_path(&id, "stdout")).unwrap();
        assert!(
            out.contains("stopping cleanly"),
            "it was killed, not stopped: {out:?}"
        );
    }

    /// A program that ignores the stop file is killed when its grace ends.
    #[test]
    fn a_graceful_stop_that_is_ignored_ends_in_a_kill() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        let mut spec = helper_spec("sleep", "");
        spec.graceful_stop = Some(GracefulStop {
            create_file: dir.path().join("IGNORED"),
            grace_secs: 1,
        });
        store.submit(&spec).unwrap();
        let c = store.claim("t", &[]).unwrap().unwrap();
        let (id, spec, token) = (c.id, c.spec, c.token);
        let s2 = store.clone();
        let id2 = id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            s2.cancel(&id2).unwrap();
        });
        let started = Instant::now();
        let st = run_job(&store, &id, &spec, &token);
        assert_eq!(st.state, Phase::Cancelled, "{st:?}");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    /// Workers drain a queue between them, each job once.
    #[test]
    fn a_worker_pool_runs_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let ids: Vec<String> = (0..4)
            .map(|_| store.submit(&helper_spec("print", "")).unwrap())
            .collect();
        let stop = AtomicBool::new(false);
        let config = WorkerConfig {
            name: "pool".into(),
            labels: Vec::new(),
            concurrency: 2,
            poll: Duration::from_millis(50),
            shields: None,
            run_as: None,
        };
        std::thread::scope(|s| {
            s.spawn(|| run(&store, &config, &stop));
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline
                && !ids
                    .iter()
                    .all(|id| store.state(id).unwrap().state.is_final())
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            stop.store(true, Ordering::SeqCst);
        });
        for id in &ids {
            let st = store.state(id).unwrap();
            assert_eq!((st.state, st.attempts), (Phase::Succeeded, 1), "{st:?}");
        }
    }

    /// A shield directory with one shield on `unshare`, signed by a key
    /// in its keyring, as `hm jobs serve` would keep it: loaded, and
    /// enforced if `enforce`.
    #[cfg(target_os = "linux")]
    fn shield_dir(dir: &std::path::Path, enforce: bool) -> String {
        let spec = r#"{"name":"no-unshare","syscalls":[{"syscall":"unshare","action":{"kind":"errno","errno":13}}],"expiresAt":4102444800}"#;
        shield_dir_with(dir, spec, enforce)
    }

    /// A shield directory holding the one shield `spec`, monitored or
    /// enforced; returns its digest.
    #[cfg(target_os = "linux")]
    fn shield_dir_with(dir: &std::path::Path, spec: &str, enforce: bool) -> String {
        use hv2_shield::registry::{Policy, Registry};
        use hv2_shield::{KeyringFile, Mode, SignedShield, SigningKey};
        let operator = SigningKey::generate().unwrap();
        let file = KeyringFile {
            keys: vec![hv2_shield::sign::KeyringEntry {
                public_key: operator.public_key().to_hex(),
                label: "operator".into(),
            }],
            ..Default::default()
        };
        hv2_shield::dir::make_private(dir).unwrap();
        hv2_shield::dir::write_private(
            &dir.join(hv2_shield::dir::KEYRING),
            serde_json::to_string(&file).unwrap().as_bytes(),
        )
        .unwrap();
        let keyring = hv2_shield::dir::read_keyring(dir).unwrap();
        let signed = SignedShield::sign(spec, &operator).unwrap();
        let digest = hv2_shield::to_hex(&signed.digest());
        let now = hv2_shield::now_secs();
        let mut registry = Registry::new(Policy::default());
        registry.load(&signed, &keyring, "op", now).unwrap();
        if enforce {
            registry
                .set_mode(&digest, Mode::Enforce, "op", now)
                .unwrap();
        }
        let text = serde_json::to_string(&registry.save()).unwrap();
        hv2_shield::dir::write_private(&dir.join(hv2_shield::dir::REGISTRY), text.as_bytes())
            .unwrap();
        digest
    }

    /// A job run by a worker following an enforced shield has the call
    /// refused, with the shield's errno, and the worker's hits name the job.
    /// Monitored, the call goes through and is recorded.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_shield_the_worker_follows_refuses_the_jobs_call_and_names_the_job() {
        for enforce in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path().join("store")).unwrap();
            let shields_dir = dir.path().join("shields");
            let digest = shield_dir(&shields_dir, enforce);
            let shields = Arc::new(WorkerShields::open(&shields_dir, "w1").unwrap());
            let spec = helper_spec("unshare", "");
            store.submit(&spec).unwrap();
            let c = store.claim("t", &[]).unwrap().unwrap();
            let st = run_job_with(
                &store,
                &c.id,
                &c.spec,
                &c.token,
                Some(shields.shield_for(&c.id)),
            );
            if st.unenforced.iter().any(|u| u.contains("yscall")) {
                eprintln!(
                    "skipping: this kernel cannot trap calls: {:?}",
                    st.unenforced
                );
                return;
            }
            let out = std::fs::read_to_string(store.log_path(&c.id, "stdout")).unwrap();
            let want = if enforce { "errno=13" } else { "errno=0" };
            assert!(out.contains(want), "enforce={enforce}: {out:?} {st:?}");

            let mut written = None;
            shields.report(&mut written);
            let (found, unreadable) = hv2_shield::dir::read_hits(&shields_dir);
            assert!(unreadable.is_empty(), "{unreadable:?}");
            let (name, hits) = &found[0];
            assert_eq!(name, "w1");
            let tally = hits.tally[&digest];
            assert_eq!(
                (tally.refused, tally.monitored),
                if enforce { (1, 0) } else { (0, 1) }
            );
            assert!(hits.hits.iter().all(|h| h.sandbox == c.id), "{hits:?}");
        }
    }

    /// A worker that runs as root and runs its jobs as another user puts an
    /// enforced shield's hook rule on the job's own cgroup: the job's call is
    /// refused with the shield's errno, the worker's hits name the job, and
    /// nothing outside the job is touched. A worker that cannot hold the
    /// engine (not root, no BPF LSM) runs a job the shield covers with the
    /// hook shield listed as not enforced, and a strict job not at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_root_worker_puts_hook_rules_on_the_jobs_it_runs_as_another_user() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        let shields_dir = dir.path().join("shields");
        let spec = r#"{"name":"no-sockets","hooks":[{"hook":"socket_create","errno":13}],"expiresAt":4102444800}"#;
        let digest = shield_dir_with(&shields_dir, spec, true);
        let mut shields = WorkerShields::open(&shields_dir, "w3").unwrap();
        let refused = shields.hold_hooks(None).expect_err("no --run-as");
        assert!(refused.contains("--run-as"), "{refused}");

        let nobody = user_named("65534:65534").unwrap();
        let held = shields.hold_hooks(Some(&nobody));
        let shields = Arc::new(shields);
        let mut job = helper_spec("socket", "");
        job.workdir = Some(PathBuf::from("/"));
        store.submit(&job).unwrap();
        let c = store.claim("t", &[]).unwrap().unwrap();

        let Ok(()) = held else {
            // SAFETY: geteuid cannot fail.
            let root = unsafe { libc::geteuid() } == 0;
            assert!(
                !root || hv2_shield_bpf::probe().is_err(),
                "root on a BPF LSM kernel, and still no engine: {held:?}"
            );
            let controls = shields.controls_for(&c.id, None);
            assert_eq!(controls.unenforced, vec![HOOKS_UNENFORCED.to_string()]);
            let st = run_job_controlled(&store, &c.id, &c.spec, &c.token, controls);
            assert!(
                st.unenforced.iter().any(|u| u == HOOKS_UNENFORCED),
                "{st:?}"
            );

            let mut strict = helper_spec("socket", "");
            strict.sandbox.strict = true;
            store.submit(&strict).unwrap();
            let c = store.claim("t", &[]).unwrap().unwrap();
            let controls = shields.controls_for(&c.id, None);
            let st = run_job_controlled(&store, &c.id, &c.spec, &c.token, controls);
            assert_eq!(st.state, Phase::Failed, "{st:?}");
            assert!(
                st.message.as_deref().unwrap_or("").contains("hook shield"),
                "{st:?}"
            );
            return;
        };
        assert!(shields.holds_hooks());
        let controls = shields.controls_for(&c.id, Some(&nobody));
        assert!(controls.unenforced.is_empty(), "{controls:?}");
        let st = run_job_controlled(&store, &c.id, &c.spec, &c.token, controls);
        let out = std::fs::read_to_string(store.log_path(&c.id, "stdout")).unwrap();
        assert!(out.contains("errno=13 uid=65534"), "{out:?} {st:?}");
        assert_eq!(st.state, Phase::Succeeded, "{st:?}");

        // The worker is not in the job's cgroup, and the rule is gone with it.
        // SAFETY: as in the helper.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        assert!(fd >= 0, "the worker's own socket was refused");
        // SAFETY: fd was just opened here.
        unsafe { libc::close(fd) };

        let mut written = None;
        shields.report(&mut written);
        let (found, unreadable) = hv2_shield::dir::read_hits(&shields_dir);
        assert!(unreadable.is_empty(), "{unreadable:?}");
        let (name, hits) = &found[0];
        assert_eq!(name, "w3");
        assert!(hits.tally[&digest].refused >= 1, "{hits:?}");
        assert!(hits.hits.iter().all(|h| h.sandbox == c.id), "{hits:?}");
        assert!(
            hits.hits.iter().any(|h| h.what == "hook socket_create"),
            "{hits:?}"
        );
    }

    /// Shields saved after the worker opened the directory are in its live
    /// set once it has read the directory again, so the next call any job
    /// makes is asked of them.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_worker_reads_its_shields_again_while_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let shields_dir = dir.path().join("shields");
        hv2_shield::dir::make_private(&shields_dir).unwrap();
        let shields = Arc::new(WorkerShields::open(&shields_dir, "w2").unwrap());
        assert!(shields.live().is_empty());
        shield_dir(&shields_dir, true);
        let mut last_error = None;
        shields.refresh(&mut last_error);
        assert_eq!(last_error, None);
        assert!(!shields.live().is_empty());
    }
}
