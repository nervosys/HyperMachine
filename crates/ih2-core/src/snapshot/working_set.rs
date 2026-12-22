//! A snapshot's working set, kept beside it so it is found once.
//!
//! The pages a guest restored from a snapshot touches first are worth mapping
//! before it runs ([`crate::vm::VM::launch_from_snapshot_prefaulted`]). Finding
//! them means restoring one guest, giving it the first job, and reading back
//! what it touched ([`crate::vm::VM::touched_ranges`]) -- seconds of work for
//! an inference guest. That cost belongs to the snapshot, not to each launch
//! of a fleet from it, so this module saves the answer next to the snapshot
//! file and every later launch reads it.
//!
//! # The file
//!
//! `<snapshot>.working-set`, JSON: the SHA-256 of the snapshot's magic,
//! version, length and header bytes, and the ranges as (address, length)
//! pairs. The header holds every vCPU's registers at the moment it was
//! taken, so two snapshots never share a digest, and a snapshot copied to
//! another host or touched by a backup keeps its own.
//!
//! # Guardrails
//!
//! - **A stale file is ignored, not used.** If the snapshot was retaken, its
//!   header digest no longer matches and [`load`] returns `None`, so the
//!   caller finds the working set again. Prefaulting another snapshot's
//!   pages would not break a guest, only waste the time it was meant to save,
//!   but a silent waste is still a wrong answer.
//! - **Ranges are checked against the snapshot's own regions.** A range that
//!   is unaligned, overflows, or falls outside the writable guest memory the
//!   header describes makes the whole file an error. It came from disk, and a
//!   file someone edited is not trusted to name guest memory.
//! - **Saving is atomic.** The file is written beside its final name and
//!   renamed into place, so a reader sees the old working set or the new one,
//!   never half of either.

use std::io::Read;
use std::path::{Path, PathBuf};

use ic_core::traits::Digest;
use serde::{Deserialize, Serialize};

use super::file::{Header, PAGE_SIZE};
use crate::{Error, Result};

/// What the file holds.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    /// Hex SHA-256 of the snapshot's magic, version, length and header.
    snapshot_header_sha256: String,
    /// Guest-physical (address, length) ranges, page-aligned.
    ranges: Vec<(u64, u64)>,
}

/// Where the working set of the snapshot at `snapshot` is kept.
#[must_use]
pub fn path_for(snapshot: &Path) -> PathBuf {
    let mut name = snapshot.as_os_str().to_owned();
    name.push(".working-set");
    PathBuf::from(name)
}

/// Save `ranges` as the working set of the snapshot at `snapshot`, replacing
/// any it had.
///
/// # Errors
///
/// The snapshot cannot be read, a range does not fit its memory, or the file
/// cannot be written.
pub fn save(snapshot: &Path, ranges: &[(u64, u64)]) -> Result<()> {
    let (digest, header) = identify(snapshot)?;
    check(&header, ranges)?;
    let record = Record {
        snapshot_header_sha256: digest,
        ranges: ranges.to_vec(),
    };
    let bytes = serde_json::to_vec(&record)
        .map_err(|e| Error::Config(format!("encoding a working set: {e}")))?;
    let target = path_for(snapshot);
    let mut staging = target.as_os_str().to_owned();
    staging.push(format!(".{}.tmp", std::process::id()));
    let staging = PathBuf::from(staging);
    std::fs::write(&staging, bytes)
        .map_err(|e| Error::Config(format!("writing {}: {e}", staging.display())))?;
    std::fs::rename(&staging, &target).map_err(|e| {
        let _ = std::fs::remove_file(&staging);
        Error::Config(format!("renaming {} into place: {e}", target.display()))
    })
}

/// The saved working set of the snapshot at `snapshot`, or `None` if there
/// is none or it was saved for an earlier snapshot at that path.
///
/// # Errors
///
/// The snapshot cannot be read, or the working-set file exists and is
/// malformed or names memory the snapshot does not have.
pub fn load(snapshot: &Path) -> Result<Option<Vec<(u64, u64)>>> {
    let path = path_for(snapshot);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Config(format!("reading {}: {e}", path.display()))),
    };
    let record: Record = serde_json::from_slice(&bytes)
        .map_err(|e| Error::Config(format!("parsing {}: {e}", path.display())))?;
    let (digest, header) = identify(snapshot)?;
    if record.snapshot_header_sha256 != digest {
        tracing::info!(
            "{} was saved for an earlier snapshot at this path; ignoring it",
            path.display()
        );
        return Ok(None);
    }
    check(&header, &record.ranges)
        .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
    Ok(Some(record.ranges))
}

/// The digest that names this snapshot, and its header.
fn identify(snapshot: &Path) -> Result<(String, Header)> {
    let mut file = std::fs::File::open(snapshot)
        .map_err(|e| Error::Config(format!("opening {}: {e}", snapshot.display())))?;
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)
        .map_err(|e| Error::Config(format!("reading {}: {e}", snapshot.display())))?;
    let header_len = u32::from_le_bytes(prefix[12..16].try_into().expect("four bytes"));
    let mut named = prefix.to_vec();
    named.extend(read_exactly(&mut file, header_len, snapshot)?);
    // Parsing validates the magic and the version; the digest is of the
    // bytes as they are on disk, not of a re-encoding of what they parse to.
    let header = super::file::Snapshot::read_header(&mut std::io::Cursor::new(&named))?.header;
    let digest = ic_hash::Sha256::digest(&named)
        .map_err(|e| Error::Config(format!("hashing {}: {e}", snapshot.display())))?;
    let hex = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok((hex, header))
}

/// `len` bytes from `file`, after [`super::file::Snapshot::read_header`]'s
/// own length cap has had no chance to run: so capped here too.
fn read_exactly(file: &mut std::fs::File, len: u32, snapshot: &Path) -> Result<Vec<u8>> {
    if len > 1 << 20 {
        return Err(Error::Config(format!(
            "{} claims a {len}-byte header; the file is corrupt",
            snapshot.display()
        )));
    }
    let mut bytes = vec![0u8; len as usize];
    file.read_exact(&mut bytes)
        .map_err(|e| Error::Config(format!("reading {}: {e}", snapshot.display())))?;
    Ok(bytes)
}

/// Every range page-aligned, non-empty, and inside one writable region.
fn check(header: &Header, ranges: &[(u64, u64)]) -> Result<()> {
    for &(gpa, len) in ranges {
        let end = gpa.checked_add(len);
        let fits = len > 0
            && gpa % PAGE_SIZE == 0
            && len % PAGE_SIZE == 0
            && end.is_some_and(|end| {
                header
                    .regions
                    .iter()
                    .any(|r| !r.readonly && gpa >= r.guest_addr && end <= r.guest_addr + r.size)
            });
        if !fits {
            return Err(Error::Config(format!(
                "working-set range {gpa:#x} (+{len:#x}) is not page-aligned guest memory \
                 this snapshot has"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::file::{RegionRecord, Snapshot};

    fn snapshot_at(dir: &Path, name: &str, vm_name: &str) -> PathBuf {
        let header = Header {
            vm_name: vm_name.to_string(),
            memory_size: 0x4000,
            regions: vec![
                RegionRecord {
                    guest_addr: 0,
                    size: 0x2000,
                    readonly: false,
                },
                RegionRecord {
                    guest_addr: 0x2000,
                    size: 0x2000,
                    readonly: true,
                },
            ],
            vcpus: Vec::new(),
            total_pages: 2,
            present_pages: 0,
            devices: Vec::new(),
            pci_devices: Vec::new(),
            pci_configs: Vec::new(),
            pci_config_address: None,
            device_state_included: false,
            machine: None,
            memory_image: None,
            memory_base: None,
            file_ranges: Vec::new(),
            varstore: None,
        };
        let path = dir.join(name);
        let mut file = std::fs::File::create(&path).unwrap();
        Snapshot::write_header(&header, &mut file).unwrap();
        path
    }

    #[test]
    fn a_saved_working_set_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let snap = snapshot_at(dir.path(), "a.snap", "a");
        assert_eq!(load(&snap).unwrap(), None, "nothing saved yet");
        save(&snap, &[(0, 0x1000), (0x1000, 0x1000)]).unwrap();
        assert_eq!(
            load(&snap).unwrap(),
            Some(vec![(0, 0x1000), (0x1000, 0x1000)])
        );
    }

    #[test]
    fn a_retaken_snapshot_ignores_the_old_working_set() {
        let dir = tempfile::tempdir().unwrap();
        let snap = snapshot_at(dir.path(), "a.snap", "first");
        save(&snap, &[(0, 0x1000)]).unwrap();
        std::fs::remove_file(&snap).unwrap();
        let snap = snapshot_at(dir.path(), "a.snap", "second");
        assert_eq!(load(&snap).unwrap(), None);
    }

    #[test]
    fn ranges_outside_writable_memory_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let snap = snapshot_at(dir.path(), "a.snap", "a");
        for bad in [
            (0x800, 0x1000),             // unaligned
            (0, 0),                      // empty
            (0x2000, 0x1000),            // read-only region
            (0x1000, 0x2000),            // runs off the writable region
            (u64::MAX & !0xFFF, 0x2000), // overflows
        ] {
            assert!(save(&snap, &[bad]).is_err(), "{bad:x?} was accepted");
        }
        // And from a file someone edited.
        save(&snap, &[(0, 0x1000)]).unwrap();
        let path = path_for(&snap);
        let edited = std::fs::read_to_string(&path)
            .unwrap()
            .replace("[0,4096]", "[8192,4096]");
        std::fs::write(&path, edited).unwrap();
        assert!(load(&snap).is_err());
    }
}
