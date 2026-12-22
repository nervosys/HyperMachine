//! State written before the IronHypervisor rename, found where it was left.
//!
//! The project was called HyperMachine, and its state directories were named
//! after it (`~/.hypermachine/jobs`, `~/.local/share/hypermachine`, ...). They
//! are named after IronHypervisor now. A host upgraded in place still has its
//! VMs, sessions and jobs under the old name, and reading only the new one
//! would make them look lost, so each site asks [`state_dir`] instead.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The directory under `base` that holds `marker`, the file or directory one
/// caller owns: `base/new`, unless `marker` exists only under `base/old`.
///
/// The test is on `marker`, not on the directory, because callers share one:
/// `~/.local/share/ironhypervisor` holds both the CLI's VM registry and agent
/// session records, and the first of them to be written must not hide the
/// other's old state. Nothing is moved. The first time a process falls back
/// for a given path it logs where the state is and where it belongs.
pub fn state_dir(base: &Path, new: &str, old: &str, marker: &str) -> PathBuf {
    let new_dir = base.join(new);
    let old_dir = base.join(old);
    if new_dir.join(marker).exists() || !old_dir.join(marker).exists() {
        return new_dir;
    }
    static WARNED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
    let first = WARNED
        .lock()
        .map(|mut warned| {
            warned
                .get_or_insert_with(HashSet::new)
                .insert(old_dir.join(marker))
        })
        .unwrap_or(true);
    if first {
        tracing::warn!(
            found = %old_dir.join(marker).display(),
            expected = %new_dir.join(marker).display(),
            "using state from before the IronHypervisor rename; move it to the new path to stop this notice"
        );
    }
    old_dir
}

#[cfg(test)]
mod tests {
    use super::state_dir;

    #[test]
    fn new_name_when_nothing_exists() {
        let base = tempfile::tempdir().unwrap();
        let dir = state_dir(
            base.path(),
            "ironhypervisor",
            "hypermachine",
            "registry.json",
        );
        assert_eq!(dir, base.path().join("ironhypervisor"));
    }

    #[test]
    fn old_name_when_only_it_holds_the_marker() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join("hypermachine")).unwrap();
        std::fs::write(base.path().join("hypermachine/registry.json"), "{}").unwrap();
        // Another caller's state under the new name must not hide this one's.
        std::fs::create_dir_all(base.path().join("ironhypervisor/context")).unwrap();
        let dir = state_dir(
            base.path(),
            "ironhypervisor",
            "hypermachine",
            "registry.json",
        );
        assert_eq!(dir, base.path().join("hypermachine"));
    }

    #[test]
    fn new_name_wins_once_it_holds_the_marker() {
        let base = tempfile::tempdir().unwrap();
        for name in ["hypermachine", "ironhypervisor"] {
            std::fs::create_dir_all(base.path().join(name).join("jobs")).unwrap();
        }
        let dir = state_dir(base.path(), "ironhypervisor", "hypermachine", "jobs");
        assert_eq!(dir, base.path().join("ironhypervisor"));
    }
}
