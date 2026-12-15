//! How much of its cap a tree uses, kept as it changes.
//!
//! Usage is allocated bytes (`st_blocks * 512`), as `du` counts them: a sparse
//! file counts what it holds, and a file with several names counts once. An
//! operation that may allocate first *reserves* the most it could take, and is
//! refused with `ENOSPC` if that does not fit; afterwards it *settles* by what
//! the backing files actually grew or shrank, measured with `fstat`. So the
//! tree never goes past the cap by more than the file system's own rounding
//! of one operation, and nothing is counted twice or lost.

use std::collections::HashSet;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// What one directory entry, inode or extended attribute block can take: an
/// operation that adds a name reserves this much.
pub const METADATA_RESERVE: u64 = 8192;

/// Bytes of cap per file allowed, as the root path's ext4 image is laid out
/// (an inode per 16 KiB): an empty file allocates no blocks, so without a
/// count of its own a workload could make files until the host's file system
/// ran out of inodes.
pub const BYTES_PER_FILE: u64 = 16 * 1024;

pub struct Quota {
    cap: u64,
    used: AtomicU64,
    files_cap: u64,
    files: AtomicU64,
}

impl Quota {
    pub fn new(cap: u64, used: u64, files: u64) -> Self {
        Self {
            cap,
            used: AtomicU64::new(used),
            files_cap: (cap / BYTES_PER_FILE).max(16),
            files: AtomicU64::new(files),
        }
    }

    pub fn files_cap(&self) -> u64 {
        self.files_cap
    }

    pub fn files(&self) -> u64 {
        self.files.load(Ordering::Relaxed)
    }

    /// Count one more file if the count allows it.
    pub fn add_file(&self) -> bool {
        let mut current = self.files.load(Ordering::Acquire);
        loop {
            if current >= self.files_cap {
                return false;
            }
            match self.files.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// A file is gone.
    pub fn remove_file(&self) {
        let mut current = self.files.load(Ordering::Acquire);
        while current > 0 {
            match self.files.compare_exchange_weak(
                current,
                current - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    pub fn cap(&self) -> u64 {
        self.cap
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// What is left, never negative.
    pub fn available(&self) -> u64 {
        self.cap.saturating_sub(self.used())
    }

    /// Change `used` by `f`, atomically; `f` returning `None` changes nothing.
    fn update(&self, mut f: impl FnMut(u64) -> Option<u64>) -> bool {
        let mut current = self.used.load(Ordering::Acquire);
        loop {
            let Some(next) = f(current) else {
                return false;
            };
            match self.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Take `bytes` if they fit; `false` (and nothing taken) if they do not.
    pub fn reserve(&self, bytes: u64) -> bool {
        self.update(|used| used.checked_add(bytes).filter(|&total| total <= self.cap))
    }

    /// Take up to `want` bytes, as many as fit, rounded down to `unit`;
    /// returns how many were taken (possibly 0).
    pub fn reserve_up_to(&self, want: u64, unit: u64) -> u64 {
        let mut taken = 0;
        self.update(|used| {
            let room = self.cap.saturating_sub(used).min(want);
            taken = room - room % unit.max(1);
            Some(used + taken)
        });
        taken
    }

    /// Replace a reservation of `reserved` bytes with what actually changed,
    /// `delta` (which may be negative: a truncate or unlink frees space).
    pub fn settle(&self, reserved: u64, delta: i64) {
        self.update(|used| {
            let without = used.saturating_sub(reserved);
            Some(if delta >= 0 {
                without.saturating_add(delta as u64)
            } else {
                without.saturating_sub(delta.unsigned_abs())
            })
        });
    }
}

/// Allocated bytes of the open file `fd`.
pub fn allocated(fd: BorrowedFd<'_>) -> std::io::Result<u64> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open for the duration and `st` is written in full on
    // success.
    if unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fstat succeeded.
    let st = unsafe { st.assume_init() };
    Ok(st.st_blocks as u64 * 512)
}

/// Allocated bytes of everything under `root`, itself included, and how many
/// files (inodes) that is, each inode once. Symbolic links are not followed
/// (there are none in a tree this server made), and a directory that cannot
/// be read fails the whole count rather than leaving part of the tree
/// uncounted.
pub fn scan(root: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let mut seen = HashSet::new();
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let meta = std::fs::symlink_metadata(&dir)?;
        if seen.insert((meta.dev(), meta.ino())) {
            total += meta.blocks() * 512;
        }
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else if seen.insert((meta.dev(), meta.ino())) {
                total += meta.blocks() * 512;
            }
        }
    }
    Ok((total, seen.len() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reservation_that_does_not_fit_takes_nothing() {
        let q = Quota::new(10_000, 2_000, 0);
        assert!(q.reserve(8_000));
        assert_eq!(q.used(), 10_000);
        assert!(!q.reserve(1));
        assert_eq!(q.used(), 10_000);
        q.settle(8_000, 4_096);
        assert_eq!(q.used(), 6_096);
    }

    #[test]
    fn a_partial_reservation_takes_whole_units_of_what_is_left() {
        let q = Quota::new(10_000, 1_000, 0);
        assert_eq!(q.reserve_up_to(100_000, 4_096), 8_192);
        assert_eq!(q.used(), 9_192);
        assert_eq!(q.reserve_up_to(100_000, 4_096), 0);
        q.settle(8_192, -1_000);
        assert_eq!(q.used(), 0);
    }

    #[test]
    fn settling_never_wraps_below_zero_or_past_u64() {
        let q = Quota::new(u64::MAX, 10, 0);
        q.settle(0, -100);
        assert_eq!(q.used(), 0);
        q.settle(0, i64::MAX);
        q.settle(0, i64::MAX);
        q.settle(0, i64::MAX);
        assert_eq!(q.used(), u64::MAX);
    }

    #[test]
    fn files_are_counted_up_to_one_per_16_kib_of_cap() {
        let q = Quota::new(64 * 1024, 0, 3);
        // At least 16 however small the cap.
        assert_eq!(q.files_cap(), 16);
        let q = Quota::new(160 * 1024, 0, 8);
        assert_eq!(q.files_cap(), 16);
        let q = Quota::new(320 * 1024, 0, 18);
        assert_eq!(q.files_cap(), 20);
        assert!(q.add_file() && q.add_file());
        assert!(!q.add_file());
        q.remove_file();
        assert!(q.add_file());
        let q = Quota::new(1 << 20, 0, 0);
        q.remove_file();
        assert_eq!(q.files(), 0);
    }

    #[test]
    fn a_scan_counts_a_hard_link_once() {
        let dir = std::env::temp_dir().join(format!("hv2-quotafs-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/a"), vec![7u8; 64 * 1024]).unwrap();
        let once = scan(&dir).unwrap();
        std::fs::hard_link(dir.join("sub/a"), dir.join("b")).unwrap();
        assert_eq!(scan(&dir).unwrap(), once);
        assert!(once.0 >= 64 * 1024);
        // The root, sub/ and a.
        assert_eq!(once.1, 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
