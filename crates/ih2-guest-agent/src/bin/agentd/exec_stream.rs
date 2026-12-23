//! One program with its streams on the host's connection: see
//! [`ih2_guest_agent::Operation::ExecStream`].

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use ih2_guest_agent::exec_stream::{Decoder, Frame, MAX_PAYLOAD};
use ih2_guest_agent::{encode, OpResult, Response, PROTOCOL_VERSION};

use super::linux::{dup_cloexec, read_fd, write_all_fd};
use super::shield::Attached;

/// Where cgroups are, when the guest has them.
const CGROUPS: &str = "/sys/fs/cgroup";

/// How long a pipe must stay silent, once the program has ended, to say that
/// all it printed has been read. A program it left behind may hold the pipe
/// open for ever; what the program itself wrote is already in it.
const SETTLE_MS: libc::c_int = 100;

/// How long the host has to hang up after hearing how the program ended.
const GOODBYE: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Mount the guest's cgroups where every Linux system has them. Refused where
/// this agent is not the guest's own root, and without harm.
fn mount_cgroups() {
    // SAFETY: NUL-terminated strings, and no data.
    let mounted = unsafe {
        libc::mount(
            c"cgroup2".as_ptr(),
            c"/sys/fs/cgroup".as_ptr(),
            c"cgroup2".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            std::ptr::null(),
        )
    };
    if mounted != 0 {
        eprintln!(
            "ih2-guest-agentd: mounting {CGROUPS}: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// A cgroup of the program's own, so that whatever it starts can be ended
/// with it, a process that left its process group included.
struct Group(PathBuf);

impl Group {
    /// `None` where the guest has no cgroups to give one.
    fn new() -> Option<(Self, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        static MOUNTED: Once = Once::new();
        let controllers = Path::new(CGROUPS).join("cgroup.controllers");
        // A guest whose init is this project's mounts none by itself.
        MOUNTED.call_once(|| {
            // Only in a VM: in a sandbox of namespaces they would be the
            // host's, and the workload could lift its own limits there.
            let vm = std::env::var_os(ih2_guest_agent::AGENT_UNIX_ENV).is_none_or(|p| p.is_empty());
            if vm && !controllers.exists() {
                mount_cgroups();
            }
        });
        if !controllers.exists() {
            return None;
        }
        let name = format!(
            "ih2-exec-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let group = Self(Path::new(CGROUPS).join(name));
        std::fs::create_dir(&group.0).ok()?;
        let procs = File::options()
            .write(true)
            .open(group.0.join("cgroup.procs"))
            .ok()?;
        Some((group, procs))
    }

    fn kill(&self) {
        let _ = std::fs::write(self.0.join("cgroup.kill"), "1");
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // Refused while something the program left behind is still in it.
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// What the threads of one program share.
struct Shared {
    /// The host's connection, for writing whole frames.
    host: Mutex<File>,
    /// The program, until it has ended: then its number may be another's.
    pid: Mutex<Option<libc::pid_t>>,
    group: Option<Group>,
    ended: AtomicBool,
    hung_up: AtomicBool,
}

impl Shared {
    fn send(&self, frame: &Frame) -> std::io::Result<()> {
        lock(&self.host).write_all(&frame.encode()?)
    }

    fn signal(&self, signal: i32) {
        if let Some(pid) = *lock(&self.pid) {
            // SAFETY: no memory involved; the program is its group's leader
            // and has not been reaped, so the number is still its own.
            unsafe { libc::kill(-pid, signal) };
        }
    }

    /// The host is gone, and nobody is left to want what runs for it.
    fn hang_up(&self) {
        if self.hung_up.swap(true, Ordering::AcqRel) || self.ended.load(Ordering::Acquire) {
            return;
        }
        self.signal(libc::SIGKILL);
        if let Some(group) = &self.group {
            group.kill();
        }
    }
}

/// Wait up to `ms` for any of `events` on `fd`. An error counts as one.
///
/// A wait cut short by a signal is begun again: taken for silence, it would
/// end [`relay`] with the last of the program's output unread.
fn poll(fd: RawFd, events: libc::c_short, ms: libc::c_int) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        // SAFETY: one valid pollfd, for the length given.
        let ready = unsafe { libc::poll(&mut poll, 1, ms) };
        if ready >= 0 {
            return ready > 0;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return true;
        }
    }
}

/// Send what arrives on `pipe`, as `frame` wraps it, until it is closed, or
/// the program has ended and it has gone quiet.
fn relay(mut pipe: impl Read + AsRawFd, shared: &Shared, frame: fn(Vec<u8>) -> Frame) {
    let mut chunk = vec![0u8; MAX_PAYLOAD];
    loop {
        // Asked before the wait: a silence that began while the program ran
        // proves nothing.
        let ended = shared.ended.load(Ordering::Acquire);
        if !poll(pipe.as_raw_fd(), libc::POLLIN, SETTLE_MS) {
            if ended {
                return;
            }
            continue;
        }
        match pipe.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                if shared.send(&frame(chunk[..n].to_vec())).is_err() {
                    return shared.hang_up();
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Carry the host's frames to the program.
fn listen(host: &File, early: &[u8], shared: &Shared, stdin: mpsc::SyncSender<Vec<u8>>) {
    let mut decoder = Decoder::default();
    decoder.push(early);
    let mut stdin = Some(stdin);
    let mut chunk = vec![0u8; MAX_PAYLOAD];
    loop {
        match decoder.next_frame() {
            // The program may have closed its input or ended: not an error.
            Ok(Some(Frame::Stdin(data))) if data.is_empty() => stdin = None,
            Ok(Some(Frame::Stdin(data))) => {
                if stdin.as_ref().is_some_and(|s| s.send(data).is_err()) {
                    stdin = None;
                }
            }
            Ok(Some(Frame::Signal(number))) => shared.signal(number),
            Ok(Some(_)) | Err(_) => return shared.hang_up(),
            Ok(None) => match read_fd(host.as_raw_fd(), &mut chunk) {
                Ok(0) | Err(_) => return shared.hang_up(),
                Ok(n) => decoder.push(&chunk[..n]),
            },
        }
    }
}

/// Start what `prepare` makes, answer the host, and carry the program's
/// streams until it ends or the host hangs up. `prepare` is given the
/// program's cgroup to join, if it has one.
pub fn serve(
    fd: RawFd,
    id: u64,
    program: &str,
    prepare: impl FnOnce(Option<File>) -> Result<(Command, Option<Attached>), String>,
    early: &[u8],
) -> std::io::Result<()> {
    // Threads may outlive this call and the caller's descriptor.
    let duplicate = || {
        let copy = dup_cloexec(fd);
        if copy < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a new descriptor nothing else owns.
        Ok(unsafe { File::from_raw_fd(copy) })
    };
    let answer = |result| {
        let response = Response {
            id,
            version: PROTOCOL_VERSION,
            result,
        };
        write_all_fd(fd, &encode(&response).map_err(std::io::Error::other)?)
    };
    let (group, procs) = Group::new().unzip();
    let spawned = prepare(procs).and_then(|(mut command, shielded)| {
        let child = command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not start {program}: {e}"));
        // As in `start`: not held once the child has exec'd or failed.
        drop(shielded);
        child
    });
    let mut child = match spawned {
        Ok(child) => child,
        Err(message) => return answer(OpResult::Failed { message }),
    };
    let pid = child.id() as libc::pid_t;
    let shared = Arc::new(Shared {
        host: Mutex::new(duplicate()?),
        pid: Mutex::new(Some(pid)),
        group,
        ended: AtomicBool::new(false),
        hung_up: AtomicBool::new(false),
    });
    if let Err(e) = answer(OpResult::Acknowledged) {
        shared.hang_up();
        let _ = child.wait();
        return Err(e);
    }

    // Input waits in a thread of its own, so a program that does not read it
    // does not keep the host's signals from being heard until a few chunks
    // are queued, nor ever its hanging up, which the last thread watches for.
    let (input, waiting) = mpsc::sync_channel::<Vec<u8>>(4);
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            while let Ok(data) = waiting.recv() {
                if stdin.write_all(&data).is_err() {
                    return;
                }
            }
        });
    }
    let (host, first, hearing) = (duplicate()?, early.to_vec(), Arc::clone(&shared));
    std::thread::spawn(move || listen(&host, &first, &hearing, input));
    let (host, watching) = (duplicate()?, Arc::clone(&shared));
    std::thread::spawn(move || {
        while !watching.ended.load(Ordering::Acquire) {
            if poll(host.as_raw_fd(), libc::POLLRDHUP, 500) {
                return watching.hang_up();
            }
        }
    });
    let mut outputs = Vec::new();
    if let Some(pipe) = child.stdout.take() {
        let shared = Arc::clone(&shared);
        outputs.push(std::thread::spawn(move || {
            relay(pipe, &shared, Frame::Stdout);
        }));
    }
    if let Some(pipe) = child.stderr.take() {
        let shared = Arc::clone(&shared);
        outputs.push(std::thread::spawn(move || {
            relay(pipe, &shared, Frame::Stderr);
        }));
    }

    // Wait without reaping, so the number stays the program's until nobody
    // will signal it any more.
    loop {
        // SAFETY: an all-zero siginfo_t is valid, and is only written to.
        let failed = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            ) < 0
        };
        if !failed || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
    }
    *lock(&shared.pid) = None;
    let status = child.wait();
    shared.ended.store(true, Ordering::Release);
    for output in outputs {
        let _ = output.join();
    }
    // No frame at all when it is not known how the program ended: the host
    // must not take that for an exit code.
    let last = status.ok().and_then(|status| {
        status
            .code()
            .map(Frame::Exit)
            .or_else(|| status.signal().map(Frame::Killed))
    });
    if let Some(last) = last {
        let _ = shared.send(&last);
    }
    // SAFETY: `fd` is the caller's open socket.
    unsafe { libc::shutdown(fd, libc::SHUT_WR) };
    let until = Instant::now() + GOODBYE;
    while !shared.hung_up.load(Ordering::Acquire) && Instant::now() < until {
        if poll(fd, libc::POLLRDHUP, 100) {
            break;
        }
    }
    // SAFETY: as above. Ends the listening thread's read.
    unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    /// Run `sh -c script`, and the host's end once it has been acknowledged.
    fn run(script: &str) -> UnixStream {
        let (host, guest) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let script = script.to_string();
        std::thread::spawn(move || {
            let prepare = |_| {
                let mut command = Command::new("/bin/sh");
                command.args(["-c", &script]);
                Ok((command, None))
            };
            serve(guest.as_raw_fd(), 1, "sh", prepare, &[]).unwrap();
        });
        host
    }

    /// Past the answer: what was printed on each stream, and the last frame.
    fn collect(host: UnixStream) -> (Vec<u8>, Vec<u8>, Option<Frame>) {
        let mut wire = Vec::new();
        let mut decoder = None;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut chunk = vec![0; 65536];
        loop {
            // Not `Read::read`: a signal to the test process may cut it short.
            let n = read_fd(host.as_raw_fd(), &mut chunk).unwrap();
            if n == 0 {
                return (out, err, None);
            }
            let decoder = match &mut decoder {
                Some(decoder) => {
                    let decoder: &mut Decoder = decoder;
                    decoder.push(&chunk[..n]);
                    decoder
                }
                None => {
                    wire.extend_from_slice(&chunk[..n]);
                    let Some((answer, used)) = ih2_guest_agent::decode::<Response>(&wire).unwrap()
                    else {
                        continue;
                    };
                    assert!(matches!(answer.result, OpResult::Acknowledged));
                    let decoder = decoder.insert(Decoder::default());
                    decoder.push(&wire[used..]);
                    decoder
                }
            };
            while let Some(frame) = decoder.next_frame().unwrap() {
                match frame {
                    Frame::Stdout(data) => out.extend(data),
                    Frame::Stderr(data) => err.extend(data),
                    last => return (out, err, Some(last)),
                }
            }
        }
    }

    #[test]
    fn ten_megabytes_of_any_bytes_come_back_unchanged() {
        let host = run("exec cat");
        let mut data = Vec::with_capacity(10 << 20);
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        while data.len() < 10 << 20 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            data.extend_from_slice(&x.to_le_bytes());
        }
        let mut writer = host.try_clone().unwrap();
        let sent = data.clone();
        std::thread::spawn(move || {
            for part in sent.chunks(MAX_PAYLOAD) {
                let frame = Frame::Stdin(part.to_vec()).encode().unwrap();
                writer.write_all(&frame).unwrap();
            }
            let eof = Frame::Stdin(Vec::new()).encode().unwrap();
            writer.write_all(&eof).unwrap();
        });
        let (out, err, last) = collect(host);
        assert!(out == data, "{} bytes came back", out.len());
        assert!(err.is_empty());
        assert_eq!(last, Some(Frame::Exit(0)));
    }

    #[test]
    fn an_exit_is_the_programs_own_and_a_signal_is_not_an_exit() {
        for code in [0, 1, 42, 125, 137] {
            let (out, err, last) = collect(run(&format!("echo o; echo e >&2; exit {code}")));
            assert_eq!((out.as_slice(), err.as_slice()), (&b"o\n"[..], &b"e\n"[..]));
            assert_eq!(last, Some(Frame::Exit(code)));
        }
        let (_, _, last) = collect(run("kill -9 $$"));
        assert_eq!(last, Some(Frame::Killed(9)));
        let mut host = run("exec sleep 60");
        host.write_all(&Frame::Signal(15).encode().unwrap())
            .unwrap();
        assert_eq!(collect(host).2, Some(Frame::Killed(15)));
    }

    #[test]
    fn a_program_left_behind_does_not_hold_up_the_answer() {
        let begun = Instant::now();
        let (out, _, last) = collect(run("sleep 30 & echo done"));
        assert_eq!(out, b"done\n");
        assert_eq!(last, Some(Frame::Exit(0)));
        assert!(begun.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn the_host_hanging_up_ends_the_program_and_its_children() {
        // Input nobody reads is queued first: it must not hide the hang-up.
        let mark = std::env::temp_dir().join(format!("ih2-hangup-{}", std::process::id()));
        let _ = std::fs::remove_file(&mark);
        let mut host = run(&format!(
            "sleep 300 & echo $! $$ > {0}.new; mv {0}.new {0}; wait",
            mark.display()
        ));
        let queued = Frame::Stdin(vec![0; MAX_PAYLOAD]).encode().unwrap();
        for _ in 0..3 {
            host.write_all(&queued).unwrap();
        }
        let until = Instant::now() + Duration::from_secs(10);
        while !mark.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let pids: Vec<String> = std::fs::read_to_string(&mark)
            .unwrap()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        assert_eq!(pids.len(), 2);
        drop(host);
        // A zombie nobody has collected yet has ended too.
        let runs = |pid: &String| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z "))
        };
        let until = Instant::now() + Duration::from_secs(10);
        while pids.iter().any(runs) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!pids.iter().any(runs));
        let _ = std::fs::remove_file(&mark);
    }

    #[test]
    fn a_program_that_cannot_start_is_a_failure_not_an_exit() {
        let (mut host, guest) = UnixStream::pair().unwrap();
        let prepare = |_| Ok((Command::new("/no/such/program"), None));
        serve(guest.as_raw_fd(), 7, "/no/such/program", prepare, &[]).unwrap();
        drop(guest);
        let mut wire = Vec::new();
        host.read_to_end(&mut wire).unwrap();
        let (answer, used) = ih2_guest_agent::decode::<Response>(&wire).unwrap().unwrap();
        assert_eq!((answer.id, used), (7, wire.len()));
        assert!(matches!(answer.result, OpResult::Failed { .. }));
    }
}
