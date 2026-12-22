//! How a node's type, mode and owner are kept on the backing tree.
//!
//! Every backing file belongs to the daemon's own user, which may not own a
//! file on another's behalf. So what the sandbox sees as a file's owner, group
//! and permissions lives in an extended attribute ([`STAT_XATTR`]) on the
//! backing file, and the backing file itself is always the daemon's to read
//! and write (`0600`, directories `0700`). A symbolic link, FIFO, socket or
//! whiteout is a regular backing file too, marked with the sticky bit so a
//! directory listing can tell it from data without reading its attributes,
//! with its type in the attribute and a link's target as its contents. Only
//! regular files and directories can carry `user.` attributes, which is why.
//!
//! The workload's own extended attributes are kept under [`CLIENT_PREFIX`],
//! whatever their namespace (`user.`, `trusted.`, `security.`), so it can
//! neither read nor forge [`STAT_XATTR`]: a name of its own never maps there.

/// The backing attribute holding a node's [`Meta`].
pub const STAT_XATTR: &[u8] = b"user.hv2.stat";
/// Prepended to the workload's attribute names on the backing tree.
pub const CLIENT_PREFIX: &[u8] = b"user.hv2c.";

/// What a backing file stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink,
    Fifo,
    Socket,
    /// overlayfs's whiteout: a character device numbered 0:0.
    Whiteout,
}

impl Kind {
    /// The `S_IFMT` bits reported for it.
    pub fn type_bits(self) -> u32 {
        match self {
            Kind::Dir => libc::S_IFDIR,
            Kind::File => libc::S_IFREG,
            Kind::Symlink => libc::S_IFLNK,
            Kind::Fifo => libc::S_IFIFO,
            Kind::Socket => libc::S_IFSOCK,
            Kind::Whiteout => libc::S_IFCHR,
        }
    }

    /// The `DT_*` a directory listing reports for it.
    pub fn dirent_type(self) -> u32 {
        u32::from(match self {
            Kind::Dir => libc::DT_DIR,
            Kind::File => libc::DT_REG,
            Kind::Symlink => libc::DT_LNK,
            Kind::Fifo => libc::DT_FIFO,
            Kind::Socket => libc::DT_SOCK,
            Kind::Whiteout => libc::DT_CHR,
        })
    }

    /// The kind a client's `mknod` mode asks for, if this server makes it.
    /// Devices other than a whiteout are refused (the kernel refuses them in
    /// a user namespace before they get here; this is the second refusal).
    pub fn from_mknod(mode: u32, rdev: u32) -> Option<Kind> {
        match mode & libc::S_IFMT {
            libc::S_IFREG => Some(Kind::File),
            libc::S_IFIFO => Some(Kind::Fifo),
            libc::S_IFSOCK => Some(Kind::Socket),
            libc::S_IFCHR if rdev == 0 => Some(Kind::Whiteout),
            _ => None,
        }
    }

    /// The backing file's own mode for a node of this kind.
    pub fn backing_mode(self) -> libc::mode_t {
        match self {
            Kind::Dir => 0o700,
            Kind::File => 0o600,
            _ => 0o1600,
        }
    }

    fn code(self) -> u8 {
        match self {
            Kind::Dir => 1,
            Kind::File => 2,
            Kind::Symlink => 3,
            Kind::Fifo => 4,
            Kind::Socket => 5,
            Kind::Whiteout => 6,
        }
    }

    fn from_code(code: u8) -> Option<Kind> {
        Some(match code {
            1 => Kind::Dir,
            2 => Kind::File,
            3 => Kind::Symlink,
            4 => Kind::Fifo,
            5 => Kind::Socket,
            6 => Kind::Whiteout,
            _ => return None,
        })
    }
}

/// Whether a backing regular file stands for something other than data,
/// from its own mode alone (see the module docs).
pub fn is_special(backing_mode: u32) -> bool {
    backing_mode & libc::S_IFMT == libc::S_IFREG && backing_mode & libc::S_ISVTX != 0
}

/// What the sandbox sees of a node beyond its backing file's size and times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub kind: Kind,
    /// Permission bits, set-user-ID, set-group-ID and sticky (`07777`).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

const MAGIC: &[u8; 3] = b"HV2";
const VERSION: u8 = 1;
/// The encoded length: magic, version, kind, 3 padding, mode, uid, gid.
pub const ENCODED_LEN: usize = 20;

impl Meta {
    /// A node made by the daemon itself (the root, `upper/`, `work/`), or one
    /// whose attribute is missing: the sandbox's root owns it, with the modes
    /// `mkdir` and `creat` give under the usual umask.
    pub fn default_for(kind: Kind) -> Meta {
        Meta {
            kind,
            mode: if kind == Kind::Dir { 0o755 } else { 0o644 },
            uid: 0,
            gid: 0,
        }
    }

    pub fn encode(&self) -> [u8; ENCODED_LEN] {
        let mut out = [0u8; ENCODED_LEN];
        out[..3].copy_from_slice(MAGIC);
        out[3] = VERSION;
        out[4] = self.kind.code();
        out[8..12].copy_from_slice(&(self.mode & 0o7777).to_le_bytes());
        out[12..16].copy_from_slice(&self.uid.to_le_bytes());
        out[16..20].copy_from_slice(&self.gid.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Meta> {
        if bytes.len() != ENCODED_LEN || &bytes[..3] != MAGIC || bytes[3] != VERSION {
            return None;
        }
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        Some(Meta {
            kind: Kind::from_code(bytes[4])?,
            mode: word(8) & 0o7777,
            uid: word(12),
            gid: word(16),
        })
    }

    /// The `st_mode` reported for it. A link's permissions are always `0777`,
    /// as Linux reports them.
    pub fn st_mode(&self) -> u32 {
        let perms = if self.kind == Kind::Symlink {
            0o777
        } else {
            self.mode
        };
        self.kind.type_bits() | perms
    }

    /// Clear set-user-ID, and set-group-ID where it means "set on exec" (with
    /// group execute; without it, it marks mandatory locking and stays), as
    /// the kernel does after a write or `chown` by anyone.
    pub fn kill_suidgid(&mut self) {
        if self.kind == Kind::Dir {
            return;
        }
        self.mode &= !libc::S_ISUID;
        if self.mode & libc::S_IXGRP != 0 {
            self.mode &= !libc::S_ISGID;
        }
    }
}

/// The backing name for a client attribute name, or `None` for one that is
/// empty or too long to keep once prefixed.
pub fn backing_xattr(client: &[u8]) -> Option<Vec<u8>> {
    // XATTR_NAME_MAX.
    if client.is_empty() || CLIENT_PREFIX.len() + client.len() > 255 {
        return None;
    }
    let mut name = CLIENT_PREFIX.to_vec();
    name.extend_from_slice(client);
    Some(name)
}

/// The client name for a backing attribute name, or `None` for one of the
/// server's own.
pub fn client_xattr(backing: &[u8]) -> Option<&[u8]> {
    backing
        .strip_prefix(CLIENT_PREFIX)
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_round_trips_and_rejects_anything_else() {
        let meta = Meta {
            kind: Kind::Symlink,
            mode: 0o4755,
            uid: 1000,
            gid: 100,
        };
        assert_eq!(Meta::decode(&meta.encode()), Some(meta));
        assert_eq!(Meta::decode(b"HV2"), None);
        let mut bad = meta.encode();
        bad[4] = 99;
        assert_eq!(Meta::decode(&bad), None);
        bad = meta.encode();
        bad[3] = 2;
        assert_eq!(Meta::decode(&bad), None);
    }

    #[test]
    fn a_whiteout_is_a_zero_device_and_other_devices_are_refused() {
        assert_eq!(Kind::from_mknod(libc::S_IFCHR, 0), Some(Kind::Whiteout));
        assert_eq!(Kind::from_mknod(libc::S_IFCHR, 0x0103), None);
        assert_eq!(Kind::from_mknod(libc::S_IFBLK, 0), None);
        assert_eq!(Kind::from_mknod(libc::S_IFIFO, 0), Some(Kind::Fifo));
        assert_eq!(Kind::from_mknod(libc::S_IFDIR, 0), None);
    }

    #[test]
    fn the_workload_cannot_name_the_servers_own_attribute() {
        // Every client name lands under the prefix, so none is STAT_XATTR.
        for name in [
            &b"user.hv2.stat"[..],
            b"hv2.stat",
            b"trusted.overlay.opaque",
        ] {
            let backing = backing_xattr(name).unwrap();
            assert_ne!(backing, STAT_XATTR);
            assert_eq!(client_xattr(&backing), Some(name));
        }
        assert_eq!(client_xattr(STAT_XATTR), None);
        assert_eq!(backing_xattr(b""), None);
        assert_eq!(backing_xattr(&[b'a'; 250]), None);
    }

    #[test]
    fn suid_comes_off_and_a_locking_sgid_stays() {
        let mut meta = Meta {
            kind: Kind::File,
            mode: 0o6755,
            uid: 0,
            gid: 0,
        };
        meta.kill_suidgid();
        assert_eq!(meta.mode, 0o755);
        meta.mode = 0o2644;
        meta.kill_suidgid();
        assert_eq!(meta.mode, 0o2644);
        let mut dir = Meta::default_for(Kind::Dir);
        dir.mode = 0o2775;
        dir.kill_suidgid();
        assert_eq!(dir.mode, 0o2775);
    }

    #[test]
    fn special_files_are_told_apart_by_the_sticky_bit() {
        assert!(is_special(libc::S_IFREG | 0o1600));
        assert!(!is_special(libc::S_IFREG | 0o600));
        assert!(!is_special(libc::S_IFDIR | 0o1700));
    }
}
