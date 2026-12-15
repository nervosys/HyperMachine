//! More than one user id in a sandbox's user namespace.
//!
//! Unprivileged, a process may map only its own uid into a user namespace it
//! made, which is why every process in a sandbox is otherwise one host uid
//! (root inside). A range beyond that is written by the parent, not the
//! child: either with the setuid `newuidmap` and `newgidmap`, for the range
//! `/etc/subuid` and `/etc/subgid` give the caller, or, by a caller that is
//! root, into `/proc/<pid>/uid_map` directly. So the child stops after
//! `unshare`, tells a thread in the parent its pid down one pipe, and waits
//! on another for the word that it is mapped.
//!
//! The child's side ([`Handshake::await_maps`]) runs between `fork` and
//! `exec`: two `write`/`read` calls on descriptors made beforehand, nothing
//! that allocates. The parent's side is an ordinary thread, which can,
//! started before `spawn` because `spawn` does not return until the child
//! has run `exec` or failed.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::thread::JoinHandle;

use crate::IdRange;

/// The child's ends of the two pipes, as raw descriptors it can use after
/// `fork`. Both are close-on-exec, so the workload never holds them.
#[derive(Clone, Copy, Debug)]
pub(super) struct Handshake {
    ready: RawFd,
    go: RawFd,
}

impl Handshake {
    /// In the child, after `unshare(CLONE_NEWUSER)`: send the parent this
    /// process's pid and wait until it has mapped the ids. Async-signal-safe.
    pub(super) fn await_maps(&self) -> std::io::Result<()> {
        // SAFETY: getpid has no preconditions. Not yet in the new PID
        // namespace (unshare puts only children there), so this is the pid
        // the parent sees.
        let pid = unsafe { libc::getpid() }.to_ne_bytes();
        // SAFETY: `ready` is open for writing and `pid` outlives the call.
        let sent = unsafe { libc::write(self.ready, pid.as_ptr().cast(), pid.len()) };
        if sent != pid.len() as isize {
            return Err(std::io::Error::last_os_error());
        }
        let mut answer = [1u8];
        loop {
            // SAFETY: `go` is open for reading and `answer` outlives the call.
            let got = unsafe { libc::read(self.go, answer.as_mut_ptr().cast(), 1) };
            if got < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return if got == 1 && answer[0] == 0 {
                Ok(())
            } else {
                // The parent could not map the ids, and said so in its own
                // error; this one only stops the child.
                Err(std::io::Error::from_raw_os_error(libc::EPERM))
            };
        }
    }
}

/// The parent's side of one handshake, made before `spawn`.
pub(super) struct Mapper {
    child: Handshake,
    /// The child's ends, held open here until `spawn` returns.
    child_ends: (OwnedFd, OwnedFd),
    ready: OwnedFd,
    go: OwnedFd,
    range: IdRange,
}

/// The mapping thread, running while `spawn` waits.
pub(super) struct Mapping {
    child_ends: Option<(OwnedFd, OwnedFd)>,
    thread: JoinHandle<Result<(), String>>,
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 returns.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just made and are owned by nothing else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

impl Mapper {
    pub(super) fn new(range: IdRange) -> std::io::Result<Self> {
        let (ready, ready_child) = pipe()?;
        let (go_child, go) = pipe()?;
        Ok(Self {
            child: Handshake {
                ready: ready_child.as_raw_fd(),
                go: go_child.as_raw_fd(),
            },
            child_ends: (ready_child, go_child),
            ready,
            go,
            range,
        })
    }

    /// What the child is given.
    pub(super) fn handshake(&self) -> Handshake {
        self.child
    }

    /// Start the thread that maps the child once it asks. Call just before
    /// `spawn`.
    pub(super) fn start(self) -> Mapping {
        let (ready, go, range) = (self.ready, self.go, self.range);
        let thread = std::thread::spawn(move || serve(ready, go, range));
        Mapping {
            child_ends: Some(self.child_ends),
            thread,
        }
    }
}

impl Mapping {
    /// Call once `spawn` has returned, either way: closes the child's ends
    /// (so a child that never asked is seen to have gone) and returns what
    /// the thread found.
    pub(super) fn finish(mut self) -> Result<(), String> {
        drop(self.child_ends.take());
        self.thread
            .join()
            .unwrap_or_else(|_| Err("the id-mapping thread panicked".into()))
    }
}

/// Wait for the child's pid, map it, and tell it whether that worked. A
/// child that ends before asking is not an error here: `spawn` reports why.
fn serve(ready: OwnedFd, go: OwnedFd, range: IdRange) -> Result<(), String> {
    let mut pid = [0u8; 4];
    if File::from(ready).read_exact(&mut pid).is_err() {
        return Ok(());
    }
    let pid = i32::from_ne_bytes(pid);
    let result = write_maps(pid, range);
    let _ = File::from(go).write_all(&[u8::from(result.is_err())]);
    result
}

/// The two maps for `pid`: inside root is the caller, as without a range,
/// and inside ids 1 to `count` are the range.
fn write_maps(pid: i32, range: IdRange) -> Result<(), String> {
    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let n = range.count;
    if uid == 0 {
        // Root may write any map, and leaves setgroups allowed: a program
        // inside that drops privileges (apt, to `_apt`) calls it.
        for (file, outside, start) in [
            ("uid_map", uid, range.uid_start),
            ("gid_map", gid, range.gid_start),
        ] {
            let path = format!("/proc/{pid}/{file}");
            std::fs::write(&path, format!("0 {outside} 1\n1 {start} {n}\n"))
                .map_err(|e| format!("writing {path}: {e}"))?;
        }
        return Ok(());
    }
    for (helper, outside, start) in [
        ("newuidmap", uid, range.uid_start),
        ("newgidmap", gid, range.gid_start),
    ] {
        let program = helper_path(helper).ok_or_else(|| format!("{helper} is not installed"))?;
        let output = Command::new(&program)
            .args([
                pid.to_string(),
                "0".into(),
                outside.to_string(),
                "1".into(),
                "1".into(),
                start.to_string(),
                n.to_string(),
            ])
            .output()
            .map_err(|e| format!("running {}: {e}", program.display()))?;
        if !output.status.success() {
            return Err(format!(
                "{helper} {pid} 0 {outside} 1 1 {start} {n} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    Ok(())
}

/// `newuidmap` or `newgidmap`, where distributions put them.
pub(super) fn helper_path(name: &str) -> Option<std::path::PathBuf> {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|p| p.is_file())
}

/// Remove `path` and everything under it, as root in a user namespace with
/// `range` mapped: the way to remove what a sandbox's other users left,
/// which the caller's own uid may not (a directory one of them made, mode
/// `0755`, cannot be emptied by anyone else). Only ids in the range or the
/// caller's own can be removed this way; nothing else on the host can be.
pub fn remove_mapped_tree(path: &Path, range: IdRange) -> std::io::Result<()> {
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    let mapper = Mapper::new(range)?;
    let handshake = mapper.handshake();
    let mut command = Command::new("rm");
    command.arg("-rf").arg("--").arg(path);
    // SAFETY: the closure runs after fork and before exec; unshare and the
    // handshake allocate nothing and are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            handshake.await_maps()
        });
    }
    let mapping = mapper.start();
    let spawned = command.spawn();
    let mapped = mapping.finish();
    let status = spawned
        .map_err(|e| match &mapped {
            Err(why) => std::io::Error::other(why.clone()),
            Ok(()) => e,
        })?
        .wait()?;
    mapped.map_err(std::io::Error::other)?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "rm -rf {} as the sandbox's users failed ({status})",
            path.display()
        )));
    }
    Ok(())
}

/// The first range `text` (as in `/etc/subuid`) gives the user `name` or
/// `uid`, as (start, count).
pub(crate) fn subordinate_range(text: &str, name: Option<&str>, uid: u32) -> Option<(u32, u32)> {
    let uid = uid.to_string();
    text.lines().find_map(|line| {
        let mut fields = line.trim().split(':');
        let (owner, start, count) = (fields.next()?, fields.next()?, fields.next()?);
        if owner != uid && Some(owner) != name {
            return None;
        }
        let (start, count) = (start.parse().ok()?, count.parse::<u32>().ok()?);
        (count > 0).then_some((start, count))
    })
}

/// The calling user's name, from the password database.
pub(crate) fn user_name(uid: u32) -> Option<String> {
    let mut buffer = vec![0 as libc::c_char; 4096];
    // SAFETY: zeroed is a valid passwd, filled in by getpwuid_r.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call and the buffer's length is
    // passed exactly.
    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if rc != 0 || found.is_null() {
        return None;
    }
    // SAFETY: on success pw_name points into `buffer`, NUL-terminated.
    let name = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) };
    name.to_str().ok().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subordinate_range_is_found_by_name_or_uid() {
        let text = "alice:100000:65536\n1001:165536:65536\nbob:231072:0\n";
        assert_eq!(
            subordinate_range(text, Some("alice"), 1000),
            Some((100000, 65536))
        );
        assert_eq!(
            subordinate_range(text, Some("carol"), 1001),
            Some((165536, 65536))
        );
        // An empty range is none at all.
        assert_eq!(subordinate_range(text, Some("bob"), 1002), None);
        assert_eq!(subordinate_range(text, None, 1003), None);
    }
}
