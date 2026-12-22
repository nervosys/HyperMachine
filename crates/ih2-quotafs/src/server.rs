//! The connection: handing `/dev/fuse` from the mounting process to the
//! server, then reading requests from it and answering them.

use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::JoinHandle;

use crate::abi::{self, opcode, InHeader, Reader, Writer};
use crate::fs::{Caller, Errno, Fs, NewNode, XattrReply, R};
use crate::meta::Kind;

/// The largest write the kernel sends in one request.
const MAX_WRITE: u32 = 1 << 20;
/// Room for a request: the largest write plus its headers.
const REQUEST_BUFFER: usize = MAX_WRITE as usize + 4096;

/// A server for one backing tree, waiting for its mount.
///
/// The kernel takes a FUSE mount only from a `/dev/fuse` descriptor opened in
/// the mounting user namespace, so the sandbox's process opens and mounts it
/// itself ([`Mounter::mount`], between fork and exec, after its user
/// namespace is set up) and hands the descriptor back over a socket. The
/// session then serves it from its own threads, in the daemon, where the
/// sandbox cannot reach them.
///
/// The threads end when the mount goes away (the last process in its mount
/// namespace exits, or it is unmounted), or at once if the process exits
/// without ever handing a descriptor back. Dropping the session leaves them
/// serving for as long as the mount lives.
pub struct Session {
    fs: Arc<Fs>,
    receiver: Option<JoinHandle<()>>,
}

/// The mounting half: what the sandbox's process needs to mount the session
/// on `target` and hand it back. Made in the daemon, used in the child after
/// `fork` (and only syscalls happen there). The daemon drops its copy once
/// the child is spawned, so a child that never mounts is noticed.
pub struct Mounter {
    socket: OwnedFd,
    target: CString,
    /// `",rootmode=..."`: everything but the leading `fd=N`, which only the
    /// child knows.
    options_tail: &'static [u8],
}

impl Session {
    /// Serve `backing` (an existing directory) with `threads` threads once
    /// mounted on `target`, holding it to `cap` bytes. Its current contents
    /// are counted first.
    pub fn start(
        backing: &Path,
        target: &Path,
        cap: u64,
        threads: usize,
    ) -> std::io::Result<(Session, Mounter)> {
        let fs = Arc::new(Fs::new(backing, cap)?);
        raise_open_file_limit();
        let mut ends = [0; 2];
        // SAFETY: `ends` has room for the two descriptors.
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                ends.as_mut_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: both were just made and are owned by nothing else.
        let (ours, theirs) =
            unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
        let target = CString::new(target.as_os_str().as_encoded_bytes())
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        let served = fs.clone();
        let receiver = std::thread::Builder::new()
            .name("quotafs-accept".into())
            .spawn(move || {
                let Some(dev) = receive_fd(&ours) else {
                    return;
                };
                drop(ours);
                let dev = Arc::new(dev);
                let workers: Vec<_> = (0..threads.max(1))
                    .filter_map(|i| {
                        let (fs, dev) = (served.clone(), dev.clone());
                        std::thread::Builder::new()
                            .name(format!("quotafs-{i}"))
                            .spawn(move || serve(&fs, &dev))
                            .ok()
                    })
                    .collect();
                for worker in workers {
                    let _ = worker.join();
                }
            })?;
        Ok((
            Session {
                fs,
                receiver: Some(receiver),
            },
            Mounter {
                socket: theirs,
                target,
                options_tail: b",rootmode=40000,user_id=0,group_id=0,default_permissions\0",
            },
        ))
    }

    /// Bytes the tree takes now.
    pub fn used(&self) -> u64 {
        self.fs.quota.used()
    }

    pub fn cap(&self) -> u64 {
        self.fs.quota.cap()
    }

    /// Wait for the threads, which end once the mount is gone (or was never
    /// made).
    pub fn wait(mut self) {
        if let Some(receiver) = self.receiver.take() {
            let _ = receiver.join();
        }
    }
}

impl Mounter {
    /// Open `/dev/fuse`, mount it on the target as [`crate::FS_TYPE`], and
    /// hand the descriptor to the session.
    ///
    /// For the process that will own the mount, between `fork` and `exec`:
    /// it makes only syscalls and allocates nothing. Its user namespace must
    /// map `0` (the ids in requests are that namespace's), and it must be in
    /// the mount namespace the mount belongs in. The kernel checks
    /// permissions itself against what the server reports
    /// (`default_permissions`), and only the mounting user may use the mount
    /// directly: overlayfs, mounted on top by the same process, reaches it
    /// with those credentials.
    pub fn mount(&self) -> std::io::Result<()> {
        // SAFETY: a NUL-terminated literal; the descriptor is new.
        let dev = unsafe { libc::open(c"/dev/fuse".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if dev < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = self.mount_with(dev);
        // SAFETY: ours to close; the mount and the session hold their own
        // references.
        unsafe { libc::close(dev) };
        result
    }

    fn mount_with(&self, dev: RawFd) -> std::io::Result<()> {
        let mut options = [0u8; 128];
        let len = options_into(&mut options, dev, self.options_tail)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::E2BIG))?;
        let options = CStr::from_bytes_with_nul(&options[..len])
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: every pointer is to a NUL-terminated string that outlives
        // the call.
        if unsafe {
            libc::mount(
                c"ih2-quotafs".as_ptr(),
                self.target.as_ptr(),
                c"fuse.ih2-quotafs".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV,
                options.as_ptr().cast(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        send_fd(&self.socket, dev)
    }
}

/// Every node the kernel holds is an open descriptor here, and the kernel
/// can hold many (it forgets them under memory pressure, not at a count), so
/// the soft limit on open files goes up to the hard one, as `virtiofsd` does.
fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit to fill and then read.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < limit.rlim_max
        {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// `"fd=<dev>"` followed by `tail` (which ends in its NUL) into `out`,
/// without allocating; the length written, NUL included.
fn options_into(out: &mut [u8], dev: RawFd, tail: &[u8]) -> Option<usize> {
    let mut digits = [0u8; 10];
    let mut n = u32::try_from(dev).ok()?;
    let mut count = 0;
    loop {
        digits[count] = b'0' + (n % 10) as u8;
        count += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let len = 3 + count + tail.len();
    if len > out.len() {
        return None;
    }
    out[..3].copy_from_slice(b"fd=");
    for i in 0..count {
        out[3 + i] = digits[count - 1 - i];
    }
    out[3 + count..len].copy_from_slice(tail);
    Some(len)
}

/// The control message buffer for one descriptor, aligned for `cmsghdr`.
#[repr(C, align(8))]
struct FdMessage([u8; 64]);

/// Send `fd` over `socket` with `SCM_RIGHTS`. Syscalls only.
fn send_fd(socket: &OwnedFd, fd: RawFd) -> std::io::Result<()> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut control = FdMessage([0; 64]);
    // SAFETY: the message, its one-byte payload and its control buffer are
    // all on this stack frame and large enough (CMSG_SPACE of one int is
    // well under 64 bytes); the CMSG_* helpers only do pointer arithmetic.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.0.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd);
        if libc::sendmsg(socket.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) != 1 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Wait for a descriptor on `socket`; `None` once the other end is closed
/// without sending one.
fn receive_fd(socket: &OwnedFd) -> Option<OwnedFd> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut control = FdMessage([0; 64]);
    loop {
        // SAFETY: as in `send_fd`; the kernel writes at most
        // `msg_controllen` bytes of control data.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.0.as_mut_ptr().cast();
            msg.msg_controllen = control.0.len() as _;
            let n = libc::recvmsg(socket.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return None;
            }
            if n == 0 {
                return None;
            }
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null()
                || (*cmsg).cmsg_level != libc::SOL_SOCKET
                || (*cmsg).cmsg_type != libc::SCM_RIGHTS
            {
                return None;
            }
            let fd = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>());
            return Some(OwnedFd::from_raw_fd(fd));
        }
    }
}

fn serve(fs: &Fs, dev: &OwnedFd) {
    let mut buf = vec![0u8; REQUEST_BUFFER];
    loop {
        // SAFETY: `buf` is valid for its length.
        let n = unsafe { libc::read(dev.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            match std::io::Error::last_os_error().raw_os_error() {
                // Interrupted, or a request the kernel withdrew.
                Some(libc::EINTR | libc::EAGAIN | libc::ENOENT) => continue,
                // Unmounted: the sandbox is gone.
                Some(libc::ENODEV) => return,
                _ => {
                    tracing::warn!(
                        "quotafs: reading /dev/fuse: {}",
                        std::io::Error::last_os_error()
                    );
                    return;
                }
            }
        }
        let request = &buf[..n as usize];
        let Some(header) = InHeader::parse(request) else {
            continue;
        };
        if header.len as usize != request.len() {
            reply(dev, header.unique, Err(libc::EIO));
            continue;
        }
        let args = &request[abi::IN_HEADER_LEN..];
        match header.opcode {
            // No reply to these.
            opcode::FORGET => {
                if let Some(count) = Reader::new(args).u64() {
                    fs.forget(header.nodeid, count);
                }
            }
            opcode::BATCH_FORGET => batch_forget(fs, args),
            opcode::INTERRUPT => {}
            _ => {
                let result = handle(fs, &header, args);
                reply(dev, header.unique, result);
            }
        }
    }
}

fn batch_forget(fs: &Fs, args: &[u8]) {
    let mut r = Reader::new(args);
    let Some(count) = r.u32() else { return };
    let _ = r.u32();
    for _ in 0..count {
        let (Some(id), Some(n)) = (r.u64(), r.u64()) else {
            return;
        };
        fs.forget(id, n);
    }
}

fn reply(dev: &OwnedFd, unique: u64, result: R<Vec<u8>>) {
    let (error, body) = match result {
        Ok(body) => (0, body),
        Err(e) => (-e, Vec::new()),
    };
    let mut out = Writer::default();
    out.u32((abi::OUT_HEADER_LEN + body.len()) as u32)
        .i32(error)
        .u64(unique)
        .bytes(&body);
    // SAFETY: `out.buf` is valid for its length. A failure means the request
    // was withdrawn or the connection is gone; either way there is no one to
    // tell.
    unsafe {
        libc::write(dev.as_raw_fd(), out.buf.as_ptr().cast(), out.buf.len());
    }
}

const EINVAL: Errno = libc::EINVAL;

fn entry(result: R<Option<(u64, abi::Attr)>>) -> R<Vec<u8>> {
    let mut w = Writer::default();
    match result? {
        Some((id, attr)) => abi::entry_out(&mut w, id, &attr),
        None => abi::entry_out(&mut w, 0, &abi::Attr::default()),
    }
    Ok(w.buf)
}

fn handle(fs: &Fs, h: &InHeader, args: &[u8]) -> R<Vec<u8>> {
    let mut r = Reader::new(args);
    let caller = Caller {
        uid: h.uid,
        gid: h.gid,
    };
    let id = h.nodeid;
    match h.opcode {
        opcode::INIT => init(fs, &mut r),
        opcode::DESTROY => Ok(Vec::new()),
        opcode::LOOKUP => {
            let name = r.name().ok_or(EINVAL)?;
            entry(fs.lookup(id, name))
        }
        opcode::GETATTR => {
            let mut w = Writer::default();
            abi::attr_out(&mut w, &fs.node(id)?.attr()?);
            Ok(w.buf)
        }
        opcode::SETATTR => {
            // struct fuse_setattr_in
            let valid = r.u32().ok_or(EINVAL)?;
            let _padding = r.u32();
            let _fh = r.u64();
            let size = r.u64().ok_or(EINVAL)?;
            let _lock_owner = r.u64();
            let atime = r.u64().ok_or(EINVAL)?;
            let mtime = r.u64().ok_or(EINVAL)?;
            let _ctime = r.u64();
            let atimensec = r.u32().ok_or(EINVAL)?;
            let mtimensec = r.u32().ok_or(EINVAL)?;
            let _ctimensec = r.u32();
            let mode = r.u32().ok_or(EINVAL)?;
            let _unused4 = r.u32();
            let uid = r.u32().ok_or(EINVAL)?;
            let gid = r.u32().ok_or(EINVAL)?;
            let attr = fs.setattr(
                id,
                valid,
                size,
                (atime, atimensec),
                (mtime, mtimensec),
                mode,
                uid,
                gid,
            )?;
            let mut w = Writer::default();
            abi::attr_out(&mut w, &attr);
            Ok(w.buf)
        }
        opcode::READLINK => fs.readlink(id),
        opcode::SYMLINK => {
            let name = r.name().ok_or(EINVAL)?;
            let target = r.name().ok_or(EINVAL)?;
            if target.is_empty() {
                return Err(libc::ENOENT);
            }
            if target.len() >= libc::PATH_MAX as usize {
                return Err(libc::ENAMETOOLONG);
            }
            entry(
                fs.create(id, name, NewNode::Symlink(target), 0o777, caller)
                    .map(Some),
            )
        }
        opcode::MKNOD => {
            let mode = r.u32().ok_or(EINVAL)?;
            let rdev = r.u32().ok_or(EINVAL)?;
            let _umask = r.u32();
            let _padding = r.u32();
            let name = r.name().ok_or(EINVAL)?;
            let kind = Kind::from_mknod(mode, rdev).ok_or(libc::EPERM)?;
            let what = if kind == Kind::File {
                NewNode::File
            } else {
                NewNode::Special(kind)
            };
            entry(fs.create(id, name, what, mode, caller).map(Some))
        }
        opcode::MKDIR => {
            let mode = r.u32().ok_or(EINVAL)?;
            let _umask = r.u32();
            let name = r.name().ok_or(EINVAL)?;
            entry(fs.create(id, name, NewNode::Dir, mode, caller).map(Some))
        }
        opcode::CREATE => {
            let _flags = r.u32().ok_or(EINVAL)?;
            let mode = r.u32().ok_or(EINVAL)?;
            let _umask = r.u32();
            let _open_flags = r.u32();
            let name = r.name().ok_or(EINVAL)?;
            let mut body = entry(fs.create(id, name, NewNode::File, mode, caller).map(Some))?;
            let mut w = Writer::default();
            abi::open_out(&mut w, 0);
            body.extend_from_slice(&w.buf);
            Ok(body)
        }
        opcode::UNLINK => {
            fs.remove(id, r.name().ok_or(EINVAL)?, false)?;
            Ok(Vec::new())
        }
        opcode::RMDIR => {
            fs.remove(id, r.name().ok_or(EINVAL)?, true)?;
            Ok(Vec::new())
        }
        opcode::RENAME | opcode::RENAME2 => {
            let new_dir = r.u64().ok_or(EINVAL)?;
            let flags = if h.opcode == opcode::RENAME2 {
                let flags = r.u32().ok_or(EINVAL)?;
                let _padding = r.u32();
                flags
            } else {
                0
            };
            let old = r.name().ok_or(EINVAL)?;
            let new = r.name().ok_or(EINVAL)?;
            fs.rename(id, old, new_dir, new, flags, caller)?;
            Ok(Vec::new())
        }
        opcode::LINK => {
            let target = r.u64().ok_or(EINVAL)?;
            let name = r.name().ok_or(EINVAL)?;
            entry(fs.link(target, id, name).map(Some))
        }
        opcode::OPEN => {
            // Stateless: every node already holds its backing file open.
            if fs.no_open.load(Ordering::Relaxed) {
                return Err(libc::ENOSYS);
            }
            let mut w = Writer::default();
            abi::open_out(&mut w, 0);
            Ok(w.buf)
        }
        opcode::FLUSH => Err(libc::ENOSYS),
        opcode::RELEASE => Ok(Vec::new()),
        opcode::READ => {
            let _fh = r.u64();
            let offset = r.u64().ok_or(EINVAL)?;
            let size = r.u32().ok_or(EINVAL)?;
            fs.read(id, offset, size.min(MAX_WRITE))
        }
        opcode::WRITE => {
            let _fh = r.u64();
            let offset = r.u64().ok_or(EINVAL)?;
            let size = r.u32().ok_or(EINVAL)?;
            let write_flags = r.u32().ok_or(EINVAL)?;
            let _lock_owner = r.u64();
            let _flags = r.u32();
            let _padding = r.u32();
            let data = r.bytes(size as usize).ok_or(EINVAL)?;
            let written = fs.write(id, offset, data, write_flags & abi::WRITE_KILL_SUIDGID != 0)?;
            let mut w = Writer::default();
            w.u32(written).u32(0);
            Ok(w.buf)
        }
        opcode::STATFS => {
            let st = fs.statfs()?;
            let mut w = Writer::default();
            w.u64(st.blocks)
                .u64(st.free)
                .u64(st.free)
                .u64(st.files)
                .u64(st.ffree)
                .u32(abi::BLOCK_SIZE)
                .u32(255)
                .u32(abi::BLOCK_SIZE)
                .u32(0)
                .zeros(24);
            Ok(w.buf)
        }
        opcode::FSYNC | opcode::FSYNCDIR => {
            let _fh = r.u64();
            let flags = r.u32().ok_or(EINVAL)?;
            fs.fsync(id, flags & 1 != 0)?;
            Ok(Vec::new())
        }
        opcode::SYNCFS => {
            fs.syncfs()?;
            Ok(Vec::new())
        }
        opcode::SETXATTR => {
            let size = r.u32().ok_or(EINVAL)?;
            let flags = r.u32().ok_or(EINVAL)?;
            let name = r.name().ok_or(EINVAL)?;
            let value = r.bytes(size as usize).ok_or(EINVAL)?;
            fs.setxattr(id, name, value, flags as i32)?;
            Ok(Vec::new())
        }
        opcode::GETXATTR | opcode::LISTXATTR => {
            let size = r.u32().ok_or(EINVAL)?;
            let _padding = r.u32();
            let result = if h.opcode == opcode::GETXATTR {
                fs.getxattr(id, r.name().ok_or(EINVAL)?, size)?
            } else {
                fs.listxattr(id, size)?
            };
            Ok(match result {
                XattrReply::Size(n) => {
                    let mut w = Writer::default();
                    w.u32(n).u32(0);
                    w.buf
                }
                XattrReply::Data(data) => data,
            })
        }
        opcode::REMOVEXATTR => {
            fs.removexattr(id, r.name().ok_or(EINVAL)?)?;
            Ok(Vec::new())
        }
        opcode::OPENDIR => {
            let fh = fs.opendir(id)?;
            let mut w = Writer::default();
            abi::open_out(&mut w, fh);
            Ok(w.buf)
        }
        opcode::READDIR => {
            let fh = r.u64().ok_or(EINVAL)?;
            let offset = r.u64().ok_or(EINVAL)?;
            let size = r.u32().ok_or(EINVAL)?;
            fs.readdir(fh, offset, size)
        }
        opcode::RELEASEDIR => {
            fs.releasedir(r.u64().ok_or(EINVAL)?);
            Ok(Vec::new())
        }
        opcode::FALLOCATE => {
            let _fh = r.u64();
            let offset = r.u64().ok_or(EINVAL)?;
            let length = r.u64().ok_or(EINVAL)?;
            let mode = r.u32().ok_or(EINVAL)?;
            fs.fallocate(id, offset, length, mode as i32)?;
            Ok(Vec::new())
        }
        // Everything else (locks, ioctl, poll, lseek, copy_file_range,
        // tmpfile, statx, ACCESS under default_permissions) the kernel does
        // without, or does itself, once told this server does not.
        _ => Err(libc::ENOSYS),
    }
}

fn init(fs: &Fs, r: &mut Reader<'_>) -> R<Vec<u8>> {
    let major = r.u32().ok_or(EINVAL)?;
    let minor = r.u32().ok_or(EINVAL)?;
    let max_readahead = r.u32().ok_or(EINVAL)?;
    let offered = r.u32().ok_or(EINVAL)?;
    if major != abi::KERNEL_VERSION || minor < abi::MIN_MINOR {
        tracing::warn!(
            "quotafs: the kernel speaks FUSE {major}.{minor}; 7.{} or later is needed",
            abi::MIN_MINOR
        );
        return Err(libc::EPROTO);
    }
    use abi::init as f;
    let wanted = f::ASYNC_READ
        | f::BIG_WRITES
        | f::PARALLEL_DIROPS
        | f::MAX_PAGES
        | f::CACHE_SYMLINKS
        | f::HANDLE_KILLPRIV_V2;
    if offered & f::NO_OPEN_SUPPORT != 0 {
        fs.no_open.store(true, Ordering::Relaxed);
    }
    let mut w = Writer::default();
    w.u32(abi::KERNEL_VERSION)
        .u32(minor.min(abi::MAX_MINOR))
        .u32(max_readahead)
        .u32(offered & wanted)
        .u16(16) // max_background
        .u16(12) // congestion_threshold
        .u32(MAX_WRITE)
        .u32(1) // time_gran: nanoseconds
        .u16((MAX_WRITE / 4096) as u16) // max_pages
        .u16(0) // map_alignment
        .u32(0) // flags2
        .u32(0) // max_stack_depth
        .zeros(24);
    Ok(w.buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_options_are_formatted_without_allocating() {
        let mut out = [0u8; 64];
        let len = options_into(&mut out, 1234, b",x=1\0").unwrap();
        assert_eq!(&out[..len], b"fd=1234,x=1\0");
        let len = options_into(&mut out, 0, b"\0").unwrap();
        assert_eq!(&out[..len], b"fd=0\0");
        assert_eq!(options_into(&mut [0u8; 6], 1234, b",x\0"), None);
        assert_eq!(options_into(&mut out, -1, b"\0"), None);
    }
}
