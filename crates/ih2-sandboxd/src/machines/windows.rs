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
//! A disk is grown the same way: another such VM, booted from the node's own
//! guest kit, checks its filesystem and grows it.
//!
//! Not here yet, and refused rather than ignored: firmware boot from an
//! image, and reading a snapshot's disk or files out of the node.

use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use ih2_agent::hcs_guest::{self, HcsDisk, HcsGuest, HcsGuestConfig, HcsShare};
use ih2_agent::{AgentVM, Capability, CapabilitySet, GuestExec};
use ih2_core::VMState;

use super::{
    api_error, dir_of, live, now_ms, AppState, Arc, Live, NewMachine, Response, Slot, StatusCode,
    Stored, BOOT_TIMEOUT, ROOT_DISK,
};

/// How long making a root disk's filesystem and copying a template may take.
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);

/// How long the VM that works on a disk may take to answer. It boots in a few
/// seconds, but on a host with no processor to spare it has been seen to take
/// longer than [`BOOT_TIMEOUT`]. A machine's own boot is not given as long:
/// other machines' starts wait behind it, and do not wait for a new disk.
const TOOLS_TIMEOUT: Duration = Duration::from_secs(180);

/// How long one attempt to reach a guest's agent may take, and how often to
/// look whether its VM is still there.
const ATTEMPT: Duration = Duration::from_secs(15);
const LOOK: Duration = Duration::from_millis(250);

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

/// Wait up to `limit` for the guest's agent; stop the VM and say what it
/// printed if it never answers.
async fn answered(vm: &AgentVM, limit: Duration) -> Result<(), String> {
    let ping = |left| async move { vm.ping_guest(left).await.map_err(|e| e.to_string()) };
    let Err(why) = wait_for(limit, ping, || vm.state() == VMState::Stopped).await else {
        return Ok(());
    };
    let console = crate::console_tail(vm).await;
    let _ = vm.stop().await;
    Err(format!("{why}; {console}"))
}

/// Try `ping`, which is given how long it may take, until it succeeds,
/// `stopped` says there is nothing left to reach, or `limit` has passed.
async fn wait_for<P: std::future::Future<Output = Result<String, String>>>(
    limit: Duration,
    ping: impl Fn(Duration) -> P,
    stopped: impl Fn() -> bool,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt = ping(left.min(ATTEMPT));
        tokio::pin!(attempt);
        let last = loop {
            tokio::select! {
                answer = &mut attempt => match answer {
                    Ok(_) => return Ok(()),
                    Err(e) => break e,
                },
                () = tokio::time::sleep(LOOK) => {}
            }
            if stopped() {
                return Err("the guest stopped before its agent answered".into());
            }
        };
        if stopped() {
            return Err("the guest stopped before its agent answered".into());
        }
        if tokio::time::Instant::now() + LOOK >= deadline {
            return Err(format!(
                "the guest did not answer within {limit:?}. It was still running: this host \
                 may be too busy to run it (last: {last})"
            ));
        }
        tokio::time::sleep(LOOK).await;
    }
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
    // It holds the archive and what it unpacks to at once.
    let memory_mb = 1024 + (packed >> 20) * 8;
    let made = beside_tools(source, image, tools, memory_mb, BUILD_SCRIPT, BUILD_TIMEOUT)?;
    if made.exit_code != Some(0) {
        return Err(format!(
            "filling the disk exited {:?}: {}",
            made.exit_code,
            made.stderr.trim()
        ));
    }
    Ok(())
}

/// Run `script` in a VM of its own, booted from memory with `initrd`, that
/// has `image` as `/dev/sda` and WSL's system disk, `tools`, as `/dev/sdb`.
/// The VM is gone, and `image` let go of, when this returns. Called from a
/// blocking task.
fn beside_tools(
    initrd: &FsPath,
    image: &FsPath,
    tools: PathBuf,
    memory_mb: u64,
    script: &str,
    timeout: Duration,
) -> Result<GuestExec, String> {
    let config = HcsGuestConfig {
        kernel: kernel()?,
        initrd: Some(initrd.to_path_buf()),
        cmdline: format!("rdinit=/init {QUIET}"),
        cpus: 2,
        memory_mb,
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
        answered(&vm, TOOLS_TIMEOUT).await?;
        let ran = vm
            .exec_in_guest("/bin/sh", &["-c".to_string(), script.to_string()], timeout)
            .await;
        let stopped = vm.stop().await;
        let ran = ran.map_err(|e| format!("working on the disk: {e}"))?;
        stopped.map_err(|e| format!("letting go of the disk: {e}"))?;
        Ok(ran)
    })
}

/// How long checking and growing a filesystem may take.
const GROW_TIMEOUT: Duration = Duration::from_secs(3600);

/// What [`GROW_SCRIPT`] exits with when the check found damage it could not
/// put right by itself, and when the filesystem would not grow.
const CHECK_FAILED: i32 = 91;
const GROW_FAILED: i32 = 92;

/// Check the filesystem that is the whole disk, then grow it to `$gib`. The
/// check exits 0 for clean and 1 for errors put right; anything more was not.
const GROW_SCRIPT: &str = r#"b=/bin/busybox
$b mkdir -p /tmp/tools &&
$b mount -t ext4 -o ro,noload /dev/sdb /tmp/tools &&
$b mount -o bind /dev /tmp/tools/dev &&
$b mount -o bind /proc /tmp/tools/proc || exit 90
$b chroot /tmp/tools /usr/sbin/e2fsck -f -p /dev/sda 2>&1
[ $? -le 1 ] || exit 91
$b chroot /tmp/tools /usr/sbin/resize2fs /dev/sda "${gib}G" 2>&1 || exit 92
$b sync
"#;

/// Grow the disk at `image` to `gib`, and the ext4 filesystem that is the
/// whole of it: what `resize::grow` does on Linux. Called from a blocking
/// task.
///
/// The file is lengthened first, since one VM then does the rest. Stopping
/// after any step leaves a disk that boots as it did, with space at its end
/// that nothing uses, and growing it again carries on from there.
pub(super) fn grow_root(kit: Option<&FsPath>, image: &FsPath, gib: u64) -> Result<(), String> {
    let kit = kit.ok_or("growing a machine's disk needs a node with --guest-kit")?;
    let tools = hcs_guest::wsl_system_disk().ok_or(
        r"no resize2fs to grow the filesystem with: WSL\system.vhd is not in Program Files",
    )?;
    // The kit and nothing else: the machine's template may be gone by now.
    let kit = crate::initramfs::GuestKit::check(kit)?;
    let archive = crate::initramfs::build(&crate::oci::Image::default(), &kit)?;
    let initrd = image.with_extension("growing.cpio.gz");
    std::fs::write(&initrd, archive).map_err(|e| format!("{}: {e}", initrd.display()))?;
    let ran = hcs_guest::grow_vhdx(image, gib << 30)
        .map_err(|e| e.to_string())
        .and_then(|_| {
            let script = format!("gib={gib}\n{GROW_SCRIPT}");
            beside_tools(&initrd, image, tools, 1024, &script, GROW_TIMEOUT)
        });
    let _ = std::fs::remove_file(&initrd);
    let ran = ran?;
    grown(ran.exit_code, &format!("{}{}", ran.stdout, ran.stderr))
}

/// What [`GROW_SCRIPT`]'s end means.
fn grown(exit_code: Option<i32>, said: &str) -> Result<(), String> {
    let said = said.trim();
    match exit_code {
        Some(0) => Ok(()),
        Some(CHECK_FAILED) => Err(format!(
            "the disk's filesystem did not pass its check, so it was not grown: {said}"
        )),
        Some(GROW_FAILED) => Err(format!(
            "the disk grew and its filesystem did not; it is as large as it was: {said}"
        )),
        other => Err(format!("growing the filesystem exited {other:?}: {said}")),
    }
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
    answered(&vm, BOOT_TIMEOUT).await?;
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
        "reading the files in a snapshot needs a Linux node; restore it to a machine instead"
            .to_string(),
    )
}

/// The files in a machine's snapshots, which are not read here: the tool that
/// reads them on Linux is not on Windows.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_guest_is_waited_for_until_it_answers_stops_or_is_late() {
        use std::cell::Cell;
        let hour = Duration::from_secs(3600);

        // Refused twice, as while it boots, then answered.
        let tries = Cell::new(0);
        let ping = |given| {
            assert!(given <= ATTEMPT);
            tries.set(tries.get() + 1);
            let n = tries.get();
            async move { (n == 3).then(String::new).ok_or("not yet".into()) }
        };
        assert_eq!(wait_for(hour, ping, || false).await, Ok(()));
        assert_eq!(tries.get(), 3);

        // Its VM is gone: said at once, not after the hour, whether the
        // attempt fails or hangs.
        let refused = |_| async { Err("refused".to_string()) };
        let why = wait_for(hour, refused, || true).await.unwrap_err();
        assert!(why.contains("stopped before"), "{why}");
        let hangs = |_| std::future::pending();
        let why = wait_for(hour, hangs, || true).await.unwrap_err();
        assert!(why.contains("stopped before"), "{why}");

        // Still running and still silent: late, with the last reason.
        let why = wait_for(LOOK, refused, || false).await.unwrap_err();
        assert!(
            why.contains("too busy") && why.contains("last: refused"),
            "{why}"
        );
    }

    #[test]
    fn a_filesystem_that_did_not_grow_is_never_said_to_have() {
        assert!(grown(Some(0), "clean").is_ok());
        for (code, expect) in [
            (Some(CHECK_FAILED), "did not pass its check"),
            (Some(GROW_FAILED), "its filesystem did not"),
            (Some(90), "exited Some(90)"),
            (None, "exited None"),
        ] {
            let why = grown(code, " why \n").unwrap_err();
            assert!(why.contains(expect) && why.ends_with(": why"), "{why}");
        }
        for code in [CHECK_FAILED, GROW_FAILED] {
            assert!(GROW_SCRIPT.contains(&format!("exit {code}\n")), "{code}");
        }
    }
}
