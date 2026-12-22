//! Guest memory a snapshot names by file instead of storing.
//!
//! A boot module is mapped into guest RAM from its file on KVM (see
//! `KvmVm::map_file_into_guest`), and an inference guest's module is its model:
//! hundreds of megabytes the guest reads and never writes. A memory image that
//! copies those pages makes every template a copy of the model -- on disk, in
//! the time `sync_data` takes to write it, and in the page cache, where two
//! templates booted from one model file share nothing. A [`FileRange`] says
//! instead "these pages are this file's first bytes", and a restore maps the
//! file there again, as the boot did.
//!
//! What a guest *has* written in such a range is still the guest's: those
//! pages are stored in the image as usual and listed as the range's
//! [`FileRange::overlay`], which a restore lays over the file once it is
//! mapped.
//!
//! The file is checked before it is used. Its SHA-256 is recorded when the
//! snapshot is taken and compared when it is restored, so a model that has
//! been replaced in the meantime is refused, not given to a guest whose
//! parsed tensor table describes another file. The check also means a
//! snapshot header cannot be used to read an arbitrary host file into a
//! guest: the path is only honoured for a file whose digest the header's
//! writer already knew. Hashing a model takes a pass over it, so a digest is
//! computed once per process for each file identity -- device, inode, size,
//! modification time -- and reused while that identity holds.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use ic_core::traits::Digest;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// The page size file ranges are counted in.
pub const PAGE: u64 = 4096;

/// More overlay runs than this and a range is not worth referencing: the
/// guest has written all over it, and the file mapping would be shredded
/// into that many pieces. Its pages are stored in the image instead.
pub const MAX_OVERLAY_RUNS: usize = 1024;

/// Guest pages that are a file's leading bytes, except where the guest wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRange {
    /// Guest-physical address of the first page: page-aligned.
    pub guest_addr: u64,
    /// How many of the file's bytes the range holds, from offset 0. The range
    /// covers whole pages; the rest of the last page reads as zero, as a
    /// mapping past the end of a file does.
    pub len: u64,
    /// The file, by absolute path.
    pub path: PathBuf,
    /// Lowercase hex SHA-256 of the file's first `len` bytes.
    pub sha256: String,
    /// Guest-physical (address, length) runs of pages the guest wrote, whole
    /// pages, inside the range: stored in the memory image, laid over the
    /// file on restore.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlay: Vec<(u64, u64)>,
}

impl FileRange {
    /// The bytes of guest memory the range covers: `len`, in whole pages.
    #[must_use]
    pub fn mapped_len(&self) -> u64 {
        self.len.div_ceil(PAGE) * PAGE
    }

    /// Whether the page at `gpa` is the file's, and so left out of an image:
    /// inside the range and not in its overlay.
    #[must_use]
    pub fn holds(&self, gpa: u64) -> bool {
        gpa >= self.guest_addr
            && gpa - self.guest_addr < self.mapped_len()
            && !self
                .overlay
                .iter()
                .any(|&(start, len)| gpa >= start && gpa - start < len)
    }

    /// Check the shape a header gives: page-aligned, nonempty, the overlay
    /// inside the range and page-aligned, and a digest that could be one.
    ///
    /// # Errors
    ///
    /// Whatever is wrong with it.
    pub fn validate(&self) -> Result<()> {
        let bad = |what: &str| {
            Err(Error::InvalidState(format!(
                "a snapshot's file range at {:#x} ({}): {what}",
                self.guest_addr,
                self.path.display()
            )))
        };
        if self.len == 0 || !self.guest_addr.is_multiple_of(PAGE) {
            return bad("empty or not page-aligned");
        }
        if self.guest_addr.checked_add(self.mapped_len()).is_none() {
            return bad("past the end of the address space");
        }
        if !self.path.is_absolute() {
            return bad("the path is not absolute");
        }
        if self.sha256.len() != 64 || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return bad("the digest is not a SHA-256");
        }
        if self.overlay.len() > MAX_OVERLAY_RUNS {
            return bad("too many overlay runs");
        }
        for &(start, len) in &self.overlay {
            let inside = start >= self.guest_addr
                && len > 0
                && start.is_multiple_of(PAGE)
                && len.is_multiple_of(PAGE)
                && start
                    .checked_add(len)
                    .is_some_and(|end| end <= self.guest_addr + self.mapped_len());
            if !inside {
                return bad("an overlay run lies outside it");
            }
        }
        Ok(())
    }
}

/// Runs of set bits in `written`, one bit per page from `base`, as
/// guest-physical (address, length) pairs.
#[must_use]
pub fn runs(base: u64, written: &super::file::PageMap) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for index in 0..written.pages() {
        if !written.contains(index) {
            continue;
        }
        let gpa = base + index * PAGE;
        match out.last_mut() {
            Some((start, len)) if *start + *len == gpa => *len += PAGE,
            _ => out.push((gpa, PAGE)),
        }
    }
    out
}

/// What makes two opens of a path the same file, for as long as nobody
/// rewrites it in place and resets its modification time.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    modified_ns: i128,
    len: u64,
}

fn identity(file: &std::fs::File, len: u64) -> Option<Identity> {
    let meta = file.metadata().ok()?;
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    // No inode to go by: never cached, so always hashed.
    #[cfg(not(unix))]
    return {
        let _ = (meta, len);
        None
    };
    #[cfg(unix)]
    {
        let modified = meta.modified().ok()?;
        let modified_ns = match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => after.as_nanos() as i128,
            Err(before) => -(before.duration().as_nanos() as i128),
        };
        Some(Identity {
            device,
            inode,
            size: meta.len(),
            modified_ns,
            len,
        })
    }
}

fn known() -> &'static Mutex<HashMap<Identity, String>> {
    static KNOWN: OnceLock<Mutex<HashMap<Identity, String>>> = OnceLock::new();
    KNOWN.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Drop whatever of `file` the page cache holds and nothing maps, once per
/// process for each identity the file has had.
///
/// A file written by an ordinary copy or download is cached in the 4 KiB
/// folios its writes made, and a guest mapping of it runs on 4 KiB pages for
/// as long as they stay, however its mapping is advised: measured on a
/// restored inference guest whose model came from a fresh copy, 156,810
/// 4 KiB KVM mappings and 32 of 2 MiB, against 322 of 2 MiB once the cache
/// was dropped and read back through a huge-page mapping. The same reason
/// a snapshot's memory image is dropped after it is written.
///
/// Pages some process maps stay where they are, so this is safe beside
/// running guests; at worst a page nobody maps is read again.
pub fn settle(file: &std::fs::File) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        static SETTLED: OnceLock<Mutex<std::collections::HashSet<Identity>>> = OnceLock::new();
        let Some(id) = identity(file, 0) else {
            return;
        };
        let first = SETTLED
            .get_or_init(|| Mutex::new(std::collections::HashSet::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id);
        if first {
            // Dirty pages are not dropped, and a model copied or downloaded
            // moments ago is all dirty: measured, a clone restored right
            // after a fresh copy still ran on 123,447 4 KiB mappings. Written
            // back first, they go. Free for a file at rest; best-effort.
            let _ = file.sync_data();
            // SAFETY: advice on an open descriptor, with no memory involved.
            unsafe {
                libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = file;
}

/// Lowercase hex SHA-256 of `file`'s first `len` bytes, hashed once per
/// process for each identity the file has had.
///
/// # Errors
///
/// The file is shorter than `len`, or cannot be read.
pub fn digest(file: &std::fs::File, len: u64, path: &Path) -> Result<String> {
    let size = file
        .metadata()
        .map_err(|e| Error::Config(format!("reading {}'s size: {e}", path.display())))?
        .len();
    if size < len {
        return Err(Error::Config(format!(
            "{} is {size} bytes, and the snapshot needs its first {len}",
            path.display()
        )));
    }
    let id = identity(file, len);
    // Held while hashing, so guests restored together from one template
    // hash its model once between them, not once each.
    let mut known = known().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hex) = id.as_ref().and_then(|id| known.get(id)) {
        return Ok(hex.clone());
    }
    let mut hasher = <ic_hash::Sha256 as Digest>::new();
    if len > 0 {
        // Through a mapping advised for huge pages, after `settle`: the
        // hash is the first read of a model a restore is about to map, and
        // this way it leaves the page cache in the 2 MiB folios the guest's
        // own mapping can use, where a `read` would leave smaller ones.
        settle(file);
        // SAFETY: a read-only private mapping, dropped before this returns;
        // the file must not be truncated meanwhile, the contract every
        // mapped module and memory image already has.
        let map = unsafe { memmap2::MmapOptions::new().len(len as usize).map(file) }
            .map_err(|e| Error::Config(format!("mapping {}: {e}", path.display())))?;
        #[cfg(target_os = "linux")]
        let _ = map.advise(memmap2::Advice::HugePage);
        for chunk in map.chunks(1 << 20) {
            hasher.update(chunk);
        }
    }
    let hex: String = hasher
        .finalize()
        .map_err(|e| Error::Config(format!("hashing {}: {e}", path.display())))?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if let Some(id) = id {
        known.insert(id, hex.clone());
    }
    Ok(hex)
}

/// Open `range`'s file and check it is the one the snapshot was taken with.
///
/// # Errors
///
/// The range is malformed, the file is missing or not a regular file, or its
/// leading bytes are not the ones recorded.
pub fn open_checked(range: &FileRange) -> Result<std::fs::File> {
    range.validate()?;
    let file = std::fs::File::open(&range.path).map_err(|e| {
        Error::Config(format!(
            "opening {}, which the snapshot maps at {:#x}: {e}",
            range.path.display(),
            range.guest_addr
        ))
    })?;
    let regular = file.metadata().map(|m| m.is_file()).unwrap_or(false);
    if !regular {
        return Err(Error::Config(format!(
            "{} is not a regular file",
            range.path.display()
        )));
    }
    let hex = digest(&file, range.len, &range.path)?;
    if hex != range.sha256 {
        return Err(Error::Config(format!(
            "{} has changed since the snapshot was taken: its first {} bytes hash to {hex}, \
             and the snapshot recorded {}",
            range.path.display(),
            range.len,
            range.sha256
        )));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(dir: &Path, bytes: &[u8]) -> FileRange {
        let path = dir.join("module.bin");
        std::fs::write(&path, bytes).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        FileRange {
            guest_addr: 0x20_0000,
            len: bytes.len() as u64,
            sha256: digest(&file, bytes.len() as u64, &path).unwrap(),
            path,
            overlay: Vec::new(),
        }
    }

    #[test]
    fn a_range_holds_its_pages_except_the_overlay() {
        let r = FileRange {
            guest_addr: 0x10_0000,
            len: 3 * PAGE + 1,
            path: PathBuf::from(if cfg!(windows) { "C:/m" } else { "/m" }),
            sha256: "0".repeat(64),
            overlay: vec![(0x10_1000, PAGE)],
        };
        assert_eq!(r.mapped_len(), 4 * PAGE);
        assert!(r.holds(0x10_0000));
        assert!(!r.holds(0x10_1000), "written by the guest");
        assert!(r.holds(0x10_3000), "the partial last page is the range's");
        assert!(!r.holds(0x10_4000));
        assert!(!r.holds(0x0F_F000));
        r.validate().unwrap();
    }

    #[test]
    fn a_malformed_range_is_refused() {
        let good = FileRange {
            guest_addr: 0x10_0000,
            len: 2 * PAGE,
            path: PathBuf::from(if cfg!(windows) { "C:/m" } else { "/m" }),
            sha256: "a".repeat(64),
            overlay: Vec::new(),
        };
        good.validate().unwrap();
        let cases = [
            FileRange {
                guest_addr: 0x10_0001,
                ..good.clone()
            },
            FileRange {
                len: 0,
                ..good.clone()
            },
            FileRange {
                path: PathBuf::from("relative"),
                ..good.clone()
            },
            FileRange {
                sha256: "zz".into(),
                ..good.clone()
            },
            FileRange {
                overlay: vec![(0x10_2000, PAGE)],
                ..good.clone()
            },
            FileRange {
                overlay: vec![(0x10_0800, PAGE)],
                ..good.clone()
            },
            FileRange {
                guest_addr: u64::MAX - PAGE + 1,
                ..good.clone()
            },
        ];
        for case in cases {
            assert!(case.validate().is_err(), "{case:?}");
        }
    }

    #[test]
    fn runs_join_adjacent_pages() {
        let mut map = super::super::file::PageMap::empty(8);
        for i in [0, 1, 2, 5, 7] {
            map.set(i);
        }
        assert_eq!(
            runs(0x1000, &map),
            vec![(0x1000, 3 * PAGE), (0x6000, PAGE), (0x8000, PAGE)]
        );
        assert!(runs(0, &super::super::file::PageMap::empty(4)).is_empty());
    }

    #[test]
    fn the_file_a_snapshot_names_is_checked() {
        let dir = tempfile::tempdir().unwrap();
        let bytes: Vec<u8> = (0..10_000u32).map(|i| (i * 7) as u8).collect();
        let r = range(dir.path(), &bytes);
        open_checked(&r).unwrap();

        // Replaced by a new file of the same size: a different identity, so
        // hashed again, and refused.
        let mut other = bytes.clone();
        other[9_999] ^= 1;
        let replacement = dir.path().join("new.bin");
        std::fs::write(&replacement, &other).unwrap();
        std::fs::rename(&replacement, &r.path).unwrap();
        let err = open_checked(&r).unwrap_err().to_string();
        assert!(err.contains("has changed"), "{err}");

        // Shorter than the range.
        std::fs::write(&r.path, &bytes[..100]).unwrap();
        assert!(open_checked(&r).is_err());

        // Only the first `len` bytes count: appending to the file is fine.
        let mut longer = bytes.clone();
        longer.extend_from_slice(b"appended");
        std::fs::write(&replacement, &longer).unwrap();
        std::fs::rename(&replacement, &r.path).unwrap();
        open_checked(&r).unwrap();

        // A directory is not a module.
        let mut not_a_file = r.clone();
        not_a_file.path = dir.path().to_path_buf();
        assert!(open_checked(&not_a_file).is_err());
    }
}
