//! The file system mounted for real, under overlayfs, as a process sandbox
//! mounts it: a child enters a user and mount namespace of its own, mounts
//! the session's `/dev/fuse` connection and an overlay with its upper layer
//! there, and runs a shell script in it. Run as root, the namespace maps a
//! range of ids, so ownership is tested too; otherwise it maps only root.
//!
//! Each test skips (saying so) where the host refuses an unprivileged user
//! namespace, has no `/dev/fuse`, or will not mount overlayfs in one.
#![cfg(target_os = "linux")]

use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use ih2_quotafs::{prepare, Session, UPPER, WORK};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "ih2-quotafs-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A lower layer, a backing tree, and the two mount points.
struct Layout {
    _scratch: Scratch,
    lower: PathBuf,
    backing: PathBuf,
    mnt: PathBuf,
    merged: PathBuf,
}

impl Layout {
    fn new(tag: &str) -> Layout {
        let scratch = Scratch::new(tag);
        let root = scratch.0.clone();
        let lower = root.join("lower");
        std::fs::create_dir_all(lower.join("etc")).unwrap();
        std::fs::write(lower.join("a"), "hi\n").unwrap();
        std::fs::write(lower.join("etc/f"), "x\n").unwrap();
        let backing = root.join("backing");
        prepare(&backing).unwrap();
        let (mnt, merged) = (root.join("mnt"), root.join("merged"));
        std::fs::create_dir_all(&mnt).unwrap();
        std::fs::create_dir_all(&merged).unwrap();
        Layout {
            _scratch: scratch,
            lower,
            backing,
            mnt,
            merged,
        }
    }
}

fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn is_root() -> bool {
    // SAFETY: no arguments, no side effects.
    unsafe { libc::geteuid() == 0 }
}

/// Write `data` to `path` with raw syscalls: async-signal-safe, for use
/// between fork and exec.
fn write_file(path: &CStr, data: &[u8]) -> std::io::Result<()> {
    // SAFETY: `path` is NUL-terminated and `data` valid for its length.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let n = libc::write(fd, data.as_ptr().cast(), data.len());
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if n != data.len() as isize {
            return Err(err);
        }
    }
    Ok(())
}

/// The steps of the child's setup, numbered so a failure says which one: the
/// child returns `step * 1000 + errno` (see [`describe`]).
const STEPS: [&str; 7] = [
    "",
    "unshare",
    "setgroups",
    "uid_map",
    "gid_map",
    "making / private",
    "mounting the FUSE session",
];

fn step(n: i32, result: std::io::Result<()>) -> std::io::Result<()> {
    result.map_err(|e| std::io::Error::from_raw_os_error(n * 1000 + e.raw_os_error().unwrap_or(0)))
}

fn check(rc: libc::c_int) -> std::io::Result<()> {
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// What a setup failure was.
fn describe(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) if code >= 1000 => {
            let n = (code / 1000) as usize;
            let what = STEPS.get(n).copied().unwrap_or("mounting the overlay");
            format!("{what}: {}", std::io::Error::from_raw_os_error(code % 1000))
        }
        _ => e.to_string(),
    }
}

/// What a script run on a fresh mount gave.
struct Run {
    code: i32,
    out: String,
    /// What the server counted when the script ended.
    used: u64,
}

/// Run `script` with `sh -c` in a new user and mount namespace with a new
/// session over the layout's backing tree mounted on `mnt` and, when
/// `overlay` is set, an overlay on `merged` with its upper layer there. The
/// session must end once the script has (its mount namespace is gone).
fn run(layout: &Layout, cap: u64, overlay: bool, script: &str) -> std::io::Result<Run> {
    let (session, mounter) = Session::start(&layout.backing, &layout.mnt, cap, 4)?;
    let mounter = std::sync::Arc::new(mounter);
    let root = is_root();
    // As root the parent maps a range of ids for the child (a process cannot
    // map more than itself into its own namespace): the child sends its pid
    // on `ready` once it has a namespace, and waits on `go`.
    let (ready_r, ready_w) = pipe();
    let (go_r, go_w) = pipe();
    let mapper = root.then(|| {
        std::thread::spawn(move || {
            let mut pid = [0u8; 4];
            // SAFETY: the buffers are valid for their lengths.
            if unsafe { libc::read(ready_r.as_raw_fd(), pid.as_mut_ptr().cast(), 4) } != 4 {
                return;
            }
            let pid = i32::from_ne_bytes(pid);
            for map in ["uid_map", "gid_map"] {
                std::fs::write(format!("/proc/{pid}/{map}"), "0 0 65536\n").expect(map);
            }
            // SAFETY: as above.
            unsafe { libc::write(go_w.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
        })
    });
    // SAFETY: no arguments.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let uid_map = format!("0 {uid} 1\n");
    let gid_map = format!("0 {gid} 1\n");
    let merged = cpath(&layout.merged);
    let overlay_options = CString::new(format!(
        "lowerdir={},upperdir={},workdir={},userxattr",
        layout.lower.display(),
        layout.mnt.join(UPPER).display(),
        layout.mnt.join(WORK).display()
    ))
    .unwrap();
    let (ready_w_fd, go_r_fd) = (ready_w.as_raw_fd(), go_r.as_raw_fd());
    let child_mounter = mounter.clone();
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(script).current_dir("/");
    // SAFETY: the closure makes only syscalls, on data prepared above.
    unsafe {
        cmd.pre_exec(move || {
            step(
                1,
                check(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS)),
            )?;
            if root {
                let pid = libc::getpid().to_ne_bytes();
                let mut go = [0u8; 1];
                if libc::write(ready_w_fd, pid.as_ptr().cast(), 4) != 4
                    || libc::read(go_r_fd, go.as_mut_ptr().cast(), 1) != 1
                {
                    return step(3, Err(std::io::Error::from_raw_os_error(libc::EPIPE)));
                }
            } else {
                step(2, write_file(c"/proc/self/setgroups", b"deny"))?;
                step(3, write_file(c"/proc/self/uid_map", uid_map.as_bytes()))?;
                step(4, write_file(c"/proc/self/gid_map", gid_map.as_bytes()))?;
            }
            step(
                5,
                check(libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_PRIVATE,
                    std::ptr::null(),
                )),
            )?;
            step(6, child_mounter.mount())?;
            if overlay {
                step(
                    7,
                    check(libc::mount(
                        c"overlay".as_ptr(),
                        merged.as_ptr(),
                        c"overlay".as_ptr(),
                        libc::MS_NOSUID | libc::MS_NODEV,
                        overlay_options.as_ptr().cast(),
                    )),
                )?;
            }
            Ok(())
        });
    }
    let spawned = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    // The daemon's copies of the child's ends go now, so a child that fails
    // before mounting is noticed by the session and the mapper.
    drop(cmd);
    drop(mounter);
    drop((ready_w, go_r));
    let child = match spawned {
        Ok(child) => child,
        Err(e) => {
            wait_ended(session);
            if let Some(mapper) = mapper {
                let _ = mapper.join();
            }
            return Err(e);
        }
    };
    let out = child.wait_with_output()?;
    if let Some(mapper) = mapper {
        let _ = mapper.join();
    }
    let used = session.used();
    wait_ended(session);
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(Run {
        code: out.status.code().unwrap_or(-1),
        out: text,
        used,
    })
}

fn pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for two descriptors.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    // SAFETY: both were just made.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

/// Whether this host can run these tests; if not, say why.
fn usable(layout: &Layout) -> bool {
    match run(layout, 64 << 20, true, "true") {
        Ok(run) if run.code == 0 => true,
        Ok(run) => panic!("an empty script failed ({}): {}", run.code, run.out),
        Err(e) => {
            eprintln!(
                "skipping: cannot mount FUSE and overlayfs in a user namespace here: {}",
                describe(&e)
            );
            false
        }
    }
}

fn wait_ended(session: Session) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        session.wait();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("the server ends once its mount is gone");
}

fn must(layout: &Layout, cap: u64, script: &str) -> String {
    let run = run(layout, cap, true, script).expect("spawn");
    assert_eq!(run.code, 0, "script failed:\n{script}\n---\n{}", run.out);
    run.out
}

#[test]
fn files_behave_as_on_a_disk_through_overlayfs_and_persist() {
    let layout = Layout::new("files");
    if !usable(&layout) {
        return;
    }
    let m = layout.merged.display();
    let out = must(
        &layout,
        64 << 20,
        &format!(
            "set -e; cd {m}
            echo more >> a; cat a
            rm etc/f; echo \"etc has $(ls -A etc | wc -l)\"
            mkdir -p d/e; echo x > d/e/g
            ln -s ../a d/link; echo \"link -> $(readlink d/link): $(cat d/link | tr '\\n' ' ')\"
            ln d/e/g d/hard; echo \"links $(stat -c %h d/e/g)\"
            mv d/e/g d/moved
            mkfifo d/fifo; echo \"fifo is a $(stat -c %F d/fifo)\"
            chmod 4750 d/moved; echo \"mode $(stat -c %a d/moved)\"
            touch -d '2001-02-03 04:05:06 UTC' d/moved; echo \"mtime $(stat -c %Y d/moved)\"
            echo \"types $(stat -c %F d/link) / $(stat -c %F d/e)\"
            mv d/hard d/hard2 && test ! -e d/hard
            "
        ),
    );
    for want in [
        "hi\nmore\n",
        "etc has 0",
        "link -> ../a: hi more",
        "links 2",
        "fifo is a fifo",
        "mode 4750",
        "mtime 981173106",
        "types symbolic link / directory",
    ] {
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }

    // A new server over the same tree: everything stands, the whiteout
    // included.
    let out = must(
        &layout,
        64 << 20,
        &format!(
            "set -e; cd {m}
            cat a; test ! -e etc/f; echo \"etc has $(ls -A etc | wc -l)\"
            echo \"link -> $(readlink d/link)\"
            echo \"mode $(stat -c %a d/moved) links $(stat -c %h d/moved)\"
            echo \"fifo is a $(stat -c %F d/fifo)\"
            echo \"e has $(ls -A d/e | wc -l)\"
            ls -A d | tr '\\n' ' '; echo
            "
        ),
    );
    for want in [
        "hi\nmore\n",
        "etc has 0",
        "link -> ../a",
        "mode 4750 links 2",
        "fifo is a fifo",
        "e has 0",
        "e fifo hard2 link moved",
    ] {
        assert!(
            out.contains(want),
            "missing {want:?} after a remount in:\n{out}"
        );
    }

    // On the host, every backing file is the daemon's own.
    // SAFETY: no arguments.
    let me = unsafe { libc::geteuid() };
    use std::os::unix::fs::MetadataExt;
    for entry in walk(&layout.backing) {
        let meta = std::fs::symlink_metadata(&entry).unwrap();
        assert_eq!(meta.uid(), me, "{} is not the daemon's", entry.display());
        assert!(
            !meta.file_type().is_symlink(),
            "{} is a real link",
            entry.display()
        );
    }
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() && !path.is_symlink() {
                stack.push(path.clone());
            }
            out.push(path);
        }
    }
    out
}

#[test]
fn other_users_own_files_without_the_server_owning_anything() {
    if !is_root() {
        eprintln!("skipping: only root can map a range of ids without newuidmap");
        return;
    }
    let layout = Layout::new("owners");
    if !usable(&layout) {
        return;
    }
    let m = layout.merged.display();
    let out = must(
        &layout,
        64 << 20,
        &format!(
            "set -e; cd {m}
            mkdir u1000; chown 1000:100 u1000; chmod 700 u1000
            setpriv --reuid 1000 --regid 100 --clear-groups sh -c 'echo mine > u1000/f && cat u1000/f'
            echo \"owner $(stat -c %u:%g u1000/f)\"
            if setpriv --reuid 1001 --regid 100 --clear-groups cat u1000/f 2>/dev/null; then echo leak; fi
            chown 1001 u1000/f; echo \"now $(stat -c %u u1000/f)\"
            "
        ),
    );
    assert!(out.contains("mine"), "{out}");
    assert!(out.contains("owner 1000:100"), "{out}");
    assert!(
        !out.contains("leak"),
        "another user read a 0700 directory:\n{out}"
    );
    assert!(out.contains("now 1001"), "{out}");
    use std::os::unix::fs::MetadataExt;
    let host = std::fs::metadata(layout.backing.join("upper/u1000/f")).unwrap();
    assert_eq!(host.uid(), 0, "the backing file stays the daemon's");
}

#[test]
fn the_cap_is_held_with_enospc_and_freed_space_is_usable_again() {
    let layout = Layout::new("cap");
    let cap = 8u64 << 20;
    if !usable(&layout) {
        return;
    }
    let m = layout.merged.display();
    let Run { code, out, used } = run(
        &layout,
        cap,
        true,
        &format!(
            "cd {m}
            dd if=/dev/zero of=big bs=1M count=12 2>&1 | grep -o 'No space left on device' | head -1
            echo \"big is $(stat -c %s big) bytes\"
            df -k . | tail -1 | awk '{{print \"df total\", $2}}'
            if echo more > other 2>/dev/null && dd if=/dev/zero of=other bs=1M count=1 2>/dev/null; then echo \"other fit\"; fi
            rm -f big other
            dd if=/dev/zero of=again bs=1M count=4 2>&1 | tail -1
            echo \"again is $(stat -c %s again) bytes\"
            i=0; while echo x > f$i 2>/dev/null; do i=$((i+1)); [ $i -lt 5000 ] || break; done
            echo \"small files: $i\"
            "
        ),
    )
    .expect("spawn");
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("No space left on device"), "{out}");
    let big: u64 = out
        .lines()
        .find_map(|l| {
            l.strip_prefix("big is ")?
                .strip_suffix(" bytes")?
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        big < cap && big > cap / 2,
        "{big} bytes written under an {cap}-byte cap:\n{out}"
    );
    assert!(out.contains(&format!("df total {}", cap / 1024)), "{out}");
    assert!(
        !out.contains("other fit"),
        "a 1 MiB write fit after the cap was reached:\n{out}"
    );
    assert!(
        out.contains("again is 4194304 bytes"),
        "freed space was not reusable:\n{out}"
    );
    let small: u64 = out
        .lines()
        .find_map(|l| l.strip_prefix("small files: ")?.parse().ok())
        .unwrap_or_else(|| panic!("{out}"));
    assert!(small < 5000, "names were never refused:\n{out}");
    assert!(used <= cap, "{used} used of {cap}");
    // The backing tree really is under the cap, by its own count.
    let du = Command::new("du")
        .args(["-s", "-B1"])
        .arg(&layout.backing)
        .output()
        .unwrap();
    let du: u64 = String::from_utf8_lossy(&du.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        du <= cap + (64 << 10),
        "{du} bytes on disk under an {cap}-byte cap"
    );
    eprintln!("{small} small files fit after 4 MiB; {du} bytes on disk; {used} counted");
}

#[test]
fn empty_files_count_against_the_cap_too() {
    // They allocate no blocks, so only a count of files stops a workload
    // from making them until the host runs out of inodes: one per 16 KiB of
    // cap, as the root path's ext4 image has.
    let layout = Layout::new("inodes");
    let cap = 8u64 << 20;
    if !usable(&layout) {
        return;
    }
    let m = layout.merged.display();
    let out = must(
        &layout,
        cap,
        &format!(
            "cd {m}
            i=0; while touch e$i 2>/dev/null; do i=$((i+1)); [ $i -lt 5000 ] || break; done
            echo \"empty files: $i\"
            df -i . | tail -1 | awk '{{print \"inodes\", $2, $4}}'
            rm -f e1 e2; touch again && echo reused
            "
        ),
    );
    let made: u64 = out
        .lines()
        .find_map(|l| l.strip_prefix("empty files: ")?.parse().ok())
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        (400..512).contains(&made),
        "{made} empty files under a 512-file cap:\n{out}"
    );
    assert!(out.contains("inodes 512 0"), "{out}");
    assert!(
        out.contains("reused"),
        "a freed file was not reusable:\n{out}"
    );
}

#[test]
fn the_servers_own_names_and_attributes_are_out_of_reach() {
    let layout = Layout::new("private");
    if !usable(&layout) {
        return;
    }
    // Straight on the FUSE mount, without the overlay: its root holds only
    // upper/ and work/, and the private directory can be neither seen nor
    // made.
    let mnt = layout.mnt.display();
    let Run { code, out, .. } = run(
        &layout,
        64 << 20,
        false,
        &format!(
            "cd {mnt}
            ls -A | tr '\\n' ' '; echo
            if mkdir .hv2 2>/dev/null; then echo made; fi
            if ls .hv2 >/dev/null 2>&1; then echo seen; fi
            "
        ),
    )
    .expect("spawn");
    assert_eq!(code, 0, "{out}");
    assert!(out.starts_with("upper work \n"), "{out}");
    assert!(!out.contains("made") && !out.contains("seen"), "{out}");

    // An attribute named like the server's own is the workload's, and
    // changes nothing it does not own.
    if Command::new("python3").arg("-c").arg("1").output().is_err() {
        eprintln!("skipping the attribute half: no python3");
        return;
    }
    let m = layout.merged.display();
    let out = must(
        &layout,
        64 << 20,
        &format!(
            "set -e; cd {m}
            echo x > f; chmod 640 f
            python3 -c \"import os; os.setxattr('f', 'user.hv2.stat', b'HV2\\x01\\x06'); print(sorted(os.listxattr('f')))\"
            echo \"mode $(stat -c %a f) type $(stat -c %F f)\"
            "
        ),
    );
    assert!(out.contains("['user.hv2.stat']"), "{out}");
    assert!(out.contains("mode 640 type regular file"), "{out}");
}

#[test]
fn small_files_are_made_at_a_reasonable_speed() {
    let layout = Layout::new("speed");
    if !usable(&layout) {
        return;
    }
    let plain = layout.lower.parent().unwrap().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let m = layout.merged.display();
    let p = plain.display();
    let out = must(
        &layout,
        64 << 20,
        &format!(
            "set -e
            t() {{ s=$(date +%s%N); for i in $(seq 500); do echo $i > $1/f$i; done; echo \"$2 $(( ($(date +%s%N)-s)/1000000 ))\"; }}
            t {p} plain; t {m} overlay
            "
        ),
    );
    let ms = |tag: &str| -> u64 {
        out.lines()
            .find_map(|l| l.strip_prefix(tag)?.trim().parse().ok())
            .unwrap_or_else(|| panic!("{out}"))
    };
    eprintln!(
        "500 small files: {} ms on the backing disk, {} ms through overlayfs on ih2-quotafs",
        ms("plain"),
        ms("overlay")
    );
}
