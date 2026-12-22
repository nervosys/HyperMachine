//! A FUSE filesystem that holds a directory to a size, for a process
//! sandbox's writable layer when the daemon has no root.
//!
//! A process sandbox's root is overlayfs: a read-only image below, and above
//! it a writable *upper* directory holding everything the sandbox changes. As
//! root, `ih2-sandboxd` caps that layer with a loop-mounted ext4 image of the
//! cap's size. An ordinary user cannot mount ext4, and none of the file
//! systems a user namespace may mount (tmpfs aside, which is memory) has a
//! size limit. FUSE may be mounted there, and overlayfs takes a FUSE file
//! system as its upper layer provided that file system supports
//! `RENAME_WHITEOUT` and extended attributes. This crate is that file system:
//!
//! - It passes everything through to a directory on the host (the *backing*
//!   tree), counting the blocks each change allocates, and refuses a change
//!   that would take the tree past its cap with `ENOSPC`, at once, as a full
//!   disk would: a write that only partly fits is cut short, as on a disk.
//!   `statfs` reports the cap as the disk's size, so `df` inside shows it.
//! - The server runs in the daemon, outside the sandbox's namespaces, where
//!   the workload cannot reach it; the sandbox only ever sees the mount.
//! - Backing files are all the daemon's own: what the sandbox sees as owners,
//!   permissions and file types is kept in an extended attribute (see
//!   the `meta` module), so a `chown` to any id the sandbox maps works without the
//!   server holding any privilege, and removing a sandbox is removing a
//!   directory.
//!
//! It is one FUSE hop: overlayfs above it is the kernel's own. Stacking two
//! userspace file systems instead (`fuse-overlayfs` over `fuse2fs`, which the
//! kernel's overlayfs refuses as an upper layer for want of
//! `RENAME_WHITEOUT`) measured some 24 times slower at creating small files.
//!
//! Linux only. Elsewhere the crate is empty.

#[cfg(target_os = "linux")]
mod abi;
#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod meta;
#[cfg(target_os = "linux")]
mod quota;
#[cfg(target_os = "linux")]
mod server;

#[cfg(target_os = "linux")]
pub use server::{Mounter, Session};

/// The file system type to mount a [`Session`] with.
pub const FS_TYPE: &str = "fuse.ih2-quotafs";

/// Under the mount point: overlayfs's upper directory and its work directory,
/// which must be on the same file system. Both are made by [`prepare`].
pub const UPPER: &str = "upper";
pub const WORK: &str = "work";

/// Make `backing` ready to serve: it and its `upper/` and `work/`.
#[cfg(target_os = "linux")]
pub fn prepare(backing: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(backing.join(UPPER))?;
    builder.create(backing.join(WORK))
}
