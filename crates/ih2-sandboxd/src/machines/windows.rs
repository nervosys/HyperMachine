//! Machines on Windows, run by Windows' own hypervisor stack: see
//! [`ih2_agent::hcs_guest`] for what that is and the permission it needs.
//!
//! The kernel is the one WSL installs. So is the `mkfs.ext4` a root disk is
//! made with, since Windows has none: a first VM boots the template from
//! memory with the new disk and WSL's own small system disk attached, makes
//! the filesystem and copies itself into it. The machine then boots from
//! that disk as it does on Linux.
//!
//! Not here yet, and refused rather than ignored: a network, firmware boot
//! from an image, snapshots, and growing a disk.

use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use ih2_agent::hcs_guest::{self, HcsDisk, HcsGuest, HcsGuestConfig};
use ih2_agent::{AgentVM, Capability, CapabilitySet};

use super::{
    api_error, dir_of, live, now_ms, AppState, Arc, Live, NewMachine, Response, Slot, StatusCode,
    Stored, BOOT_TIMEOUT, ROOT_DISK,
};

/// How long making a root disk's filesystem and copying a template may take.
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);

/// Said to every kernel: as little as a sandbox's says, and a panic ends the
/// VM (which this daemon then restarts by the machine's policy).
const QUIET: &str = "quiet loglevel=3";

/// Make the disk's filesystem with the tools disk's own `mkfs.ext4`, then
/// copy the root this runs in to it. Everything of the script's own is under
/// `/tmp`, a filesystem of its own, so none of it is copied; neither are
/// `/proc`, `/sys` and `/dev`, since a plain bind leaves out what is mounted
/// below. Only the kit's `busybox` is needed of the template.
const BUILD_SCRIPT: &str = r#"set -e
b=/bin/busybox
$b mkdir -p /tmp/tools /tmp/root /tmp/self
$b mount -t ext4 -o ro,noload /dev/sdb /tmp/tools
$b mount -o bind /dev /tmp/tools/dev
$b chroot /tmp/tools /usr/sbin/mkfs.ext4 -F -q -L root /dev/sda
$b mount -t ext4 /dev/sda /tmp/root
$b mount -o bind / /tmp/self
$b cp -a /tmp/self/. /tmp/root/
$b sync
$b umount /tmp/root
"#;

/// Why this node cannot make the machine asked for, if it cannot.
pub(super) fn refusal(asked: &NewMachine) -> Option<&'static str> {
    if asked.image.is_some() {
        Some("a machine from a disk image needs a Linux node: this one boots templates only")
    } else if asked.network.is_some() {
        Some("a machine on a Windows node has no network yet; create it without one")
    } else {
        None
    }
}

fn kernel() -> Result<PathBuf, String> {
    hcs_guest::wsl_kernel()
        .ok_or_else(|| r"no Linux kernel: WSL\tools\kernel is not in Program Files".into())
}

/// Start a VM and wrap it as the agent's.
async fn start(config: HcsGuestConfig) -> Result<Arc<AgentVM>, String> {
    let (cpus, memory_mb) = (config.cpus, config.memory_mb);
    let guest = tokio::task::spawn_blocking(move || HcsGuest::start(&config))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let mut capabilities = CapabilitySet::default();
    capabilities.add(Capability::GuestExec);
    Ok(Arc::new(AgentVM::from_hcs(
        guest,
        capabilities,
        cpus,
        memory_mb << 20,
    )))
}

/// Wait for the guest's agent; stop the VM and say what it printed if it
/// never answers.
async fn answered(vm: &AgentVM) -> Result<(), String> {
    let Err(e) = vm.ping_guest(BOOT_TIMEOUT).await else {
        return Ok(());
    };
    let report = crate::guest_report(vm).await;
    let _ = vm.stop().await;
    Err(format!("the guest never answered: {e}; {report}"))
}

/// Make `image`, a sparse disk of `size_gib`, from the template whose
/// initramfs is `source`. Called from a blocking task.
pub(super) fn build_root(
    _wasm: Option<&crate::process_backend::ProcessConfig>,
    _wasm_oci_cpio: Option<&FsPath>,
    source: &FsPath,
    image: &FsPath,
    size_gib: u64,
) -> Result<(), String> {
    let tools = hcs_guest::wsl_system_disk()
        .ok_or(r"no mkfs.ext4 to make the disk with: WSL\system.vhd is not in Program Files")?;
    let packed = std::fs::metadata(source)
        .map_err(|e| format!("{}: {e}", source.display()))?
        .len();
    hcs_guest::create_vhdx(image, size_gib << 30).map_err(|e| e.to_string())?;
    let config = HcsGuestConfig {
        kernel: kernel()?,
        initrd: Some(source.to_path_buf()),
        cmdline: format!("rdinit=/init {QUIET}"),
        cpus: 2,
        // It holds the archive and what it unpacks to at once.
        memory_mb: 1024 + (packed >> 20) * 8,
        disks: vec![
            HcsDisk {
                path: image.to_path_buf(),
                read_only: false,
            },
            HcsDisk {
                path: tools,
                read_only: true,
            },
        ],
        gpu: false,
    };
    tokio::runtime::Handle::current().block_on(async {
        let vm = start(config).await?;
        answered(&vm).await?;
        let made = vm
            .exec_in_guest(
                "/bin/sh",
                &["-c".to_string(), BUILD_SCRIPT.to_string()],
                BUILD_TIMEOUT,
            )
            .await;
        let stopped = vm.stop().await;
        let made = made.map_err(|e| format!("filling the disk: {e}"))?;
        if made.exit_code != Some(0) {
            return Err(format!(
                "filling the disk exited {:?}: {}",
                made.exit_code,
                made.stderr.trim()
            ));
        }
        stopped.map_err(|e| format!("letting go of the disk: {e}"))
    })
}

/// Boot `machine` from its root disk. The caller holds [`super::OPS`].
pub(super) async fn boot(
    state: &Arc<AppState>,
    machine: &Stored,
    slot: Slot,
) -> Result<(), String> {
    let vm = start(HcsGuestConfig {
        kernel: kernel()?,
        initrd: None,
        cmdline: format!("root=/dev/sda rootfstype=ext4 rootwait rw init=/init {QUIET}"),
        cpus: machine.cpus,
        memory_mb: machine.memory_mb,
        disks: vec![HcsDisk {
            path: dir_of(state, &machine.id).join(ROOT_DISK),
            read_only: false,
        }],
        gpu: false,
    })
    .await?;
    answered(&vm).await?;
    // Shielded as a sandbox is, before anything is run in it.
    crate::guest_shields::push_now(state, &machine.id, &vm).await;
    live(|l| {
        l.insert(
            machine.id.clone(),
            Live {
                vm,
                _slot: slot,
                started_ms: now_ms(),
                network: None,
                agent: true,
            },
        )
    });
    tracing::info!("machine {} is running", machine.name);
    Ok(())
}

fn refused() -> Response {
    api_error(
        StatusCode::NOT_IMPLEMENTED,
        "a machine's snapshots need a Linux node".to_string(),
    )
}

/// The files in a machine's snapshots: none are kept here.
pub(crate) mod snapshot_files {
    use super::{refused, Response};

    pub(crate) async fn list() -> Response {
        refused()
    }
    pub(crate) async fn file() -> Response {
        refused()
    }
    pub(crate) async fn archive_of() -> Response {
        refused()
    }
}

/// A machine's snapshots: none are kept here.
pub(crate) mod snapshots {
    use super::{refused, Response};

    pub(crate) async fn take() -> Response {
        refused()
    }
    pub(crate) async fn list() -> Response {
        refused()
    }
    pub(crate) async fn get() -> Response {
        refused()
    }
    pub(crate) async fn delete() -> Response {
        refused()
    }
    pub(crate) async fn restore() -> Response {
        refused()
    }
    pub(crate) async fn disk() -> Response {
        refused()
    }
}
