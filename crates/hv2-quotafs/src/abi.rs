//! The FUSE kernel ABI (`include/uapi/linux/fuse.h`), as much of it as this
//! server speaks.
//!
//! Requests are parsed field by field out of the bytes `/dev/fuse` returned,
//! and replies built the same way, rather than by casting buffers to `repr(C)`
//! structs: the input is the kernel's, but it describes what a sandboxed
//! workload asked for, and a short or odd request must fail as `EINVAL`, never
//! read past the buffer. Byte order is the host's, as the kernel writes it.

/// The protocol major version this server speaks.
pub const KERNEL_VERSION: u32 = 7;
/// The oldest minor version accepted (Linux 5.4).
pub const MIN_MINOR: u32 = 31;
/// The newest minor version replied with. Nothing past it is used, and the
/// kernel speaks the older version to a server that asks for it.
pub const MAX_MINOR: u32 = 34;

/// The root's node id, fixed by the protocol.
pub const ROOT_ID: u64 = 1;

pub mod opcode {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const SETXATTR: u32 = 21;
    pub const GETXATTR: u32 = 22;
    pub const LISTXATTR: u32 = 23;
    pub const REMOVEXATTR: u32 = 24;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const INTERRUPT: u32 = 36;
    pub const CREATE: u32 = 35;
    pub const DESTROY: u32 = 38;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const RENAME2: u32 = 45;
    pub const SYNCFS: u32 = 50;
}

/// `fuse_init_in.flags` / `fuse_init_out.flags` bits.
pub mod init {
    pub const ASYNC_READ: u32 = 1 << 0;
    pub const BIG_WRITES: u32 = 1 << 5;
    pub const NO_OPEN_SUPPORT: u32 = 1 << 17;
    pub const PARALLEL_DIROPS: u32 = 1 << 18;
    pub const MAX_PAGES: u32 = 1 << 22;
    pub const CACHE_SYMLINKS: u32 = 1 << 23;
    pub const HANDLE_KILLPRIV_V2: u32 = 1 << 28;
}

/// `fuse_setattr_in.valid` bits.
pub mod fattr {
    pub const MODE: u32 = 1 << 0;
    pub const UID: u32 = 1 << 1;
    pub const GID: u32 = 1 << 2;
    pub const SIZE: u32 = 1 << 3;
    pub const ATIME: u32 = 1 << 4;
    pub const MTIME: u32 = 1 << 5;
    pub const ATIME_NOW: u32 = 1 << 7;
    pub const MTIME_NOW: u32 = 1 << 8;
    pub const KILL_SUIDGID: u32 = 1 << 11;
}

/// `fuse_write_in.write_flags`: the writer is not privileged, so set-user-ID
/// and set-group-ID come off (the server's job under `HANDLE_KILLPRIV_V2`).
pub const WRITE_KILL_SUIDGID: u32 = 1 << 2;

/// `renameat2` flags.
pub const RENAME_NOREPLACE: u32 = 1 << 0;
pub const RENAME_EXCHANGE: u32 = 1 << 1;
pub const RENAME_WHITEOUT: u32 = 1 << 2;

/// `struct fuse_in_header`.
pub const IN_HEADER_LEN: usize = 40;
/// `struct fuse_out_header`.
pub const OUT_HEADER_LEN: usize = 16;

/// The fixed part of every request.
#[derive(Debug, Clone, Copy)]
pub struct InHeader {
    pub len: u32,
    pub opcode: u32,
    pub unique: u64,
    pub nodeid: u64,
    pub uid: u32,
    pub gid: u32,
}

impl InHeader {
    pub fn parse(buf: &[u8]) -> Option<Self> {
        let mut r = Reader::new(buf.get(..IN_HEADER_LEN)?);
        let len = r.u32()?;
        let opcode = r.u32()?;
        let unique = r.u64()?;
        let nodeid = r.u64()?;
        let uid = r.u32()?;
        let gid = r.u32()?;
        Some(Self {
            len,
            opcode,
            unique,
            nodeid,
            uid,
            gid,
        })
    }
}

/// Reads a request's arguments in order, refusing to run past their end.
pub struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.buf.len() < n {
            return None;
        }
        let (head, rest) = self.buf.split_at(n);
        self.buf = rest;
        Some(head)
    }

    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_ne_bytes(self.bytes(4)?.try_into().ok()?))
    }

    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_ne_bytes(self.bytes(8)?.try_into().ok()?))
    }

    /// A NUL-terminated name, without its NUL.
    pub fn name(&mut self) -> Option<&'a [u8]> {
        let end = self.buf.iter().position(|&b| b == 0)?;
        let name = &self.buf[..end];
        self.buf = &self.buf[end + 1..];
        Some(name)
    }
}

/// Builds a reply's body.
#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(v);
        self
    }

    pub fn zeros(&mut self, n: usize) -> &mut Self {
        self.buf.resize(self.buf.len() + n, 0);
        self
    }
}

/// `struct fuse_attr`, as reported for a node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: (i64, u32),
    pub mtime: (i64, u32),
    pub ctime: (i64, u32),
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
}

/// The size of a block as reported to the kernel, and the unit `statfs`
/// counts in.
pub const BLOCK_SIZE: u32 = 4096;

impl Attr {
    /// `struct fuse_attr`: 88 bytes.
    pub fn write(&self, w: &mut Writer) {
        w.u64(self.ino)
            .u64(self.size)
            .u64(self.blocks)
            .u64(self.atime.0 as u64)
            .u64(self.mtime.0 as u64)
            .u64(self.ctime.0 as u64)
            .u32(self.atime.1)
            .u32(self.mtime.1)
            .u32(self.ctime.1)
            .u32(self.mode)
            .u32(self.nlink)
            .u32(self.uid)
            .u32(self.gid)
            .u32(self.rdev)
            .u32(BLOCK_SIZE)
            .u32(0);
    }
}

/// How long the kernel may trust an answer, in seconds. Nothing but this
/// server changes the tree under it while it is mounted, so names, negative
/// names included, and attributes stay true until it says otherwise.
pub const VALID_SECS: u64 = 3600;

/// `struct fuse_entry_out`: 128 bytes. A `nodeid` of 0 is a negative entry,
/// which the kernel caches for as long as a positive one.
pub fn entry_out(w: &mut Writer, nodeid: u64, attr: &Attr) {
    w.u64(nodeid)
        .u64(0)
        .u64(VALID_SECS)
        .u64(VALID_SECS)
        .u32(0)
        .u32(0);
    attr.write(w);
}

/// `struct fuse_attr_out`: 104 bytes.
pub fn attr_out(w: &mut Writer, attr: &Attr) {
    w.u64(VALID_SECS).u32(0).u32(0);
    attr.write(w);
}

/// `struct fuse_open_out`: 16 bytes.
pub fn open_out(w: &mut Writer, fh: u64) {
    w.u64(fh).u32(0).i32(0);
}

/// `struct fuse_dirent`'s fixed part.
pub const DIRENT_LEN: usize = 24;

/// Append one `struct fuse_dirent` if it fits in `limit` bytes in all;
/// returns whether it did.
pub fn dirent(w: &mut Writer, limit: usize, ino: u64, off: u64, kind: u32, name: &[u8]) -> bool {
    let len = DIRENT_LEN + name.len();
    let padded = (len + 7) & !7;
    if w.buf.len() + padded > limit {
        return false;
    }
    w.u64(ino)
        .u64(off)
        .u32(name.len() as u32)
        .u32(kind)
        .bytes(name)
        .zeros(padded - len);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_have_the_kernels_sizes() {
        let attr = Attr::default();
        let mut w = Writer::default();
        attr.write(&mut w);
        assert_eq!(w.buf.len(), 88);
        let mut w = Writer::default();
        entry_out(&mut w, 2, &attr);
        assert_eq!(w.buf.len(), 128);
        let mut w = Writer::default();
        attr_out(&mut w, &attr);
        assert_eq!(w.buf.len(), 104);
        let mut w = Writer::default();
        open_out(&mut w, 0);
        assert_eq!(w.buf.len(), 16);
    }

    #[test]
    fn a_dirent_is_padded_to_eight_and_refused_past_the_limit() {
        let mut w = Writer::default();
        assert!(dirent(&mut w, 4096, 5, 1, 4, b"abc"));
        assert_eq!(w.buf.len(), 32);
        assert!(!dirent(&mut w, 40, 6, 2, 8, b"x"));
        assert_eq!(w.buf.len(), 32);
    }

    #[test]
    fn a_short_request_is_refused_not_overread() {
        let mut r = Reader::new(&[1, 2, 3]);
        assert_eq!(r.u32(), None);
        let mut r = Reader::new(b"name-without-nul");
        assert_eq!(r.name(), None);
        let mut r = Reader::new(b"a\0b\0");
        assert_eq!(r.name(), Some(&b"a"[..]));
        assert_eq!(r.name(), Some(&b"b"[..]));
        assert_eq!(r.name(), None);
        assert!(InHeader::parse(&[0; 39]).is_none());
        assert!(InHeader::parse(&[0; 40]).is_some());
    }
}
