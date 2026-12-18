//! `--process-disk-mb` enforced by the kernel, for a daemon running as root.
//!
//! Each sandbox's writable layer (`changes/` and overlayfs's `work/`) lives
//! on an ext4 filesystem of its own, in an image file of exactly the cap,
//! loop-mounted at `sandboxes/<id>/disk`. A write past the cap fails with
//! `ENOSPC` inside the sandbox, at once, as on a full disk; nothing is
//! paused. ext4's own metadata (inode tables, a journal) comes out of the
//! cap, so a sandbox can store less than the number given: measured, 6.6
//! MiB of an 8 MiB cap, 230 MiB of 256 MiB, 957 MiB of 1 GiB.
//!
//! Making a loop device and mounting need root in the host's namespaces, so
//! an unprivileged daemon falls back to `hv2_quotafs`, or to the measured
//! cap in [`crate::disk_cap`]. [`rehearse`] decides which at startup by doing it
//! once.
//!
//! The image is made sparse on the sandbox's first start and kept: a paused
//! sandbox stays mounted, a resumed one finds it mounted (also after the
//! daemon restarted), and [`unmount`] runs before the sandbox's directory is
//! removed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The image file, in the sandbox's directory.
const IMAGE: &str = "disk.ext4";
/// Where the image is mounted, in the sandbox's directory.
const MOUNT: &str = "disk";
/// Below this, an image gets 1 KiB blocks, so its journal is small too.
const SMALL_IMAGE: u64 = 256 << 20;

/// Whether this process is root, the only one that can loop-mount.
pub(crate) fn is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

/// Run `cmd` to completion, quietly; its stderr is the error.
fn run(cmd: &mut Command) -> Result<(), String> {
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{:?} failed ({}): {}",
            cmd.get_program(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Whether `dir` is a mount point, by `/proc/self/mountinfo` (whose paths
/// escape space, tab, newline and backslash in octal).
fn is_mounted(dir: &Path) -> bool {
    let Some(dir) = dir.to_str() else {
        return false;
    };
    let escaped = dir
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012");
    std::fs::read_to_string("/proc/self/mountinfo")
        .unwrap_or_default()
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(escaped.as_str()))
}

/// Make `image` (sparse, `bytes` long) and an ext4 filesystem in it.
fn make_image(image: &Path, bytes: u64) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(image)
        .map_err(|e| format!("creating {}: {e}", image.display()))?;
    file.set_len(bytes)
        .map_err(|e| format!("sizing {}: {e}", image.display()))?;
    drop(file);
    // The layout is spelled out, not left to the distribution's
    // mke2fs.conf: Ubuntu's picks 4 KiB blocks for a small image, and the
    // journal's minimum of 1024 blocks then takes half of an 8 MiB cap.
    // Small images get 1 KiB blocks (a 1 MiB journal); one inode per
    // 16 KiB either way. -m 0: no blocks held back for root.
    let block = if bytes < SMALL_IMAGE { "1024" } else { "4096" };
    run(Command::new("mkfs.ext4")
        .args([
            "-q",
            "-F",
            "-m",
            "0",
            "-b",
            block,
            "-i",
            "16384",
            "-E",
            "nodiscard",
        ])
        .arg(image))
    .inspect_err(|_| {
        let _ = std::fs::remove_file(image);
    })
}

/// The directory to hold `sandbox_dir`'s `changes/` and `work/`, on its own
/// ext4 image of `bytes`: made on first use, mounted if it is not already.
pub(crate) fn mount(sandbox_dir: &Path, bytes: u64) -> Result<PathBuf, String> {
    let image = sandbox_dir.join(IMAGE);
    let dir = sandbox_dir.join(MOUNT);
    std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    if is_mounted(&dir) {
        return Ok(dir);
    }
    if !image.exists() {
        make_image(&image, bytes)?;
    }
    run(Command::new("mount")
        .args(["-t", "ext4", "-o", "loop,nosuid,nodev"])
        .arg(&image)
        .arg(&dir))?;
    Ok(dir)
}

/// Unmount `sandbox_dir`'s image, if it is mounted, so the directory can be
/// removed. A mount still busy is detached lazily: the kernel frees it once
/// the last user is gone.
pub(crate) fn unmount(sandbox_dir: &Path) {
    let dir = sandbox_dir.join(MOUNT);
    if !is_mounted(&dir) {
        return;
    }
    if let Err(e) = run(Command::new("umount").arg(&dir)) {
        tracing::warn!("{e}; detaching it lazily");
        if let Err(e) = run(Command::new("umount").arg("-l").arg(&dir)) {
            tracing::warn!("{e}");
        }
    }
}

/// Whether sandboxes under `root_dir` can have an image each: make, mount,
/// write to, and remove one of 16 MiB. The error says why not.
pub(crate) fn rehearse(root_dir: &Path) -> Result<(), String> {
    if !is_root() {
        return Err("the daemon is not root, and loop-mounting needs root".to_string());
    }
    let probe = root_dir.join(".disk-probe");
    unmount(&probe);
    let _ = std::fs::remove_dir_all(&probe);
    std::fs::create_dir_all(&probe).map_err(|e| format!("creating {}: {e}", probe.display()))?;
    let result = mount(&probe, 16 << 20).and_then(|dir| {
        std::fs::write(dir.join("probe"), b"probe").map_err(|e| format!("writing to it: {e}"))
    });
    unmount(&probe);
    let _ = std::fs::remove_dir_all(&probe);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mount_point_is_found_by_its_escaped_path_and_a_directory_is_not() {
        assert!(is_mounted(Path::new("/proc")));
        assert!(!is_mounted(Path::new("/proc/self")));
        assert!(!is_mounted(Path::new("/no such dir")));
    }

    /// Root only: a sandbox's image holds what it is given and no more.
    #[test]
    fn an_image_refuses_a_write_past_its_size_where_root_can_mount_one() {
        if rehearse(&std::env::temp_dir()).is_err() {
            eprintln!("skipping: cannot loop-mount here");
            return;
        }
        let base = std::env::temp_dir().join(format!("hv2-disk-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let dir = mount(&base, 8 << 20).expect("mount");
        // Mounting again is a no-op, not a second mount.
        assert_eq!(mount(&base, 8 << 20).expect("again"), dir);
        // Most of it is usable, whatever the distribution's mkfs defaults.
        std::fs::write(dir.join("most"), vec![1u8; 6 << 20]).expect("6 MiB of 8");
        std::fs::remove_file(dir.join("most")).expect("rm");
        let err = std::fs::write(dir.join("big"), vec![0u8; 12 << 20]).expect_err("12 MiB fit");
        assert_eq!(err.raw_os_error(), Some(libc::ENOSPC), "{err}");
        unmount(&base);
        assert!(!is_mounted(&dir));
        std::fs::remove_dir_all(&base).expect("removed once unmounted");
    }
}
