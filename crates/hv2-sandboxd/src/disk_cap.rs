//! `--process-disk-mb`: how much disk a `--backend process` sandbox may use.
//!
//! A process sandbox writes to its `changes/` directory on the host's
//! filesystem, and an unprivileged daemon has no cheap way to make the kernel
//! hold that directory to a size: a loop-mounted image and project quotas both
//! need root. A daemon running as root gives each sandbox an image
//! (`crate::disk_image`), and one that is not serves each sandbox's writable
//! layer through `hv2_quotafs` where a user namespace may mount FUSE. Where
//! neither can be had, or with `--process-disk-fuse off`, the cap is
//! measured, not enforced by the kernel:
//!
//! - every [`SWEEP_EVERY`], the node adds up the space each running sandbox's
//!   `changes/` takes on disk, and pauses a sandbox that is over its cap. A
//!   pause ends its processes and keeps its files, as a pause by request does;
//!   resuming it is allowed, so its owner can delete files, and if it is still
//!   over at the next sweep it is paused again;
//! - a directory the node cannot read counts as over: a workload cannot hide
//!   what it wrote behind `chmod 000`;
//! - the agent and everything it runs have `RLIMIT_FSIZE` set to the cap, so
//!   no single file grows past it: the write fails with `EFBIG`.
//!
//! Soft, then: between two sweeps a fast writer can go over by about its
//! write rate times the interval, and the workload is paused rather than
//! shown `ENOSPC`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::{pause_sandbox, process_backend, AppState};

/// How often each running sandbox's disk use is measured.
pub(crate) const SWEEP_EVERY: Duration = Duration::from_secs(5);

/// Parse `--process-disk-mb`: a positive number of MiB, as bytes.
pub(crate) fn parse_mb(value: &str) -> Result<u64, String> {
    let mb: u64 = value
        .parse()
        .map_err(|e| format!("--process-disk-mb {value}: {e}"))?;
    if mb == 0 {
        return Err("--process-disk-mb must be at least 1".to_string());
    }
    mb.checked_mul(1024 * 1024)
        .ok_or_else(|| format!("--process-disk-mb {value} is too large"))
}

/// The bytes `dir` and everything under it take on disk: allocated blocks,
/// so a sparse file counts what it holds, and a file with several names
/// counts once. Links are not followed. A missing `dir` uses nothing.
///
/// # Errors
///
/// A directory or entry that cannot be read, other than one removed while
/// it was being measured.
#[cfg(unix)]
pub(crate) fn usage(dir: &Path) -> Result<u64, String> {
    use std::collections::HashSet;
    use std::io::ErrorKind;
    use std::os::unix::fs::MetadataExt;

    let root = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut total = root.blocks().saturating_mul(512);
    if !root.is_dir() {
        return Ok(total);
    }
    let mut seen = HashSet::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let entries = match std::fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", next.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", next.display()))?;
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            if meta.is_dir() {
                pending.push(path);
            } else if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
                continue;
            }
            total = total.saturating_add(meta.blocks().saturating_mul(512));
        }
    }
    Ok(total)
}

/// Process sandboxes run on Linux only; nothing here is measured elsewhere.
#[cfg(not(unix))]
pub(crate) fn usage(dir: &Path) -> Result<u64, String> {
    Err(format!(
        "{}: disk use is measured on Unix only",
        dir.display()
    ))
}

/// Measure every running process sandbox and pause each one over the cap.
pub(crate) async fn sweep(state: &Arc<AppState>) {
    let Some(cfg) = state.process.as_ref().filter(|p| p.wasm.is_none()) else {
        return;
    };
    let Some(cap) = cfg.disk_bytes else {
        return;
    };
    let ids: Vec<String> = state.sandboxes.lock().keys().cloned().collect();
    for id in ids {
        let changes = process_backend::sandbox_dir(cfg, &id).join("changes");
        let measured = tokio::task::spawn_blocking(move || usage(&changes))
            .await
            .unwrap_or_else(|e| Err(format!("measuring stopped: {e}")));
        let why = match measured {
            Ok(bytes) if bytes <= cap => continue,
            Ok(bytes) => format!("uses {bytes} bytes of disk, over its cap of {cap}"),
            Err(e) => format!("has disk use that cannot be measured ({e})"),
        };
        match pause_sandbox(state, &id, false).await {
            Ok(()) => tracing::warn!("sandbox {id} {why}; paused"),
            // Already paused or ended since it was listed, or mid-registration.
            Err((_, e)) => tracing::warn!("sandbox {id} {why}; pausing it failed: {e}"),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hv2-disk-cap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_cap_is_a_positive_number_of_mib() {
        assert_eq!(parse_mb("1").unwrap(), 1024 * 1024);
        assert_eq!(parse_mb("2048").unwrap(), 2048 * 1024 * 1024);
        assert!(parse_mb("0").is_err());
        assert!(parse_mb("-1").is_err());
        assert!(parse_mb("ten").is_err());
        assert!(parse_mb(&u64::MAX.to_string()).is_err());
    }

    #[test]
    fn usage_counts_written_blocks_once_and_follows_no_link() {
        let dir = scratch("usage");
        assert_eq!(usage(&dir.join("absent")).unwrap(), 0);
        let empty = usage(&dir).unwrap();

        let data = vec![7u8; 1024 * 1024];
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/b/one"), &data).unwrap();
        let one = usage(&dir).unwrap();
        assert!(one >= empty + data.len() as u64, "{one}");

        // A second name for the same file adds nothing.
        std::fs::hard_link(dir.join("a/b/one"), dir.join("a/again")).unwrap();
        let linked = usage(&dir).unwrap();
        assert!(linked - one < 64 * 1024, "{one} -> {linked}");

        // A link to a large tree elsewhere is not followed.
        let elsewhere = scratch("elsewhere");
        std::fs::write(elsewhere.join("big"), vec![1u8; 4 * 1024 * 1024]).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("out")).unwrap();
        let with_link = usage(&dir).unwrap();
        assert!(with_link - linked < 64 * 1024, "{linked} -> {with_link}");

        // A sparse file counts what it holds, not its length.
        let sparse = std::fs::File::create(dir.join("sparse")).unwrap();
        sparse.set_len(1024 * 1024 * 1024).unwrap();
        assert!(usage(&dir).unwrap() - with_link < 1024 * 1024);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn a_directory_that_cannot_be_read_fails_the_measurement() {
        use std::os::unix::fs::PermissionsExt;
        // Root reads a mode-000 directory regardless; nothing to show there.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("not checked: root reads every directory");
            return;
        }
        let dir = scratch("hidden");
        std::fs::create_dir_all(dir.join("hidden")).unwrap();
        std::fs::write(dir.join("hidden/file"), b"x").unwrap();
        std::fs::set_permissions(dir.join("hidden"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let measured = usage(&dir);
        std::fs::set_permissions(dir.join("hidden"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(measured.is_err(), "{measured:?}");
    }
}
