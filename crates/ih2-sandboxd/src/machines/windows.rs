//! Machines on Windows, run by Windows' own hypervisor stack: see
//! [`ih2_agent::hcs_guest`] for what that is and the permission it needs.
//!
//! The kernel is the one WSL installs. So is the `mkfs.ext4` a root disk is
//! made with, since Windows has none: a first VM boots the template from
//! memory with the new disk and WSL's own small system disk attached, makes
//! the filesystem and copies itself into it. The machine then boots from
//! that disk as it does on Linux.
//!
//! It has no network device. Its network is an interface the guest's agent
//! makes, whose frames come here over a Hyper-V socket, to the same gateway
//! every sandbox and machine is behind.
//!
//! Not here yet, and refused rather than ignored: firmware boot from an
//! image, snapshots, and growing a disk.

use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use ih2_agent::hcs_guest::{self, HcsDisk, HcsGuest, HcsGuestConfig, HcsShare};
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
        shares: Vec::new(),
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

/// How long the guest may take to mount a folder or make its interface.
const SET_UP_TIMEOUT: Duration = Duration::from_secs(30);

/// Where WSL's Linux programs look for the Windows graphics driver, and so
/// where the driver's own libraries do.
const GPU_DRIVERS: &str = "/usr/lib/wsl/drivers";

/// Put the driver's libraries where the guest's programs find them. Links,
/// made again at each boot: the host's driver may have been updated.
const GPU_SCRIPT: &str = r#"set -e
b=/bin/busybox
$b mkdir -p /usr/lib/wsl/lib /etc/ld.so.conf.d
$b rm -f /usr/lib/wsl/lib/*
for f in /run/ih-gpu/driver/* /run/ih-gpu/wsl/*; do $b ln -sf "$f" /usr/lib/wsl/lib/; done
echo /usr/lib/wsl/lib > /etc/ld.so.conf.d/ih-gpu.conf
if command -v ldconfig >/dev/null; then ldconfig; fi
"#;

/// The host's folders a guest needs to use its GPUs, and where each goes.
fn gpu_folders() -> Result<Vec<(HcsShare, &'static str)>, String> {
    let folder = |variable: &str, rest: &str| {
        std::env::var_os(variable)
            .map(|root| PathBuf::from(root).join(rest))
            .filter(|path| path.is_dir())
            .ok_or_else(|| format!("sharing the GPUs: there is no {rest} in %{variable}%"))
    };
    let share = |name: &str, path| HcsShare {
        name: format!("{}{name}", crate::shares::RESERVED),
        path,
        read_only: true,
    };
    Ok(vec![
        (
            share(
                "gpu-store",
                folder("SystemRoot", r"System32\DriverStore\FileRepository")?,
            ),
            GPU_DRIVERS,
        ),
        (
            share("gpu-driver", folder("SystemRoot", r"System32\lxss\lib")?),
            "/run/ih-gpu/driver",
        ),
        (
            share("gpu-wsl", folder("ProgramFiles", r"WSL\lib")?),
            "/run/ih-gpu/wsl",
        ),
    ])
}

/// Boot `machine` from its root disk. The caller holds [`super::OPS`].
pub(super) async fn boot(
    state: &Arc<AppState>,
    machine: &Stored,
    slot: Slot,
) -> Result<(), String> {
    // Decided at every boot: the node's rules and folders may have changed.
    let spec = match &machine.network {
        Some(network) => Some(network.decide(state).await?),
        None => None,
    };
    crate::shares::check(&state.opts.shares, &machine.shares)?;
    if machine.gpu && !state.opts.share_gpus {
        return Err("this node does not share its GPUs (see --share-gpus)".into());
    }
    let mut mounts: Vec<(HcsShare, &str)> = machine
        .shares
        .iter()
        .map(|mount| {
            let share = HcsShare {
                name: mount.name.clone(),
                path: state.opts.shares[&mount.name].path.clone(),
                read_only: mount.read_only,
            };
            (share, mount.path.as_str())
        })
        .collect();
    // One folder may be mounted in two places, but is shared under a name of
    // its own for each: one of them may be read-only.
    for (i, (share, _)) in mounts.iter_mut().enumerate() {
        share.name = format!("{}-{i}", share.name);
    }
    if machine.gpu {
        mounts.extend(gpu_folders()?);
    }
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
        shares: mounts.iter().map(|(share, _)| share.clone()).collect(),
        gpu: machine.gpu,
    })
    .await?;
    answered(&vm).await?;
    // Shielded as a sandbox is, before anything is run in it.
    crate::guest_shields::push_now(state, &machine.id, &vm).await;
    let network = match set_up(state, machine, &vm, &mounts, spec).await {
        Ok(network) => network,
        Err(e) => {
            let _ = vm.stop().await;
            return Err(e);
        }
    };
    live(|l| {
        l.insert(
            machine.id.clone(),
            Live {
                vm,
                _slot: slot,
                started_ms: now_ms(),
                network,
                agent: true,
            },
        )
    });
    tracing::info!("machine {} is running", machine.name);
    Ok(())
}

/// Mount what was shared, and connect the network, in a guest that answers.
async fn set_up(
    state: &Arc<AppState>,
    machine: &Stored,
    vm: &AgentVM,
    mounts: &[(HcsShare, &str)],
    spec: Option<crate::NetworkSpec>,
) -> Result<Option<crate::LiveNetwork>, String> {
    for (share, path) in mounts {
        vm.mount_share(
            share.name.clone(),
            (*path).to_string(),
            share.read_only,
            SET_UP_TIMEOUT,
        )
        .await
        .map_err(|e| e.to_string())?;
    }
    if machine.gpu {
        let done = vm
            .exec_in_guest(
                "/bin/sh",
                &["-c".to_string(), GPU_SCRIPT.to_string()],
                SET_UP_TIMEOUT,
            )
            .await
            .map_err(|e| format!("setting up the GPUs: {e}"))?;
        if done.exit_code != Some(0) {
            return Err(format!("setting up the GPUs: {}", done.stderr.trim()));
        }
    }
    let Some(spec) = spec else { return Ok(None) };
    let gateway = crate::build_gateway(
        state,
        &machine.id,
        crate::PrivateNetworks::Neither,
        spec,
        None,
    )?;
    let handle = gateway.handle();
    let addresses = crate::GatewayConfig::default();
    let (stream, early) = vm
        .guest_network(
            ih2_guest_agent::NetworkConfig {
                address: addresses.guest,
                prefix: addresses.prefix,
                gateway: addresses.gateway,
                dns: addresses.dns,
                mtu: 1500,
            },
            SET_UP_TIMEOUT,
        )
        .await
        .map_err(|e| e.to_string())?;
    let link = crate::forwards::carry_stream(Arc::clone(state), machine.id.clone(), stream, early)
        .await
        .map_err(|e| format!("connecting the network: {e}"))?;
    let name = machine.name.clone();
    let bridge = tokio::spawn(async move {
        match ih2_net::stream_link::carry(link, &gateway).await {
            Ok(stats) => tracing::debug!("{name}: network link closed: {stats:?}"),
            Err(e) => tracing::debug!("{name}: network link stopped: {e}"),
        }
    });
    let network = crate::LiveNetwork {
        gateway: handle,
        bridge,
    };
    if let Err(e) = super::configure_network(vm, network.gateway.ca_pem().as_deref()).await {
        network.bridge.abort();
        return Err(e);
    }
    Ok(Some(network))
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
