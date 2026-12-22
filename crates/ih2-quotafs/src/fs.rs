//! The filesystem: nodes, and what each request does to the backing tree.
//!
//! Every node holds an open descriptor for its backing file or directory, and
//! every operation is made relative to one (`openat`, `mkdirat`, `renameat2`
//! and so on) with `O_NOFOLLOW`, so no path is ever resolved from the top and
//! nothing a workload names can lead outside the tree. Names are single
//! components; the kernel has already split paths, and anything else is
//! refused.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::abi::{self, Attr, BLOCK_SIZE};
use crate::meta::{self, Kind, Meta};
use crate::quota::{self, Quota, METADATA_RESERVE};

/// A failed operation's `errno`, as the reply carries it.
pub type Errno = i32;
pub type R<T> = Result<T, Errno>;

fn errno() -> Errno {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// The directory under the backing root the server keeps for itself, hidden
/// from the sandbox. Its name predates the IronHypervisor rename and is kept,
/// because disks written before it already hold this directory.
pub const PRIVATE_DIR: &str = ".hv2";
const PRIVATE_NAME: &[u8] = PRIVATE_DIR.as_bytes();

/// A name the kernel sent, checked and made ready for a syscall.
fn component(name: &[u8]) -> R<CString> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(libc::EINVAL);
    }
    if name.len() > 255 {
        return Err(libc::ENAMETOOLONG);
    }
    CString::new(name).map_err(|_| libc::EINVAL)
}

fn fstat(fd: BorrowedFd<'_>) -> R<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open and `st` is filled in full on success.
    if unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(errno());
    }
    // SAFETY: fstat succeeded.
    Ok(unsafe { st.assume_init() })
}

fn fstatat(dir: BorrowedFd<'_>, name: &CStr) -> R<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: as for `fstat`; `name` is NUL-terminated.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(errno());
    }
    // SAFETY: fstatat succeeded.
    Ok(unsafe { st.assume_init() })
}

fn openat(dir: BorrowedFd<'_>, name: &CStr, flags: i32, mode: libc::mode_t) -> R<OwnedFd> {
    // SAFETY: `name` is NUL-terminated; the returned descriptor is new and
    // owned by nothing else.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            libc::c_uint::from(mode),
        )
    };
    if fd < 0 {
        return Err(errno());
    }
    // SAFETY: `fd` was just opened.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fchmod(fd: BorrowedFd<'_>, mode: libc::mode_t) -> R<()> {
    // SAFETY: plain syscall on an open descriptor.
    if unsafe { libc::fchmod(fd.as_raw_fd(), mode) } != 0 {
        return Err(errno());
    }
    Ok(())
}

fn fgetxattr(fd: BorrowedFd<'_>, name: &[u8], buf: &mut [u8]) -> R<usize> {
    let name = CString::new(name).map_err(|_| libc::EINVAL)?;
    // SAFETY: `buf` is valid for its length; `name` is NUL-terminated.
    let n = unsafe {
        libc::fgetxattr(
            fd.as_raw_fd(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(errno());
    }
    Ok(n as usize)
}

fn fsetxattr(fd: BorrowedFd<'_>, name: &[u8], value: &[u8], flags: i32) -> R<()> {
    let name = CString::new(name).map_err(|_| libc::EINVAL)?;
    // SAFETY: `value` is valid for its length; `name` is NUL-terminated.
    if unsafe {
        libc::fsetxattr(
            fd.as_raw_fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            flags,
        )
    } != 0
    {
        return Err(errno());
    }
    Ok(())
}

fn read_meta(fd: BorrowedFd<'_>, st: &libc::stat) -> R<Meta> {
    let backing_kind = if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        Kind::Dir
    } else if st.st_mode & libc::S_IFMT == libc::S_IFREG {
        Kind::File
    } else {
        // Nothing but this server writes the tree, and it makes only files
        // and directories.
        return Err(libc::EIO);
    };
    let mut buf = [0u8; meta::ENCODED_LEN];
    let stored = match fgetxattr(fd, meta::STAT_XATTR, &mut buf) {
        Ok(n) => Meta::decode(&buf[..n]),
        Err(libc::ENODATA) => None,
        Err(e) => return Err(e),
    };
    let meta = stored.unwrap_or_else(|| Meta::default_for(backing_kind));
    // The attribute and the backing file must agree on what this is: a
    // directory is a directory, data is unmarked, everything else marked.
    let consistent = match meta.kind {
        Kind::Dir => backing_kind == Kind::Dir,
        Kind::File => backing_kind == Kind::File && !meta::is_special(st.st_mode),
        _ => backing_kind == Kind::File && meta::is_special(st.st_mode),
    };
    if !consistent {
        return Err(libc::EIO);
    }
    Ok(meta)
}

fn write_meta(fd: BorrowedFd<'_>, meta: &Meta) -> R<()> {
    fsetxattr(fd, meta::STAT_XATTR, &meta.encode(), 0)
}

fn round_up(n: u64, unit: u64) -> u64 {
    n.div_ceil(unit) * unit
}

/// One file or directory the kernel knows by node id.
pub struct Node {
    pub fd: OwnedFd,
    key: (u64, u64),
    pub meta: Mutex<Meta>,
    /// Held across a data change, so its before and after are its own.
    io: Mutex<()>,
}

impl Node {
    pub fn attr(&self) -> R<Attr> {
        let st = fstat(self.fd.as_fd())?;
        let meta = *self.meta.lock().unwrap();
        Ok(attr_of(&st, &meta))
    }

    fn kind(&self) -> Kind {
        self.meta.lock().unwrap().kind
    }
}

fn attr_of(st: &libc::stat, meta: &Meta) -> Attr {
    let size = match meta.kind {
        Kind::File | Kind::Symlink | Kind::Dir => st.st_size as u64,
        _ => 0,
    };
    Attr {
        ino: st.st_ino,
        size,
        blocks: st.st_blocks as u64,
        atime: (st.st_atime, st.st_atime_nsec as u32),
        mtime: (st.st_mtime, st.st_mtime_nsec as u32),
        ctime: (st.st_ctime, st.st_ctime_nsec as u32),
        mode: meta.st_mode(),
        nlink: st.st_nlink as u32,
        uid: meta.uid,
        gid: meta.gid,
        rdev: 0,
    }
}

#[derive(Default)]
struct Table {
    nodes: HashMap<u64, (Arc<Node>, u64)>,
    by_key: HashMap<(u64, u64), u64>,
    next: u64,
}

/// An open directory listing.
pub struct DirHandle {
    fd: OwnedFd,
    is_root: bool,
}

/// Who asked: the caller's ids as the mount's user namespace sees them.
#[derive(Debug, Clone, Copy)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
}

pub struct Fs {
    pub quota: Quota,
    root: Arc<Node>,
    private: OwnedFd,
    table: Mutex<Table>,
    dirs: Mutex<HashMap<u64, Arc<Mutex<DirHandle>>>>,
    next_fh: AtomicU64,
    temp_seq: AtomicU64,
    /// The kernel can do without `OPEN` and `RELEASE` for files: they are
    /// refused with `ENOSYS` and it stops sending them.
    pub no_open: AtomicBool,
}

/// What a create-like request makes.
pub enum NewNode<'a> {
    Dir,
    File,
    Symlink(&'a [u8]),
    Special(Kind),
}

impl Fs {
    /// Serve `backing`, which must exist, holding it to `cap` bytes. Its
    /// current contents are counted first.
    pub fn new(backing: &Path, cap: u64) -> std::io::Result<Fs> {
        let private = backing.join(PRIVATE_DIR);
        std::fs::create_dir_all(private.join("tmp"))?;
        // Anything left from a rename that was cut short.
        for entry in std::fs::read_dir(private.join("tmp"))? {
            let _ = std::fs::remove_file(entry?.path());
        }
        let (used, files) = quota::scan(backing)?;
        let open_dir = |path: &Path| -> std::io::Result<OwnedFd> {
            let c = CString::new(path.as_os_str().as_encoded_bytes())
                .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
            // SAFETY: `c` is NUL-terminated; the descriptor is new.
            let fd = unsafe {
                libc::open(
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: just opened.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        };
        let root_fd = open_dir(backing)?;
        let st = fstat(root_fd.as_fd()).map_err(std::io::Error::from_raw_os_error)?;
        let meta = read_meta(root_fd.as_fd(), &st).map_err(std::io::Error::from_raw_os_error)?;
        let root = Arc::new(Node {
            fd: root_fd,
            key: (st.st_dev, st.st_ino),
            meta: Mutex::new(meta),
            io: Mutex::new(()),
        });
        let private = open_dir(&private.join("tmp"))?;
        let mut table = Table {
            next: abi::ROOT_ID + 1,
            ..Table::default()
        };
        // The root is never forgotten: its count starts high enough that no
        // FORGET brings it to zero.
        table
            .nodes
            .insert(abi::ROOT_ID, (root.clone(), u64::MAX / 2));
        table.by_key.insert(root.key, abi::ROOT_ID);
        Ok(Fs {
            quota: Quota::new(cap, used, files),
            root,
            private,
            table: Mutex::new(table),
            dirs: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            temp_seq: AtomicU64::new(0),
            no_open: AtomicBool::new(false),
        })
    }

    pub fn node(&self, id: u64) -> R<Arc<Node>> {
        if id == abi::ROOT_ID {
            return Ok(self.root.clone());
        }
        self.table
            .lock()
            .unwrap()
            .nodes
            .get(&id)
            .map(|(node, _)| node.clone())
            .ok_or(libc::ESTALE)
    }

    pub fn forget(&self, id: u64, count: u64) {
        let mut table = self.table.lock().unwrap();
        let gone = match table.nodes.get_mut(&id) {
            Some((_, n)) => {
                *n = n.saturating_sub(count);
                *n == 0
            }
            None => false,
        };
        if gone {
            if let Some((node, _)) = table.nodes.remove(&id) {
                table.by_key.remove(&node.key);
            }
        }
    }

    /// The name [`PRIVATE_DIR`] in the root is the server's own.
    fn hidden(parent: u64, name: &[u8]) -> bool {
        parent == abi::ROOT_ID && name == PRIVATE_NAME
    }

    fn dir_node(&self, id: u64) -> R<Arc<Node>> {
        let node = self.node(id)?;
        if node.kind() != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        Ok(node)
    }

    /// Give the kernel a node for `fd`, the backing object just found or
    /// made under `parent`: the existing one if this inode has a node
    /// already (a hard link), else a new one.
    fn register(&self, fd: OwnedFd, meta: Option<Meta>) -> R<(u64, Attr)> {
        let st = fstat(fd.as_fd())?;
        let key = (st.st_dev, st.st_ino);
        let mut table = self.table.lock().unwrap();
        if let Some(&id) = table.by_key.get(&key) {
            if let Some((node, n)) = table.nodes.get_mut(&id) {
                *n += 1;
                let meta = *node.meta.lock().unwrap();
                return Ok((id, attr_of(&st, &meta)));
            }
        }
        let meta = match meta {
            Some(meta) => meta,
            None => read_meta(fd.as_fd(), &st)?,
        };
        let id = table.next;
        table.next += 1;
        table.by_key.insert(key, id);
        table.nodes.insert(
            id,
            (
                Arc::new(Node {
                    fd,
                    key,
                    meta: Mutex::new(meta),
                    io: Mutex::new(()),
                }),
                1,
            ),
        );
        Ok((id, attr_of(&st, &meta)))
    }

    /// Open what `name` is under `dir` as a node holds it: a directory to
    /// list, a file to read and write.
    fn open_backing(dir: BorrowedFd<'_>, name: &CStr, st: &libc::stat) -> R<OwnedFd> {
        let fd = match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => openat(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?,
            libc::S_IFREG => openat(dir, name, libc::O_RDWR | libc::O_NONBLOCK, 0)?,
            _ => return Err(libc::EIO),
        };
        // The same object that was looked at, not something swapped in.
        let now = fstat(fd.as_fd())?;
        if (now.st_dev, now.st_ino) != (st.st_dev, st.st_ino) {
            return Err(libc::EIO);
        }
        Ok(fd)
    }

    /// `None` is a name that does not exist, which the kernel caches too.
    pub fn lookup(&self, parent: u64, name: &[u8]) -> R<Option<(u64, Attr)>> {
        if Self::hidden(parent, name) {
            return Ok(None);
        }
        let dir = self.dir_node(parent)?;
        let cname = component(name)?;
        let st = match fstatat(dir.fd.as_fd(), &cname) {
            Ok(st) => st,
            Err(libc::ENOENT) => return Ok(None),
            Err(e) => return Err(e),
        };
        let fd = Self::open_backing(dir.fd.as_fd(), &cname, &st)?;
        self.register(fd, None).map(Some)
    }

    /// Make a node under `parent`. The creator owns it, with the parent's
    /// group where the parent is set-group-ID (and a directory inherits that).
    pub fn create(
        &self,
        parent: u64,
        name: &[u8],
        what: NewNode<'_>,
        mode: u32,
        caller: Caller,
    ) -> R<(u64, Attr)> {
        if Self::hidden(parent, name) {
            return Err(libc::EPERM);
        }
        let dir = self.dir_node(parent)?;
        let cname = component(name)?;
        let kind = match &what {
            NewNode::Dir => Kind::Dir,
            NewNode::File => Kind::File,
            NewNode::Symlink(_) => Kind::Symlink,
            NewNode::Special(kind) => *kind,
        };
        let parent_meta = *dir.meta.lock().unwrap();
        let mut meta = Meta {
            kind,
            mode: mode & 0o7777,
            uid: caller.uid,
            gid: caller.gid,
        };
        if parent_meta.mode & libc::S_ISGID != 0 {
            meta.gid = parent_meta.gid;
            if kind == Kind::Dir {
                meta.mode |= libc::S_ISGID;
            }
        }
        if kind == Kind::Whiteout {
            meta.mode = 0;
        }
        let target_len = match &what {
            NewNode::Symlink(target) => target.len() as u64,
            _ => 0,
        };
        let reserved = METADATA_RESERVE + round_up(target_len, u64::from(BLOCK_SIZE));
        if !self.quota.add_file() {
            return Err(libc::ENOSPC);
        }
        if !self.quota.reserve(reserved) {
            self.quota.remove_file();
            return Err(libc::ENOSPC);
        }
        let parent_before = quota::allocated(dir.fd.as_fd()).unwrap_or(0);
        let made = self.make(dir.fd.as_fd(), &cname, &what, &meta);
        let fd = match made {
            Ok(fd) => fd,
            Err(e) => {
                self.quota.settle(reserved, 0);
                self.quota.remove_file();
                return Err(e);
            }
        };
        let grown = quota::allocated(fd.as_fd()).unwrap_or(0) as i64
            + quota::allocated(dir.fd.as_fd()).unwrap_or(0) as i64
            - parent_before as i64;
        self.quota.settle(reserved, grown);
        self.register(fd, Some(meta))
    }

    fn make(
        &self,
        dir: BorrowedFd<'_>,
        name: &CStr,
        what: &NewNode<'_>,
        meta: &Meta,
    ) -> R<OwnedFd> {
        let fd = match what {
            NewNode::Dir => {
                // SAFETY: `name` is NUL-terminated.
                if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                    return Err(errno());
                }
                openat(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
            }
            _ => openat(
                dir,
                name,
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NONBLOCK,
                0o600,
            ),
        };
        let fd = fd?;
        let finish = || -> R<()> {
            // The umask applied to the create; the mode is set outright.
            fchmod(fd.as_fd(), meta.kind.backing_mode())?;
            if let NewNode::Symlink(target) = what {
                write_all_at(fd.as_fd(), target, 0)?;
            }
            write_meta(fd.as_fd(), meta)
        };
        if let Err(e) = finish() {
            let flag = if meta.kind == Kind::Dir {
                libc::AT_REMOVEDIR
            } else {
                0
            };
            // SAFETY: `name` is NUL-terminated.
            unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flag) };
            return Err(e);
        }
        Ok(fd)
    }

    /// `unlink` (`dir` false) or `rmdir` (`dir` true).
    pub fn remove(&self, parent: u64, name: &[u8], dir_wanted: bool) -> R<()> {
        if Self::hidden(parent, name) {
            return Err(libc::EPERM);
        }
        let dir = self.dir_node(parent)?;
        let cname = component(name)?;
        let st = fstatat(dir.fd.as_fd(), &cname)?;
        let is_dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
        if is_dir != dir_wanted {
            return Err(if is_dir { libc::EISDIR } else { libc::ENOTDIR });
        }
        let before = quota::allocated(dir.fd.as_fd()).unwrap_or(0);
        let flag = if is_dir { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: `cname` is NUL-terminated.
        if unsafe { libc::unlinkat(dir.fd.as_raw_fd(), cname.as_ptr(), flag) } != 0 {
            return Err(errno());
        }
        let last = is_dir || st.st_nlink <= 1;
        let freed = if last { st.st_blocks * 512 } else { 0 };
        if last {
            self.quota.remove_file();
        }
        let after = quota::allocated(dir.fd.as_fd()).unwrap_or(0);
        self.quota.settle(0, after as i64 - before as i64 - freed);
        Ok(())
    }

    pub fn rename(
        &self,
        old_parent: u64,
        old_name: &[u8],
        new_parent: u64,
        new_name: &[u8],
        flags: u32,
        caller: Caller,
    ) -> R<()> {
        if Self::hidden(old_parent, old_name) || Self::hidden(new_parent, new_name) {
            return Err(libc::EPERM);
        }
        if flags & !(abi::RENAME_NOREPLACE | abi::RENAME_EXCHANGE | abi::RENAME_WHITEOUT) != 0 {
            return Err(libc::EINVAL);
        }
        let old_dir = self.dir_node(old_parent)?;
        let new_dir = self.dir_node(new_parent)?;
        let old_c = component(old_name)?;
        let new_c = component(new_name)?;
        let dirs_before = quota::allocated(old_dir.fd.as_fd()).unwrap_or(0)
            + quota::allocated(new_dir.fd.as_fd()).unwrap_or(0);
        // What the rename overwrites, if anything, and whether that frees it.
        let freed = if flags & abi::RENAME_EXCHANGE != 0 {
            None
        } else {
            match fstatat(new_dir.fd.as_fd(), &new_c) {
                Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR || st.st_nlink <= 1 => {
                    Some(st.st_blocks * 512)
                }
                _ => None,
            }
        };
        let whiteout = flags & abi::RENAME_WHITEOUT != 0;
        let reserved = if whiteout { METADATA_RESERVE } else { 0 };
        if whiteout {
            if !self.quota.add_file() {
                return Err(libc::ENOSPC);
            }
            if !self.quota.reserve(reserved) {
                self.quota.remove_file();
                return Err(libc::ENOSPC);
            }
        }
        let result = if whiteout {
            self.rename_leaving_whiteout(&old_dir, &old_c, &new_dir, &new_c, flags, caller)
        } else {
            renameat2(
                old_dir.fd.as_fd(),
                &old_c,
                new_dir.fd.as_fd(),
                &new_c,
                flags,
            )
        };
        let dirs_after = quota::allocated(old_dir.fd.as_fd()).unwrap_or(0)
            + quota::allocated(new_dir.fd.as_fd()).unwrap_or(0);
        match result {
            Ok(()) => {
                if freed.is_some() {
                    self.quota.remove_file();
                }
                self.quota.settle(
                    reserved,
                    dirs_after as i64 - dirs_before as i64 - freed.unwrap_or(0),
                );
                Ok(())
            }
            Err(e) => {
                if whiteout {
                    self.quota.remove_file();
                }
                self.quota
                    .settle(reserved, dirs_after as i64 - dirs_before as i64);
                Err(e)
            }
        }
    }

    /// `RENAME_WHITEOUT`: move the entry and leave a whiteout in its place.
    /// The whiteout is made first in the server's private directory and moved
    /// in once the name is free, so a rename cut short leaves a stray file
    /// there (removed at the next start), never in the sandbox's view.
    fn rename_leaving_whiteout(
        &self,
        old_dir: &Node,
        old_c: &CStr,
        new_dir: &Node,
        new_c: &CStr,
        flags: u32,
        caller: Caller,
    ) -> R<()> {
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let temp = CString::new(format!("wh{seq}")).map_err(|_| libc::EINVAL)?;
        let meta = Meta {
            kind: Kind::Whiteout,
            mode: 0,
            uid: caller.uid,
            gid: caller.gid,
        };
        let fd = self.make(
            self.private.as_fd(),
            &temp,
            &NewNode::Special(Kind::Whiteout),
            &meta,
        )?;
        drop(fd);
        let unlink_temp = || {
            // SAFETY: `temp` is NUL-terminated.
            unsafe { libc::unlinkat(self.private.as_raw_fd(), temp.as_ptr(), 0) };
        };
        let moved = renameat2(
            old_dir.fd.as_fd(),
            old_c,
            new_dir.fd.as_fd(),
            new_c,
            flags & abi::RENAME_NOREPLACE,
        );
        if let Err(e) = moved {
            unlink_temp();
            return Err(e);
        }
        if let Err(e) = renameat2(
            self.private.as_fd(),
            &temp,
            old_dir.fd.as_fd(),
            old_c,
            abi::RENAME_NOREPLACE,
        ) {
            unlink_temp();
            // Put the entry back where it was, so the failure changes nothing.
            let _ = renameat2(
                new_dir.fd.as_fd(),
                new_c,
                old_dir.fd.as_fd(),
                old_c,
                abi::RENAME_NOREPLACE,
            );
            return Err(e);
        }
        Ok(())
    }

    pub fn link(&self, target: u64, new_parent: u64, new_name: &[u8]) -> R<(u64, Attr)> {
        if Self::hidden(new_parent, new_name) {
            return Err(libc::EPERM);
        }
        let node = self.node(target)?;
        if node.kind() == Kind::Dir {
            return Err(libc::EPERM);
        }
        let dir = self.dir_node(new_parent)?;
        let cname = component(new_name)?;
        if !self.quota.reserve(METADATA_RESERVE) {
            return Err(libc::ENOSPC);
        }
        let before = quota::allocated(dir.fd.as_fd()).unwrap_or(0);
        let source = proc_fd_path(node.fd.as_raw_fd());
        // SAFETY: both paths are NUL-terminated. Through /proc/self/fd, with
        // AT_SYMLINK_FOLLOW, an unprivileged process can link an open file.
        let rc = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                source.as_ptr(),
                dir.fd.as_raw_fd(),
                cname.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        };
        let after = quota::allocated(dir.fd.as_fd()).unwrap_or(0);
        self.quota
            .settle(METADATA_RESERVE, after as i64 - before as i64);
        if rc != 0 {
            return Err(errno());
        }
        let st = fstatat(dir.fd.as_fd(), &cname)?;
        let fd = Self::open_backing(dir.fd.as_fd(), &cname, &st)?;
        self.register(fd, None)
    }

    pub fn readlink(&self, id: u64) -> R<Vec<u8>> {
        let node = self.node(id)?;
        if node.kind() != Kind::Symlink {
            return Err(libc::EINVAL);
        }
        let st = fstat(node.fd.as_fd())?;
        let len = (st.st_size as usize).min(libc::PATH_MAX as usize);
        let mut buf = vec![0u8; len];
        let n = read_at(node.fd.as_fd(), &mut buf, 0)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// `SETATTR`. Ownership, permissions and set-ID bits are the node's
    /// [`Meta`]; size and times are the backing file's own.
    #[allow(clippy::too_many_arguments)]
    pub fn setattr(
        &self,
        id: u64,
        valid: u32,
        size: u64,
        atime: (u64, u32),
        mtime: (u64, u32),
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> R<Attr> {
        use abi::fattr;
        let node = self.node(id)?;
        let _io = node.io.lock().unwrap();
        if valid & fattr::SIZE != 0 {
            match node.kind() {
                Kind::File => {}
                Kind::Dir => return Err(libc::EISDIR),
                _ => return Err(libc::EINVAL),
            }
            // Growing a file this way allocates nothing (it is sparse), so
            // only what the backing file system really did is counted.
            let before = quota::allocated(node.fd.as_fd()).unwrap_or(0);
            // SAFETY: plain syscall on an open descriptor.
            if unsafe { libc::ftruncate(node.fd.as_raw_fd(), size as libc::off_t) } != 0 {
                return Err(errno());
            }
            let after = quota::allocated(node.fd.as_fd()).unwrap_or(0);
            self.quota.settle(0, after as i64 - before as i64);
        }
        if valid & (fattr::ATIME | fattr::MTIME | fattr::ATIME_NOW | fattr::MTIME_NOW) != 0 {
            let spec = |set: u32, now: u32, (secs, nsecs): (u64, u32)| libc::timespec {
                tv_sec: if valid & set != 0 && valid & now == 0 {
                    secs as libc::time_t
                } else {
                    0
                },
                tv_nsec: if valid & now != 0 {
                    libc::UTIME_NOW
                } else if valid & set != 0 {
                    nsecs as libc::c_long
                } else {
                    libc::UTIME_OMIT
                },
            };
            let times = [
                spec(fattr::ATIME, fattr::ATIME_NOW, atime),
                spec(fattr::MTIME, fattr::MTIME_NOW, mtime),
            ];
            // SAFETY: `times` is two initialised timespecs.
            if unsafe { libc::futimens(node.fd.as_raw_fd(), times.as_ptr()) } != 0 {
                return Err(errno());
            }
        }
        let mut meta = node.meta.lock().unwrap();
        let mut changed = *meta;
        if valid & fattr::MODE != 0 {
            changed.mode = mode & 0o7777;
        }
        let owner_changed = (valid & fattr::UID != 0 && uid != changed.uid)
            || (valid & fattr::GID != 0 && gid != changed.gid);
        if valid & fattr::UID != 0 {
            changed.uid = uid;
        }
        if valid & fattr::GID != 0 {
            changed.gid = gid;
        }
        // chown clears set-ID bits unless the same call sets the mode.
        if (owner_changed && valid & fattr::MODE == 0) || valid & fattr::KILL_SUIDGID != 0 {
            changed.kill_suidgid();
        }
        if changed != *meta {
            write_meta(node.fd.as_fd(), &changed)?;
            *meta = changed;
        }
        let st = fstat(node.fd.as_fd())?;
        Ok(attr_of(&st, &meta))
    }

    pub fn read(&self, id: u64, offset: u64, size: u32) -> R<Vec<u8>> {
        let node = self.node(id)?;
        match node.kind() {
            Kind::File => {}
            Kind::Dir => return Err(libc::EISDIR),
            _ => return Err(libc::EINVAL),
        }
        let mut buf = vec![0u8; size as usize];
        let n = read_at(node.fd.as_fd(), &mut buf, offset)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// `WRITE`: as much as fits under the cap, `ENOSPC` if none does, as on a
    /// disk that fills mid-write.
    pub fn write(&self, id: u64, offset: u64, data: &[u8], kill_suidgid: bool) -> R<u32> {
        let node = self.node(id)?;
        match node.kind() {
            Kind::File => {}
            Kind::Dir => return Err(libc::EISDIR),
            _ => return Err(libc::EINVAL),
        }
        let _io = node.io.lock().unwrap();
        let st = fstat(node.fd.as_fd())?;
        let block = u64::from(BLOCK_SIZE);
        let end = offset.checked_add(data.len() as u64).ok_or(libc::EFBIG)?;
        // Overwriting what is already allocated takes nothing more; anything
        // else may take the data's blocks and one for the file system's own
        // bookkeeping.
        let allocated = st.st_blocks as u64 * 512;
        let overwrite = end <= st.st_size as u64 && allocated >= round_up(st.st_size as u64, block);
        let (reserved, len) = if overwrite || data.is_empty() {
            (0, data.len())
        } else {
            let want = round_up(data.len() as u64, block) + block;
            if self.quota.reserve(want) {
                (want, data.len())
            } else {
                let got = self.quota.reserve_up_to(want, block);
                let fits = got.saturating_sub(block) as usize;
                if fits == 0 {
                    self.quota.settle(got, 0);
                    return Err(libc::ENOSPC);
                }
                (got, fits.min(data.len()))
            }
        };
        let written = write_all_at(node.fd.as_fd(), &data[..len], offset);
        let after = quota::allocated(node.fd.as_fd()).unwrap_or(allocated);
        self.quota.settle(reserved, after as i64 - allocated as i64);
        let written = written?;
        if kill_suidgid {
            let mut meta = node.meta.lock().unwrap();
            let mut changed = *meta;
            changed.kill_suidgid();
            if changed != *meta {
                write_meta(node.fd.as_fd(), &changed)?;
                *meta = changed;
            }
        }
        Ok(written as u32)
    }

    pub fn fallocate(&self, id: u64, offset: u64, length: u64, mode: i32) -> R<()> {
        let node = self.node(id)?;
        if node.kind() != Kind::File {
            return Err(libc::EINVAL);
        }
        let _io = node.io.lock().unwrap();
        let before =
            quota::allocated(node.fd.as_fd()).map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))?;
        let frees = mode & (libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_COLLAPSE_RANGE) != 0;
        let block = u64::from(BLOCK_SIZE);
        let reserved = if frees {
            0
        } else {
            round_up(length, block) + block
        };
        if !self.quota.reserve(reserved) {
            return Err(libc::ENOSPC);
        }
        // SAFETY: plain syscall on an open descriptor.
        let rc = unsafe {
            libc::fallocate(
                node.fd.as_raw_fd(),
                mode,
                offset as libc::off_t,
                length as libc::off_t,
            )
        };
        let err = errno();
        let after = quota::allocated(node.fd.as_fd()).unwrap_or(before);
        self.quota.settle(reserved, after as i64 - before as i64);
        if rc != 0 {
            return Err(err);
        }
        Ok(())
    }

    pub fn fsync(&self, id: u64, datasync: bool) -> R<()> {
        let node = self.node(id)?;
        // SAFETY: plain syscalls on an open descriptor.
        let rc = unsafe {
            if datasync {
                libc::fdatasync(node.fd.as_raw_fd())
            } else {
                libc::fsync(node.fd.as_raw_fd())
            }
        };
        if rc != 0 {
            return Err(errno());
        }
        Ok(())
    }

    pub fn syncfs(&self) -> R<()> {
        // SAFETY: plain syscall on an open descriptor.
        if unsafe { libc::syncfs(self.root.fd.as_raw_fd()) } != 0 {
            return Err(errno());
        }
        Ok(())
    }

    /// `STATFS`: the cap is the disk's size, and what is left of it is free.
    pub fn statfs(&self) -> R<StatFs> {
        let mut vfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `vfs` is filled in full on success.
        if unsafe { libc::fstatvfs(self.root.fd.as_raw_fd(), vfs.as_mut_ptr()) } != 0 {
            return Err(errno());
        }
        // SAFETY: fstatvfs succeeded.
        let vfs = unsafe { vfs.assume_init() };
        let block = u64::from(BLOCK_SIZE);
        let free = self.quota.available() / block;
        let ffree = (self.quota.files_cap().saturating_sub(self.quota.files())).min(vfs.f_ffree);
        Ok(StatFs {
            blocks: self.quota.cap() / block,
            free,
            files: self.quota.files_cap(),
            ffree,
        })
    }

    pub fn setxattr(&self, id: u64, name: &[u8], value: &[u8], flags: i32) -> R<()> {
        let backing = meta::backing_xattr(name).ok_or(libc::ERANGE)?;
        let node = self.node(id)?;
        let _io = node.io.lock().unwrap();
        let reserved = METADATA_RESERVE + round_up(value.len() as u64, u64::from(BLOCK_SIZE));
        if !self.quota.reserve(reserved) {
            return Err(libc::ENOSPC);
        }
        let before = quota::allocated(node.fd.as_fd()).unwrap_or(0);
        let result = fsetxattr(node.fd.as_fd(), &backing, value, flags);
        let after = quota::allocated(node.fd.as_fd()).unwrap_or(before);
        self.quota.settle(reserved, after as i64 - before as i64);
        result
    }

    /// `GETXATTR`: with `size` 0, only how long the value is.
    pub fn getxattr(&self, id: u64, name: &[u8], size: u32) -> R<XattrReply> {
        let backing = meta::backing_xattr(name).ok_or(libc::ENODATA)?;
        let node = self.node(id)?;
        if size == 0 {
            let n = fgetxattr(node.fd.as_fd(), &backing, &mut [])?;
            return Ok(XattrReply::Size(n as u32));
        }
        let mut buf = vec![0u8; size as usize];
        let n = fgetxattr(node.fd.as_fd(), &backing, &mut buf)?;
        buf.truncate(n);
        Ok(XattrReply::Data(buf))
    }

    pub fn listxattr(&self, id: u64, size: u32) -> R<XattrReply> {
        let node = self.node(id)?;
        let mut raw = vec![0u8; 64 * 1024];
        // SAFETY: `raw` is valid for its length.
        let n =
            unsafe { libc::flistxattr(node.fd.as_raw_fd(), raw.as_mut_ptr().cast(), raw.len()) };
        if n < 0 {
            return Err(errno());
        }
        raw.truncate(n as usize);
        let mut list = Vec::new();
        for name in raw.split(|&b| b == 0).filter(|n| !n.is_empty()) {
            if let Some(client) = meta::client_xattr(name) {
                list.extend_from_slice(client);
                list.push(0);
            }
        }
        if size == 0 {
            return Ok(XattrReply::Size(list.len() as u32));
        }
        if list.len() > size as usize {
            return Err(libc::ERANGE);
        }
        Ok(XattrReply::Data(list))
    }

    pub fn removexattr(&self, id: u64, name: &[u8]) -> R<()> {
        let backing = meta::backing_xattr(name).ok_or(libc::ENODATA)?;
        let node = self.node(id)?;
        let _io = node.io.lock().unwrap();
        let c = CString::new(backing).map_err(|_| libc::EINVAL)?;
        let before = quota::allocated(node.fd.as_fd()).unwrap_or(0);
        // SAFETY: `c` is NUL-terminated.
        let rc = unsafe { libc::fremovexattr(node.fd.as_raw_fd(), c.as_ptr()) };
        let err = errno();
        let after = quota::allocated(node.fd.as_fd()).unwrap_or(before);
        self.quota.settle(0, after as i64 - before as i64);
        if rc != 0 {
            return Err(err);
        }
        Ok(())
    }

    pub fn opendir(&self, id: u64) -> R<u64> {
        let node = self.dir_node(id)?;
        let fd = openat(node.fd.as_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.dirs.lock().unwrap().insert(
            fh,
            Arc::new(Mutex::new(DirHandle {
                fd,
                is_root: id == abi::ROOT_ID,
            })),
        );
        Ok(fh)
    }

    pub fn releasedir(&self, fh: u64) {
        self.dirs.lock().unwrap().remove(&fh);
    }

    /// `READDIR`: entries from the cookie `offset` on, as many as fit in
    /// `size` bytes. Each entry's type is what the sandbox sees, which for
    /// a marked backing file means reading its attribute.
    pub fn readdir(&self, fh: u64, offset: u64, size: u32) -> R<Vec<u8>> {
        let handle = self
            .dirs
            .lock()
            .unwrap()
            .get(&fh)
            .cloned()
            .ok_or(libc::EBADF)?;
        let handle = handle.lock().unwrap();
        let fd = handle.fd.as_raw_fd();
        // SAFETY: plain syscall on an open descriptor.
        if unsafe { libc::lseek(fd, offset as libc::off_t, libc::SEEK_SET) } < 0 {
            return Err(errno());
        }
        let limit = size as usize;
        let mut out = abi::Writer::default();
        let mut raw = vec![0u8; limit.clamp(4096, 64 * 1024)];
        'fill: loop {
            // SAFETY: `raw` is valid for its length.
            let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, raw.as_mut_ptr(), raw.len()) };
            if n < 0 {
                return Err(errno());
            }
            if n == 0 {
                break;
            }
            let mut at = 0usize;
            while at < n as usize {
                // struct linux_dirent64: d_ino u64, d_off i64, d_reclen u16,
                // d_type u8, d_name.
                let rec = &raw[at..n as usize];
                if rec.len() < 19 {
                    return Err(libc::EIO);
                }
                let ino = u64::from_ne_bytes(rec[0..8].try_into().unwrap());
                let off = u64::from_ne_bytes(rec[8..16].try_into().unwrap());
                let reclen = u16::from_ne_bytes(rec[16..18].try_into().unwrap()) as usize;
                let d_type = rec[18];
                if reclen < 19 || reclen > rec.len() {
                    return Err(libc::EIO);
                }
                let name_field = &rec[19..reclen];
                let name = &name_field[..name_field
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(name_field.len())];
                at += reclen;
                if handle.is_root && name == PRIVATE_NAME {
                    continue;
                }
                let kind = self.dirent_kind(handle.fd.as_fd(), name, d_type);
                if !abi::dirent(&mut out, limit, ino, off, kind, name) {
                    break 'fill;
                }
            }
        }
        Ok(out.buf)
    }

    fn dirent_kind(&self, dir: BorrowedFd<'_>, name: &[u8], d_type: u8) -> u32 {
        if d_type != libc::DT_REG && d_type != libc::DT_UNKNOWN {
            return u32::from(d_type);
        }
        let Ok(cname) = component(name) else {
            return u32::from(libc::DT_UNKNOWN);
        };
        let Ok(st) = fstatat(dir, &cname) else {
            return u32::from(libc::DT_UNKNOWN);
        };
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            return u32::from(libc::DT_DIR);
        }
        if !meta::is_special(st.st_mode) {
            return u32::from(libc::DT_REG);
        }
        openat(dir, &cname, libc::O_RDONLY | libc::O_NONBLOCK, 0)
            .and_then(|fd| read_meta(fd.as_fd(), &st))
            .map(|meta| meta.kind.dirent_type())
            .unwrap_or(u32::from(libc::DT_UNKNOWN))
    }
}

pub struct StatFs {
    pub blocks: u64,
    pub free: u64,
    pub files: u64,
    pub ffree: u64,
}

pub enum XattrReply {
    Size(u32),
    Data(Vec<u8>),
}

fn proc_fd_path(fd: RawFd) -> CString {
    CString::new(format!("/proc/self/fd/{fd}")).expect("no NUL in a number")
}

fn renameat2(
    old_dir: BorrowedFd<'_>,
    old: &CStr,
    new_dir: BorrowedFd<'_>,
    new: &CStr,
    flags: u32,
) -> R<()> {
    // SAFETY: both names are NUL-terminated; arguments are widened to the
    // syscall's `long`s.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::c_long::from(old_dir.as_raw_fd()),
            old.as_ptr(),
            libc::c_long::from(new_dir.as_raw_fd()),
            new.as_ptr(),
            libc::c_long::from(flags),
        )
    };
    if rc != 0 {
        return Err(errno());
    }
    Ok(())
}

fn read_at(fd: BorrowedFd<'_>, buf: &mut [u8], offset: u64) -> R<usize> {
    let mut done = 0;
    while done < buf.len() {
        // SAFETY: the slice is valid for its length.
        let n = unsafe {
            libc::pread(
                fd.as_raw_fd(),
                buf[done..].as_mut_ptr().cast(),
                buf.len() - done,
                (offset + done as u64) as libc::off_t,
            )
        };
        if n < 0 {
            let e = errno();
            if e == libc::EINTR {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            break;
        }
        done += n as usize;
    }
    Ok(done)
}

fn write_all_at(fd: BorrowedFd<'_>, data: &[u8], offset: u64) -> R<usize> {
    let mut done = 0;
    while done < data.len() {
        // SAFETY: the slice is valid for its length.
        let n = unsafe {
            libc::pwrite(
                fd.as_raw_fd(),
                data[done..].as_ptr().cast(),
                data.len() - done,
                (offset + done as u64) as libc::off_t,
            )
        };
        if n < 0 {
            let e = errno();
            if e == libc::EINTR {
                continue;
            }
            // A short write already made stands, as write(2) reports it.
            if done > 0 {
                break;
            }
            return Err(e);
        }
        done += n as usize;
    }
    Ok(done)
}
