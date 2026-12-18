//! Machines: long-lived VMs, as a vSphere host runs them.
//!
//! A sandbox is ephemeral: a lifetime cap, a root filesystem in RAM, gone
//! when its node restarts. A machine is the other kind. It boots from its own
//! persistent root disk, has no lifetime, keeps what it writes, comes back
//! when its guest reboots or crashes, and comes back when this daemon
//! restarts if it was running.
//!
//! - `POST /machines` `{"name", "templateID", "cpuCount", "memoryMB",
//!   "diskGiB", "autostart", "restartPolicy", "start"}` creates one. Its root
//!   disk is the template's file tree on a fresh ext4 image (sparse,
//!   `diskGiB` large), which the guest boots from as `/dev/vda`.
//! - `GET /machines`, `GET /machines/{name}`, `DELETE /machines/{name}`
//!   (stopped machines only).
//! - `POST /machines/{name}/start`, `/stop`, `/restart`.
//! - `POST /machines/{name}/exec` `{"cmd", "timeout_secs"}` runs a shell
//!   command through the guest agent; `GET /machines/{name}/console` is the
//!   end of its serial console.
//!
//! Each machine is a directory under `--machine-dir`: `machine.json` (what
//! it is and whether it should be running) and `root.img`. That file, not
//! this process, is the truth about what should be running.
//!
//! Stopping syncs the guest's filesystems through its agent first, then
//! stops the VM. There is no ACPI power button yet, so a guest's own
//! `poweroff` halts it without the VM exiting.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use axum::http::HeaderMap;
use hv2_agent::AgentVM;
use hv2_cluster::model::ClusterEvent;
use hv2_cluster::ownership::TeamId;

use super::seed;

pub(crate) mod conversations;
pub(crate) mod desktop;
pub(crate) mod files;
pub(crate) mod ports;
pub(crate) mod prompts;
pub(crate) mod resize;
pub(crate) mod runs;
pub(crate) mod snapshot_files;
pub(crate) mod snapshots;
use super::{
    api_error, new_vm, now_ms, reserve, start_network, AppState, Arc, Deserialize, IntoResponse,
    Json, LiveNetwork, NetworkRequest, NetworkSpec, Path, Response, SandboxNetworkConfig,
    Serialize, Sizes, Slot, State, StatusCode,
};

/// How long a booting machine's guest agent has to answer.
const BOOT_TIMEOUT: Duration = Duration::from_secs(60);
/// The most restarts after a guest stopped by itself within [`RESTART_WINDOW`].
const MAX_RESTARTS: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(300);

/// Serialises every lifecycle change on this node: start, stop, restart,
/// delete, and the watcher's restarts. A machine is never half-started.
static OPS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A running machine.
struct Live {
    vm: Arc<AgentVM>,
    /// Its share of capacity.
    _slot: Slot,
    started_ms: u64,
    /// Its gateway and the loop carrying its frames, when it has a NIC.
    network: Option<LiveNetwork>,
    /// Whether its guest runs the agent: a machine made from a template does,
    /// one booted by firmware from somebody else's image does not.
    agent: bool,
}

impl Drop for Live {
    fn drop(&mut self) {
        // However it stopped, by the API or by itself: its gateway goes too.
        if let Some(network) = &self.network {
            network.bridge.abort();
        }
    }
}

static LIVE: StdMutex<Option<HashMap<String, Live>>> = StdMutex::new(None);
static RESTARTS: StdMutex<Option<HashMap<String, VecDeque<Instant>>>> = StdMutex::new(None);

fn live<T>(f: impl FnOnce(&mut HashMap<String, Live>) -> T) -> T {
    let mut guard = LIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(guard.get_or_insert_with(HashMap::new))
}

/// The running machines whose guests run the agent, by id: what the shield
/// sweep talks to.
pub(crate) fn agent_vms() -> Vec<(String, Arc<AgentVM>)> {
    live(|l| {
        l.iter()
            .filter(|(_, m)| m.agent)
            .map(|(id, m)| (id.clone(), Arc::clone(&m.vm)))
            .collect()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RestartPolicy {
    /// Boot it again when its guest stops by itself (reboot, panic).
    #[default]
    Always,
    /// Leave it stopped.
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Desired {
    Running,
    Stopped,
}

/// What `machine.json` holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Stored {
    #[serde(rename = "machineID")]
    id: String,
    name: String,
    /// The team it belongs to; `None` outside a multi-tenant deployment.
    #[serde(rename = "teamID", default, skip_serializing_if = "Option::is_none")]
    team: Option<TeamId>,
    #[serde(rename = "templateID")]
    template: String,
    #[serde(rename = "cpuCount")]
    cpus: u32,
    #[serde(rename = "memoryMB")]
    memory_mb: u64,
    #[serde(rename = "diskGiB")]
    disk_gib: u64,
    autostart: bool,
    #[serde(rename = "restartPolicy")]
    restart: RestartPolicy,
    desired: Desired,
    #[serde(rename = "createdAt")]
    created_ms: u64,
    /// Its network, as asked for. `None` is no NIC at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network: Option<MachineNetwork>,
    /// The disk image its root disk was copied from. With one, the machine
    /// boots by firmware and runs whatever the image holds; without, it boots
    /// the node's kernel on a disk made from its template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    /// Whether it was given cloud-init user data, which is then in
    /// `seed.img` beside its root disk and attached as a second disk. The
    /// data itself is not kept here: it commonly holds a password or a key,
    /// and a machine's record is returned to whoever asks about the machine.
    #[serde(rename = "cloudInit", default)]
    cloud_init: bool,
    /// Whether a machine from an image was asked to run this project's guest
    /// agent, which its seed then carries and installs. A machine from a
    /// template always runs it and does not say so here.
    #[serde(rename = "guestAgent", default)]
    guest_agent: bool,
    /// The coding agents its first boot installs, by provider name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    agents: Vec<String>,
    /// The desktop its first boot installs, if it was asked for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    desktop: Option<desktop::Size>,
    /// Ports of the node that carry connections to ports of its guest. See
    /// ports.rs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ports: Vec<ports::Published>,
}

/// A machine's network: one NIC behind this node's egress gateway, which
/// decides every connection the guest makes. The same rules as a sandbox's.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct MachineNetwork {
    /// Whether it may reach the Internet. The node's default when absent.
    #[serde(
        rename = "allowInternetAccess",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    allow_internet_access: Option<bool>,
    /// Hosts, addresses and CIDRs it may reach whatever the default.
    #[serde(rename = "allowOut", default)]
    allow_out: Vec<String>,
    /// And those it may not.
    #[serde(rename = "denyOut", default)]
    deny_out: Vec<String>,
}

impl MachineNetwork {
    /// The network this asks for, decided now.
    async fn decide(&self, state: &AppState) -> Result<NetworkSpec, String> {
        NetworkRequest {
            allow_internet_access: self.allow_internet_access,
            network: Some(SandboxNetworkConfig {
                allow_out: self.allow_out.clone(),
                deny_out: self.deny_out.clone(),
                ..SandboxNetworkConfig::default()
            }),
            iam: BTreeMap::new(),
        }
        .decide(&state.opts)
        .await
    }
}

/// The MAC of a machine's one NIC. Only its own gateway ever sees it.
const MACHINE_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x00, 0x00, 0x02];

fn root(state: &AppState) -> PathBuf {
    match &state.opts.machine_dir {
        Some(dir) => PathBuf::from(dir),
        None => std::env::temp_dir().join("hv2-sandboxd-machines"),
    }
}

fn dir_of(state: &AppState, id: &str) -> PathBuf {
    root(state).join(id)
}

/// The ID of `team`'s machine named `name`: derived from both, so two teams
/// each have their own machine of a name. Outside a team, from the name alone,
/// as it was before teams.
fn machine_id(team: Option<&TeamId>, name: &str) -> String {
    let volume = hv2_cluster::model::team_volume_id(team, name);
    format!("vm-{}", volume.trim_start_matches("vol-"))
}

impl Stored {
    /// Whether a caller acting for `team` may reach it: anyone without a
    /// team reaches every machine, a team only its own.
    fn reachable_by(&self, team: Option<&TeamId>) -> bool {
        team.is_none_or(|team| self.team.as_ref() == Some(team))
    }
}

/// The team the control plane says the caller acts for, if any.
// The error is the reply, returned by the handler at once.
#[allow(clippy::result_large_err)]
fn caller_team(state: &AppState, headers: &HeaderMap) -> Result<Option<TeamId>, Response> {
    super::creator_team(
        headers,
        state.node.is_some(),
        state
            .opts
            .cluster_token
            .as_ref()
            .is_some_and(|token| !token.is_empty()),
    )
    .map_err(|(status, error)| api_error(status, error))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn load(state: &AppState, id: &str) -> Option<Stored> {
    serde_json::from_slice(&std::fs::read(dir_of(state, id).join("machine.json")).ok()?).ok()
}

fn all(state: &AppState) -> Vec<Stored> {
    let Ok(listing) = std::fs::read_dir(root(state)) else {
        return Vec::new();
    };
    let mut machines: Vec<Stored> = listing
        .flatten()
        .filter_map(|e| std::fs::read(e.path().join("machine.json")).ok())
        .filter_map(|b| serde_json::from_slice(&b).ok())
        .collect();
    machines.sort_by(|a, b| a.name.cmp(&b.name));
    machines
}

/// Written beside, synced, then renamed over.
fn save(state: &AppState, machine: &Stored) -> Result<(), String> {
    let dir = dir_of(state, &machine.id);
    let temporary = dir.join(".machine.json");
    let bytes = serde_json::to_vec_pretty(machine).map_err(|e| e.to_string())?;
    std::fs::write(&temporary, bytes).map_err(|e| format!("{}: {e}", temporary.display()))?;
    std::fs::File::open(&temporary)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&temporary, dir.join("machine.json")).map_err(|e| e.to_string())
}

fn describe(machine: &Stored) -> Value {
    let (running, started) = live(|l| {
        l.get(&machine.id)
            .map(|m| (true, Some(m.started_ms)))
            .unwrap_or((false, None))
    });
    json!({
        "machineID": machine.id,
        "name": machine.name,
        "teamID": machine.team,
        "templateID": machine.template,
        "cpuCount": machine.cpus,
        "memoryMB": machine.memory_mb,
        "diskGiB": machine.disk_gib,
        "autostart": machine.autostart,
        "restartPolicy": machine.restart,
        "desiredState": machine.desired,
        "state": if running { "running" } else { "stopped" },
        "startedAt": started,
        "createdAt": machine.created_ms,
        "network": machine.network,
        "boot": if machine.image.is_some() { "firmware" } else { "kernel" },
        "image": machine.image,
        "cloudInit": machine.cloud_init,
        "guestAgent": machine.guest_agent,
        "agents": machine.agents,
        "desktop": machine.desktop,
        "ports": machine.ports,
    })
}

/// The machine `reference` names for a caller acting for `team`: one of the
/// caller's own by name, or any the caller may reach by its ID. Another
/// team's machine is not found, by either.
fn find(state: &AppState, team: Option<&TeamId>, reference: &str) -> Option<Stored> {
    if !valid_name(reference) {
        return None;
    }
    load(state, &machine_id(team, reference))
        .filter(|machine| machine.team.as_ref() == team)
        .or_else(|| load(state, reference).filter(|machine| machine.reachable_by(team)))
}

/// [`find`], for the caller the request's headers name. A machine that is not
/// the caller's answers as one that does not exist.
// The error is the reply, returned by the handler at once.
#[allow(clippy::result_large_err)]
fn named(state: &AppState, headers: &HeaderMap, name: &str) -> Result<Stored, Response> {
    let team = caller_team(state, headers)?;
    find(state, team.as_ref(), name)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("no machine {name}")))
}

// ── The root disk ───────────────────────────────────────────────────────────

/// One entry of a `newc` cpio archive.
enum CpioEntry {
    Dir(u32),
    File(u32, Vec<u8>),
    Symlink(String),
}

/// The most a template's initramfs may unpack to: the archive is held in
/// memory, and an image is capped well below this when it is pulled.
const MAX_CPIO_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// A cpio entry's name as the path it is kept under: no leading `./` or `/`,
/// no trailing `/` (so `a` and `a/` are one entry, not two), and each
/// component a real name. `None` for the archive's root, and for any name
/// with an empty, `.` or `..` component or a NUL, which no template has.
fn cpio_path(name: &str) -> Option<String> {
    if name.contains('\0') {
        return None;
    }
    let mut parts: Vec<&str> = name.split('/').collect();
    while parts.first().is_some_and(|p| p.is_empty() || *p == ".") {
        parts.remove(0);
    }
    while parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }
    if parts.is_empty() || parts.iter().any(|p| matches!(*p, "" | "." | "..")) {
        return None;
    }
    Some(parts.join("/"))
}

/// The entries of a gzipped `newc` cpio, by path. Device nodes and other
/// special files are skipped: the guest's init mounts devtmpfs over /dev.
fn read_cpio(gz: &[u8]) -> Result<BTreeMap<String, CpioEntry>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(gz)
        .take(MAX_CPIO_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("the template's initramfs is not gzip: {e}"))?;
    if bytes.len() as u64 > MAX_CPIO_BYTES {
        return Err(format!(
            "the template's initramfs unpacks to more than {MAX_CPIO_BYTES} bytes"
        ));
    }
    read_cpio_raw(&bytes, None)
}

/// The rootfs entries of an uncompressed wasm OCI `newc` cpio built by
/// [`crate::initramfs::build_wasm_rootfs`], with the `hv2/root/` prefix
/// stripped so the tree becomes the machine's `/` directly.
fn read_wasm_oci_cpio(raw: &[u8]) -> Result<BTreeMap<String, CpioEntry>, String> {
    if raw.len() as u64 > MAX_CPIO_BYTES {
        return Err(format!(
            "the template's archive is more than {MAX_CPIO_BYTES} bytes"
        ));
    }
    read_cpio_raw(raw, Some("hv2/root/"))
}

/// Parse an uncompressed `newc` cpio archive, resolving shared hardlink data
/// across records of the same inode and optionally keeping only entries below
/// `strip_prefix` (with that prefix removed).
fn read_cpio_raw(
    bytes: &[u8],
    strip_prefix: Option<&str>,
) -> Result<BTreeMap<String, CpioEntry>, String> {
    let field = |header: &[u8], index: usize| -> Result<u32, String> {
        let text = std::str::from_utf8(&header[6 + index * 8..14 + index * 8])
            .map_err(|_| "a cpio header is not ASCII".to_string())?;
        u32::from_str_radix(text, 16).map_err(|_| "a cpio header field is not hex".to_string())
    };
    let pad = |n: usize| (4 - n % 4) % 4;
    let mut entries = BTreeMap::new();
    let mut shared_data: HashMap<u32, Vec<u8>> = HashMap::new();
    let mut deferred_links: Vec<(String, u32, u32)> = Vec::new();
    let mut at = 0usize;
    loop {
        let header = bytes
            .get(at..at + 110)
            .ok_or("the cpio archive ends without a trailer")?;
        if &header[..6] != b"070701" {
            return Err("not a newc cpio archive".into());
        }
        let ino = field(header, 0)?;
        let mode = field(header, 1)?;
        let nlink = field(header, 4)?;
        let size = field(header, 6)? as usize;
        let name_size = field(header, 11)? as usize;
        let name_at = at + 110;
        let name = bytes
            .get(name_at..name_at + name_size.saturating_sub(1))
            .ok_or("a cpio name runs past the end")?;
        let name = String::from_utf8_lossy(name).into_owned();
        let data_at = name_at + name_size + pad(110 + name_size);
        let data = bytes
            .get(data_at..data_at + size)
            .ok_or("a cpio file runs past the end")?
            .to_vec();
        at = data_at + size + pad(size);
        if name == "TRAILER!!!" {
            break;
        }
        let Some(mut path) = cpio_path(&name) else {
            continue;
        };
        if let Some(prefix) = strip_prefix {
            let Some(rest) = path.strip_prefix(prefix) else {
                continue;
            };
            let Some(clean) = cpio_path(rest) else {
                continue;
            };
            path = clean;
        }
        let permissions = mode & 0o7777;
        let entry = match mode & 0o170_000 {
            0o040_000 => CpioEntry::Dir(permissions),
            0o100_000 => {
                if nlink > 1 {
                    if !data.is_empty() {
                        shared_data.insert(ino, data.clone());
                    } else {
                        deferred_links.push((path.clone(), permissions, ino));
                    }
                }
                CpioEntry::File(permissions, data)
            }
            0o120_000 => CpioEntry::Symlink(String::from_utf8_lossy(&data).into_owned()),
            _ => continue,
        };
        entries.insert(path, entry);
    }
    for (path, permissions, ino) in deferred_links {
        if let Some(data) = shared_data.get(&ino) {
            if matches!(entries.get(&path), Some(CpioEntry::File(_, existing)) if existing.is_empty())
            {
                entries.insert(path, CpioEntry::File(permissions, data.clone()));
            }
        }
    }
    Ok(entries)
}

/// Why a template's tree cannot be written to the host's disk.
fn unsafe_path(path: &str) -> String {
    format!(
        "the template is refused: {path:?} is below a symbolic link (or a file) the template \
         itself made, which a tree written to this host's disk must never follow"
    )
}

/// `openat` for a directory of the tree, never following a symlink: the
/// component is opened as itself or not at all. Made, mode 0700, when absent
/// and `create`.
fn open_tree_dir(
    parent: &std::os::fd::OwnedFd,
    name: &str,
    create: bool,
    whole: &str,
) -> Result<std::os::fd::OwnedFd, String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let c_name = std::ffi::CString::new(name).map_err(|_| unsafe_path(whole))?;
    for _ in 0..2 {
        // SAFETY: `parent` is an open directory, `c_name` a NUL-terminated
        // string that outlives the call; the result is checked.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            // SAFETY: a new descriptor `openat` returned, owned by nothing else.
            return Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOENT) if create => {
                // SAFETY: as above.
                let made = unsafe { libc::mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o700) };
                if made != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EEXIST) {
                        return Err(format!("{whole}: {err}"));
                    }
                }
            }
            // A symlink (ELOOP, or ENOTDIR with O_DIRECTORY) or a file.
            Some(libc::ELOOP | libc::ENOTDIR) => return Err(unsafe_path(whole)),
            _ => return Err(format!("{whole}: {err}")),
        }
    }
    Err(format!("{whole}: the directory would not stay made"))
}

/// Walk to the directory that holds `path`'s last component, from `root`,
/// opening each parent without following a symlink.
fn open_parent<'a>(
    root: &std::os::fd::OwnedFd,
    path: &'a str,
    create: bool,
) -> Result<(std::os::fd::OwnedFd, &'a str), String> {
    use std::os::fd::AsFd;
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.iter().any(|p| matches!(*p, "" | "." | "..")) {
        return Err(unsafe_path(path));
    }
    let last = parts.pop().ok_or_else(|| unsafe_path(path))?;
    let mut dir = root
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| e.to_string())?;
    for part in parts {
        dir = open_tree_dir(&dir, part, create, path)?;
    }
    Ok((dir, last))
}

/// Write `entries` below `tree`, an empty directory this process made, so that
/// nothing a template says can reach outside it.
///
/// The template is somebody else's image, and its entries are written to
/// this host's disk before `mkfs.ext4` packs them: a symlink entry followed by
/// a file below it would, through a path, write wherever the link points --
/// `/etc/cron.d`, as the node's user. So no path is ever looked up whole. Each
/// directory is opened from the one above it, `O_NOFOLLOW`, and a symlink
/// there, or a file where a directory belongs, refuses the whole template;
/// files are made `O_CREAT | O_EXCL | O_NOFOLLOW`, and every mode is set on
/// the descriptor, not on a path. The tree is private to the node's user
/// (0700), as is every directory in it until all is written, because a guest
/// file may be setuid.
fn write_tree(tree: &FsPath, entries: &BTreeMap<String, CpioEntry>) -> Result<(), String> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::PermissionsExt;

    let c_tree = std::ffi::CString::new(tree.as_os_str().as_encoded_bytes())
        .map_err(|_| format!("{}: a NUL in the path", tree.display()))?;
    // SAFETY: a NUL-terminated path that outlives the call; the result is checked.
    let fd = unsafe {
        libc::open(
            c_tree.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "{}: {}",
            tree.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: a new descriptor `open` returned, owned by nothing else.
    let root = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };

    let mut dirs: Vec<(&str, u32)> = Vec::new();
    for (path, entry) in entries {
        // The parents come first in a BTreeMap, so a link is always made
        // before anything below it -- and then refuses what is below it.
        let (parent, name) = open_parent(&root, path, true)?;
        let c_name = std::ffi::CString::new(name).map_err(|_| unsafe_path(path))?;
        match entry {
            CpioEntry::Dir(mode) => {
                // Mode 0700 until everything is in: a directory of mode 0 or
                // 0555 would turn away the files below it.
                drop(open_tree_dir(&parent, name, true, path)?);
                dirs.push((path, *mode));
            }
            CpioEntry::File(mode, data) => {
                let private: libc::c_uint = 0o600;
                // SAFETY: as above; `O_EXCL` makes the open fail on anything
                // already there, a symlink included, and never follow it.
                let fd = unsafe {
                    libc::openat(
                        parent.as_raw_fd(),
                        c_name.as_ptr(),
                        libc::O_WRONLY
                            | libc::O_CREAT
                            | libc::O_EXCL
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC,
                        private,
                    )
                };
                if fd < 0 {
                    return Err(format!("{path}: {}", std::io::Error::last_os_error()));
                }
                // SAFETY: a new descriptor, owned by nothing else.
                let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
                file.write_all(data).map_err(|e| format!("{path}: {e}"))?;
                // `fchmod`: the descriptor, not the path.
                file.set_permissions(std::fs::Permissions::from_mode(*mode))
                    .map_err(|e| format!("{path}: {e}"))?;
            }
            CpioEntry::Symlink(to) => {
                let c_to = std::ffi::CString::new(to.as_str()).map_err(|_| unsafe_path(path))?;
                // SAFETY: as above.
                let made =
                    unsafe { libc::symlinkat(c_to.as_ptr(), parent.as_raw_fd(), c_name.as_ptr()) };
                if made != 0 {
                    return Err(format!("{path}: {}", std::io::Error::last_os_error()));
                }
            }
        }
    }
    // The directories' own modes, deepest first so that a parent is still
    // open to the node's user while its children are set.
    for (path, mode) in dirs.into_iter().rev() {
        let (parent, name) = open_parent(&root, path, false)?;
        let dir = open_tree_dir(&parent, name, false, path)?;
        // SAFETY: an open descriptor of a directory.
        if unsafe { libc::fchmod(dir.as_raw_fd(), mode as libc::mode_t) } != 0 {
            return Err(format!("{path}: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Make `image`: `size_gib` sparse, ext4, holding `entries`.
fn build_root_from_entries(
    entries: &BTreeMap<String, CpioEntry>,
    image: &FsPath,
    size_gib: u64,
) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    let tree = image.with_extension("tree");
    let _ = std::fs::remove_dir_all(&tree);
    // Private: the tree may briefly hold a setuid file, which another local
    // user must not be able to reach and run.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&tree)
        .map_err(|e| format!("{}: {e}", tree.display()))?;
    let result = (|| {
        write_tree(&tree, entries)?;
        std::fs::File::create_new(image)
            .and_then(|f| f.set_len(size_gib * 1024 * 1024 * 1024))
            .map_err(|e| format!("{}: {e}", image.display()))?;
        let out = std::process::Command::new("mkfs.ext4")
            .args(["-F", "-q", "-L", "root", "-d"])
            .arg(&tree)
            .arg(image)
            .output()
            .map_err(|e| format!("running mkfs.ext4 (is e2fsprogs installed?): {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "mkfs.ext4 failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    })();
    let _ = std::fs::remove_dir_all(&tree);
    result
}

/// Make `image`: `size_gib` sparse, ext4, holding the template's file tree.
fn build_root(initrd: &FsPath, image: &FsPath, size_gib: u64) -> Result<(), String> {
    let gz = std::fs::read(initrd).map_err(|e| format!("{}: {e}", initrd.display()))?;
    let entries = read_cpio(&gz)?;
    build_root_from_entries(&entries, image, size_gib)
}

/// Make `image`: `size_gib` sparse, ext4, holding a `linux/arm64` OCI wasm
/// template's file tree (from `hv2/root/` in its `.cpio`).
fn build_wasm_oci_root(cpio: &FsPath, image: &FsPath, size_gib: u64) -> Result<(), String> {
    let raw = std::fs::read(cpio).map_err(|e| format!("{}: {e}", cpio.display()))?;
    let entries = read_wasm_oci_cpio(&raw)?;
    build_root_from_entries(&entries, image, size_gib)
}

/// Make `image`: `size_gib` sparse, ext4, seeded from a wasm kernel's bundled
/// initramfs plus the node's aarch64 `hv2-guest-agentd`.
fn build_wasm_base_root(
    proc_cfg: &crate::process_backend::ProcessConfig,
    kernel: &FsPath,
    image: &FsPath,
    size_gib: u64,
) -> Result<(), String> {
    std::fs::File::create_new(image)
        .and_then(|f| f.set_len(size_gib * 1024 * 1024 * 1024))
        .map_err(|e| format!("{}: {e}", image.display()))?;
    let out = std::process::Command::new("mkfs.ext4")
        .args(["-F", "-q", "-L", "root"])
        .arg(image)
        .output()
        .map_err(|e| format!("running mkfs.ext4 (is e2fsprogs installed?): {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "mkfs.ext4 failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    crate::process_backend::seed_wasm_root_disk(proc_cfg, kernel, image)
}

// ── Lifecycle ───────────────────────────────────────────────────────────────

/// Boot `machine` from its root disk. The caller holds [`OPS`].
async fn boot(state: &Arc<AppState>, machine: &Stored) -> Result<(), String> {
    if live(|l| l.contains_key(&machine.id)) {
        return Ok(());
    }
    let slot = reserve(state, None, machine.cpus).await?;
    if crate::is_wasm(state) {
        return boot_wasm(state, machine, slot).await;
    }
    if machine.image.is_some() {
        return boot_firmware(state, machine, slot).await;
    }
    let cid = {
        let mut next = state.next_cid.lock();
        let cid = *next;
        *next += 1;
        super::GUEST_CID_BASE + cid
    };
    let sized = Sizes {
        cpus: machine.cpus,
        memory_mb: machine.memory_mb,
    }
    .applied(&state.opts);
    let image = dir_of(state, &machine.id).join("root.img");
    // Decided at every boot, as a sandbox's is on resume: the node's default
    // and reserved ranges may have changed since.
    let spec = match &machine.network {
        Some(network) => Some(network.decide(state).await?),
        None => None,
    };
    let (vm, nic) = new_vm(
        &sized,
        None,
        &machine.id,
        cid,
        spec.is_some().then_some(MACHINE_MAC),
        Some((image.as_path(), machine.id.as_str())),
    )
    .await?;
    let vm = Arc::new(vm);
    if let Err(e) = vm.launch().await {
        let _ = vm.stop().await;
        return Err(format!("launching: {e}"));
    }
    if let Err(e) = vm.ping_guest(BOOT_TIMEOUT).await {
        let report = super::guest_report(&vm).await;
        let _ = vm.stop().await;
        return Err(format!("the guest never answered: {e}; {report}"));
    }
    // A machine is shielded as a sandbox is: before anything is run in it.
    super::guest_shields::push_now(state, &machine.id, &vm).await;
    let network = match (spec, nic) {
        (Some(spec), Some(device)) => {
            // The guest is configured at every boot, by a script that is safe
            // to run again on a disk that kept the last boot's changes.
            match start_network(state, &machine.id, &vm, device, spec, false, false, None).await {
                Ok(network) => {
                    if let Err(e) =
                        configure_network(&vm, network.gateway.ca_pem().as_deref()).await
                    {
                        network.bridge.abort();
                        let _ = vm.stop().await;
                        return Err(e);
                    }
                    Some(network)
                }
                Err(e) => {
                    let _ = vm.stop().await;
                    return Err(e);
                }
            }
        }
        _ => None,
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

/// Boot a persistent wasm machine from its ext4 `root.img` (`/dev/wda`).
/// The caller holds [`OPS`].
async fn boot_wasm(state: &Arc<AppState>, machine: &Stored, slot: Slot) -> Result<(), String> {
    if machine.image.is_some() {
        return Err("disk images with firmware boot require --backend vm".to_string());
    }
    let proc_cfg = state
        .process
        .as_ref()
        .filter(|_| crate::is_wasm(state))
        .ok_or_else(|| "booting a wasm machine requires --backend wasm".to_string())?;
    let kernel = {
        let initrds = state.initrds.read();
        initrds
            .get(&machine.template)
            .or_else(|| initrds.get("base"))
            .cloned()
            .ok_or_else(|| format!("no wasm kernel for template {}", machine.template))?
    };
    let image = dir_of(state, &machine.id).join("root.img");
    let spec = match &machine.network {
        Some(network) => Some(network.decide(state).await?),
        None => None,
    };
    let run_dir = crate::process_backend::next_wasm_run_dir(proc_cfg);
    let (net_sock, live_net, wake_slot) = match spec {
        Some(spec) => {
            let (sock, net, slot, _) = crate::start_wasm_network(
                state,
                &run_dir,
                &machine.id,
                spec,
                false,
                machine.team.as_ref(),
            )?;
            (Some(sock), Some(net), Some(slot))
        }
        None => (None, None, None),
    };
    let vm = match crate::process_backend::start_wasm_machine_from_disk(
        proc_cfg,
        FsPath::new(&kernel),
        &image,
        machine.memory_mb,
        BOOT_TIMEOUT,
        net_sock.as_deref(),
        Some(&run_dir),
    )
    .await
    {
        Ok(vm) => Arc::new(vm),
        Err(e) => {
            if let Some(network) = live_net {
                network.bridge.abort();
            }
            return Err(e);
        }
    };
    if let (Some(slot), Some(waker)) = (wake_slot, vm.wasm_waker()) {
        let _ = slot.set(waker);
    }
    // A machine is shielded as a sandbox is: before anything is run in it.
    super::guest_shields::push_now(state, &machine.id, &vm).await;
    if let Some(network) = &live_net {
        if let Err(e) =
            super::configure_wasm_guest_network(&vm, network.gateway.ca_pem().as_deref()).await
        {
            network.bridge.abort();
            let _ = vm.stop().await;
            return Err(e);
        }
    }
    live(|l| {
        l.insert(
            machine.id.clone(),
            Live {
                vm,
                _slot: slot,
                started_ms: now_ms(),
                network: live_net,
                agent: true,
            },
        )
    });
    tracing::info!("wasm machine {} is running", machine.name);
    Ok(())
}

/// Point a machine's guest at its gateway's resolver and make it trust the
/// egress CA, when there is one.
///
/// Unlike a sandbox's, this runs at every boot on a disk that persists, so it
/// changes nothing it already did: the CA is appended to the trust bundle only
/// when the bundle does not hold it.
async fn configure_network(vm: &AgentVM, ca: Option<&str>) -> Result<(), String> {
    let mut script = String::from("mkdir -p /etc && ln -sf /proc/net/pnp /etc/resolv.conf");
    // A line of the certificate's base64 body: enough to recognise it by.
    let marker = ca.and_then(crate::guest_setup::ca_marker);
    if let (Some(ca), Some(marker)) = (ca, marker) {
        script.push_str(&format!(
            " && mkdir -p /etc/ssl/certs && {{ grep -qF '{marker}' /etc/ssl/certs/ca-certificates.crt 2>/dev/null || printf '%s' '{ca}' >> /etc/ssl/certs/ca-certificates.crt; }}"
        ));
    }
    let setup = match vm
        .exec_in_guest(
            "/bin/sh",
            &["-c".to_string(), script],
            Duration::from_secs(10),
        )
        .await
    {
        Ok(setup) => setup,
        // An image whose agent is its init links resolv.conf itself; only the
        // CA is left, and that goes in through the agent's file writes.
        Err(e) if crate::guest_setup::guest_has_no_shell(&e.to_string()) => {
            return match ca {
                Some(ca) => crate::guest_setup::append_ca_without_shell(vm, ca).await,
                None => Ok(()),
            };
        }
        Err(e) => return Err(format!("configuring the guest's network: {e}")),
    };
    if setup.exit_code != Some(0) {
        return Err(format!(
            "configuring the guest's network exited {:?}: {}",
            setup.exit_code, setup.stderr
        ));
    }
    Ok(())
}

/// Boot a machine made from a disk image: firmware, entered by PVH, finds the
/// disk on the PCI bus and starts whatever bootloader its EFI partition
/// holds. The caller holds [`OPS`].
///
/// Nothing here waits for the guest. A stock image has no agent to answer,
/// so the machine is running once its vCPU is; its console says how far the
/// guest got.
async fn boot_firmware(state: &Arc<AppState>, machine: &Stored, slot: Slot) -> Result<(), String> {
    let firmware = state
        .opts
        .firmware
        .as_deref()
        .ok_or("this node has no --firmware to boot an image with")?;
    let image = dir_of(state, &machine.id).join("root.img");
    // What lets the node talk to an agent in the guest. Without it every
    // ping and exec is refused on this side, whatever the guest is running:
    // the first machine given an agent had it installed, started and
    // listening, and was never heard from.
    let mut capabilities = hv2_agent::CapabilitySet::default();
    if machine.guest_agent {
        capabilities.add(hv2_agent::Capability::GuestExec);
    }
    let vm = AgentVM::builder()
        .name(machine.id.clone())
        .cpu_cores(machine.cpus)
        .memory_mb(machine.memory_mb)
        .capabilities(capabilities)
        .boot(hv2_core::BootSource::pvh(firmware))
        .build()
        .await
        .map_err(|e| format!("building the VM: {e}"))?;
    vm.vm()
        .attach_block_pci(&image, false, &machine.id)
        .await
        .map_err(|e| format!("attaching the disk: {e}"))?;
    // The channel its agent answers on, when it is to run one: vsock over
    // PCI, which a distribution's kernel has a driver for and finds by
    // walking the bus. On an interrupt line of its own, not the network
    // device's.
    if machine.guest_agent {
        let cid = {
            let mut next = state.next_cid.lock();
            let cid = *next;
            *next += 1;
            super::GUEST_CID_BASE + cid
        };
        vm.vm()
            .attach_vsock_pci_at(cid, hv2_core::VM::VSOCK_PCI_BAR_BASE, AGENT_PCI_IRQ)
            .await
            .map_err(|e| format!("attaching the agent's channel: {e}"))?;
    }
    // Its first-boot instructions, when it was given any: a second disk,
    // read-only, that cloud-init in the image finds by its label.
    if machine.cloud_init || machine.guest_agent {
        vm.vm()
            .attach_seed_pci(&dir_of(state, &machine.id).join("seed.img"), "cidata")
            .await
            .map_err(|e| format!("attaching the cloud-init seed: {e}"))?;
    }
    // Its network, when it has one: a NIC on the PCI bus, where a stock
    // operating system looks, behind the same gateway a template machine's
    // is. The guest is not configured from here -- there is no agent to do
    // it -- and asks the gateway for its address by DHCP.
    let spec = match &machine.network {
        Some(network) => Some(network.decide(state).await?),
        None => None,
    };
    let nic = match &spec {
        Some(_) => Some(
            vm.vm()
                .attach_net_pci(MACHINE_MAC)
                .await
                .map_err(|e| format!("attaching the network device: {e}"))?,
        ),
        None => None,
    };
    let vm = Arc::new(vm);
    let network = match (spec, nic) {
        (Some(spec), Some(device)) => {
            device.lock().set_host_offloads(!state.opts.no_net_offload);
            Some(start_network(state, &machine.id, &vm, device, spec, false, false, None).await?)
        }
        _ => None,
    };
    if let Err(e) = vm.launch().await {
        if let Some(network) = &network {
            network.bridge.abort();
        }
        let _ = vm.stop().await;
        return Err(format!("launching: {e}"));
    }
    let started_ms = now_ms();
    live(|l| {
        l.insert(
            machine.id.clone(),
            Live {
                vm,
                _slot: slot,
                started_ms,
                network,
                agent: false,
            },
        )
    });
    tracing::info!("machine {} is running from firmware", machine.name);
    if machine.guest_agent {
        tokio::spawn(await_agent(
            machine.id.clone(),
            machine.name.clone(),
            started_ms,
        ));
    }
    Ok(())
}

/// The interrupt line an image machine's agent channel raises. The disk, the
/// network device and the seed have the other three PCI uses here.
const AGENT_PCI_IRQ: u8 = 7;

/// How long a machine's agent has to answer after the machine starts. A
/// first boot installs it at the end of cloud-init, which is tens of seconds
/// in and can be minutes on a slow host.
const AGENT_WAIT: Duration = Duration::from_secs(600);

/// Wait for the guest agent of the machine `id`, started at `started_ms`, to
/// answer, and mark the machine as running one when it does.
///
/// The machine is running before its agent is: a distribution starts the
/// agent late, and on a first boot has to install it first. Until then
/// `exec` says there is no agent yet, and after then it works. A machine
/// that was stopped or started again in the meantime is another boot, and
/// this one's wait ends.
async fn await_agent(id: String, name: String, started_ms: u64) {
    let deadline = Instant::now() + AGENT_WAIT;
    loop {
        let Some(vm) = live(|l| {
            l.get(&id)
                .filter(|m| m.started_ms == started_ms)
                .map(|m| Arc::clone(&m.vm))
        }) else {
            return;
        };
        match vm.ping_guest(Duration::from_secs(5)).await {
            Ok(_) => {
                let marked = live(|l| match l.get_mut(&id) {
                    Some(m) if m.started_ms == started_ms => {
                        m.agent = true;
                        true
                    }
                    _ => false,
                });
                if marked {
                    tracing::info!("machine {name}: its guest agent answered");
                }
                return;
            }
            // Not a guest that has not started its agent yet: the node is
            // not allowed to ask, and waiting will not change that.
            Err(hv2_agent::AgentError::PermissionDenied(why)) => {
                tracing::error!("machine {name}: cannot reach its guest agent: {why}");
                return;
            }
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                "machine {name}: its guest agent did not answer in {AGENT_WAIT:?}; exec stays \
                 unavailable until it is started again"
            );
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Copy the image `name` from the node's image directory to `root`, grown to
/// `size_gib` when that is larger. Returns the disk's size in GiB, rounded up.
///
/// Growing the file does not grow the partitions in it; an image that
/// resizes itself at first boot (as cloud images do) uses the space.
fn copy_image(source: &FsPath, root: &FsPath, size_gib: Option<u64>) -> Result<u64, String> {
    const GIB: u64 = 1 << 30;
    let bytes = std::fs::copy(source, root).map_err(|e| format!("copying the image: {e}"))?;
    let wanted = size_gib.map_or(bytes, |gib| gib * GIB);
    if wanted < bytes {
        return Err(format!(
            "diskGiB is smaller than the image ({} MiB)",
            bytes.div_ceil(1 << 20)
        ));
    }
    if wanted > bytes {
        std::fs::OpenOptions::new()
            .write(true)
            .open(root)
            .and_then(|file| file.set_len(wanted))
            .map_err(|e| format!("growing the disk: {e}"))?;
    }
    Ok(wanted.div_ceil(GIB))
}

/// The image `name` in the node's image directory, if it is a plain file name
/// of a file that is there.
fn image_path(state: &AppState, name: &str) -> Result<PathBuf, String> {
    let dir = state
        .opts
        .image_dir
        .as_deref()
        .ok_or("this node has no --image-dir to create machines from")?;
    let plain = !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'));
    if !plain {
        return Err(format!(
            "image {name:?}: a file name of letters, digits, -, _ and ."
        ));
    }
    let path = PathBuf::from(dir).join(name);
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!("no image {name}"))
    }
}

/// Stop `id`'s VM, its filesystems synced first when its guest has an agent
/// to ask. The caller holds [`OPS`]. Reverse connections waiting on or carried
/// from its guest close with it: nothing else would end them.
async fn halt(state: &AppState, id: &str) {
    let Some(running) = live(|l| l.remove(id)) else {
        return;
    };
    super::forwards::stop(state, id);
    if running.agent {
        // On `--backend wasm`, `iu` is stopped by signal with no disk flush
        // hook of its own: remounting `/` read-only after `sync` checkpoints
        // the ext4 journal cleanly so immediate offline `debugfs` snapshot
        // reads and `e2fsck` see every write.
        let cmd = if crate::is_wasm(state) {
            "sync; mount -o remount,ro / 2>/dev/null || true"
        } else {
            "sync"
        };
        let _ = running
            .vm
            .exec_in_guest(
                "/bin/sh",
                &["-c".to_string(), cmd.to_string()],
                Duration::from_secs(15),
            )
            .await;
    }
    if let Err(e) = running.vm.stop().await {
        tracing::warn!("stopping machine {id}: {e}");
    }
}

/// Bring machines back after this daemon starts, then watch for guests that
/// stop by themselves, restarting them by their policy.
pub(crate) async fn supervise(state: Arc<AppState>) {
    // Before any machine is started: the runs kept from before, so a new one
    // takes the next ID; and a published port is listened on whether or not
    // its machine is running.
    runs::keep_in(root(&state));
    ports::restore(&state).await;
    {
        let _ops = OPS.lock().await;
        for mut machine in all(&state) {
            if machine.desired != Desired::Running {
                continue;
            }
            if !machine.autostart {
                machine.desired = Desired::Stopped;
                let _ = save(&state, &machine);
                continue;
            }
            match boot(&state, &machine).await {
                Ok(()) => tracing::info!("machine {} started with the daemon", machine.name),
                Err(e) => tracing::warn!("machine {} did not start: {e}", machine.name),
            }
        }
    }
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let stopped: Vec<String> = live(|l| {
            l.iter()
                .filter(|(_, m)| m.vm.state() == hv2_core::VMState::Stopped)
                .map(|(id, _)| id.clone())
                .collect()
        });
        for id in stopped {
            let _ops = OPS.lock().await;
            // Rechecked under the lock: a stop or restart may have run.
            // Whether the guest turned itself off, where it stopped at all.
            let stopped = live(|l| {
                l.get(&id)
                    .filter(|m| m.vm.state() == hv2_core::VMState::Stopped)
                    .map(|m| m.vm.powered_off())
            });
            let Some(powered_off) = stopped else {
                continue;
            };
            live(|l| l.remove(&id));
            super::forwards::stop(&state, &id);
            let Some(mut machine) = load(&state, &id) else {
                continue;
            };
            if machine.desired != Desired::Running {
                continue;
            }
            // A guest that turned itself off asked to be off. Restarting it
            // because its policy says "always" would make `poweroff` inside
            // a machine a way to reboot it, and nothing else.
            if powered_off {
                tracing::info!(
                    "machine {}: its guest turned itself off; leaving it off",
                    machine.name
                );
                machine.desired = Desired::Stopped;
                let _ = save(&state, &machine);
                continue;
            }
            let allowed = machine.restart == RestartPolicy::Always && admit_restart(&id);
            if !allowed {
                tracing::warn!(
                    "machine {}: its guest stopped; leaving it stopped",
                    machine.name
                );
                machine.desired = Desired::Stopped;
                let _ = save(&state, &machine);
                continue;
            }
            tracing::info!(
                "machine {}: its guest stopped by itself; restarting it",
                machine.name
            );
            if let Err(e) = boot(&state, &machine).await {
                tracing::warn!("machine {}: restart failed: {e}", machine.name);
            }
        }
    }
}

fn admit_restart(id: &str) -> bool {
    let mut guard = RESTARTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let recent = guard
        .get_or_insert_with(HashMap::new)
        .entry(id.to_string())
        .or_default();
    let now = Instant::now();
    while recent
        .front()
        .is_some_and(|t| now.duration_since(*t) > RESTART_WINDOW)
    {
        recent.pop_front();
    }
    if recent.len() >= MAX_RESTARTS {
        return false;
    }
    recent.push_back(now);
    true
}

// ── The API ─────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub(crate) struct NewMachine {
    name: String,
    #[serde(rename = "templateID")]
    template: Option<String>,
    #[serde(rename = "cpuCount")]
    cpus: Option<u32>,
    #[serde(rename = "memoryMB")]
    memory_mb: Option<u64>,
    #[serde(rename = "diskGiB")]
    disk_gib: Option<u64>,
    autostart: Option<bool>,
    #[serde(rename = "restartPolicy")]
    restart: Option<RestartPolicy>,
    start: Option<bool>,
    network: Option<MachineNetwork>,
    /// A raw disk image in the node's image directory to boot by firmware.
    image: Option<String>,
    /// cloud-init user data for a machine from an image: a `#cloud-config`
    /// document or a script, given to the guest on a seed disk with the
    /// machine's name as its hostname.
    #[serde(rename = "userData")]
    user_data: Option<String>,
    /// Run this project's guest agent in a machine from an image, so that
    /// `exec` works in it. The node installs it through cloud-init, so the
    /// image must run cloud-init and systemd, and the node must have been
    /// given the agent's binary.
    #[serde(rename = "guestAgent")]
    guest_agent: Option<bool>,
    /// Coding agents to install at first boot, by a prompt's provider name
    /// (`claude`, `codex`), for a machine from an image with `guestAgent`.
    #[serde(default)]
    agents: Vec<String>,
    /// A desktop, and computer use on it: `true` for the default size, or
    /// `{"width", "height"}`. For a machine from an image with `guestAgent`.
    desktop: Option<desktop::Asked>,
}

/// How many processors a new machine has, or why what was asked cannot be.
///
/// Decided when the machine is created. A count the hypervisor will not
/// start was once stored and found out at the machine's first boot.
///
/// A machine from an image that does not say has one, not the node's
/// default: its image was made for some machine, and one processor is the
/// one every image runs on. It is given as many as it asks for; its kernel
/// finds them through the ACPI tables its firmware hands on.
fn decide_cpus(asked: Option<u32>, from_image: bool, node: u32) -> Result<u32, String> {
    let most = hv2_core::boot::mptable::MAX_CPUS;
    match asked {
        Some(cpus) if !(1..=most).contains(&cpus) => {
            Err(format!("cpuCount is 1 to {most}, not {cpus}"))
        }
        Some(cpus) => Ok(cpus),
        None if from_image => Ok(1),
        None => Ok(node.clamp(1, most)),
    }
}

/// `POST /machines`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut req): Json<NewMachine>,
) -> Response {
    let wasm = crate::is_wasm(&state);
    if state.process.is_some() && !wasm {
        return api_error(
            StatusCode::NOT_IMPLEMENTED,
            "machines require --backend vm or --backend wasm",
        );
    }
    if wasm && req.image.is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "disk images with firmware boot require --backend vm",
        );
    }
    let team = match caller_team(&state, &headers) {
        Ok(team) => team,
        Err(response) => return response,
    };
    if !valid_name(&req.name) {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!(
                "machine name {:?}: letters, digits, - and _, up to 63",
                req.name
            ),
        );
    }
    // From a disk image, booted by firmware; or from a template, on the
    // node's kernel.
    let source = match &req.image {
        Some(image) => {
            if req.template.is_some() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "give image or templateID, not both",
                );
            }
            if state.opts.firmware.is_none() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "this node has no --firmware to boot an image with",
                );
            }
            match image_path(&state, image) {
                Ok(path) => path,
                Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
            }
        }
        None => {
            let template = req.template.clone().unwrap_or_else(|| "base".into());
            match state.initrds.read().get(&template).cloned() {
                Some(initrd) => PathBuf::from(initrd),
                None => return api_error(StatusCode::NOT_FOUND, format!("no template {template}")),
            }
        }
    };
    let template = match &req.image {
        Some(_) => String::new(),
        None => req.template.clone().unwrap_or_else(|| "base".into()),
    };
    let from_image = req.image.is_some();
    // Only an image has a cloud-init to read it. A template machine's root
    // disk is this project's guest, configured by its agent; taking the
    // field and doing nothing with it would be a setting that reads as
    // applied.
    if req.user_data.is_some() && !from_image {
        return api_error(
            StatusCode::BAD_REQUEST,
            "userData is for a machine from an image, whose cloud-init reads it",
        );
    }
    if req
        .user_data
        .as_ref()
        .is_some_and(|data| data.len() > seed::MAX_USER_DATA)
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("userData is at most {} KiB", seed::MAX_USER_DATA / 1024),
        );
    }
    // The agent's binary, read now: a machine that asks for an agent this
    // node cannot give is refused, not created without one.
    let wants_agent = req.guest_agent.unwrap_or(false);
    if wants_agent && !from_image {
        return api_error(
            StatusCode::BAD_REQUEST,
            "guestAgent is for a machine from an image; a machine from a template always \
             runs the agent",
        );
    }
    // The coding agents to install, each by the name a prompt uses: they
    // are installed with the guest agent, and prompts reach them through it.
    let (mut agents, mut coding_agents) = (Vec::new(), Vec::<&'static str>::new());
    for name in &req.agents {
        let Some((short, package)) = seed::CODING_AGENTS.iter().find(|(n, _)| n == name) else {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("no coding agent {name:?}: claude or codex"),
            );
        };
        if !coding_agents.contains(package) {
            agents.push(short.to_string());
            coding_agents.push(*package);
        }
    }
    if !coding_agents.is_empty() && !wants_agent {
        return api_error(
            StatusCode::BAD_REQUEST,
            "agents are installed and prompted through the guest agent: create the machine \
             from an image with guestAgent",
        );
    }
    let desktop = match req.desktop.as_ref().map(desktop::Asked::size).transpose() {
        Ok(size) => size,
        Err(why) => return api_error(StatusCode::BAD_REQUEST, why),
    };
    if desktop.is_some() && !wants_agent {
        return api_error(
            StatusCode::BAD_REQUEST,
            "a desktop is installed and used through the guest agent: create the machine \
             from an image with guestAgent",
        );
    }
    let agent = if wants_agent {
        let Some(path) = state.opts.guest_agent.as_deref() else {
            return api_error(
                StatusCode::BAD_REQUEST,
                "this node has no --guest-agent to put in a machine from an image",
            );
        };
        match std::fs::read(path) {
            Ok(binary) if binary.len() <= seed::MAX_AGENT && binary.starts_with(b"\x7fELF") => {
                Some(binary)
            }
            Ok(binary) => {
                return api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "this node's --guest-agent is not a usable binary: {} bytes, and an \
                         ELF of at most {} MiB is needed",
                        binary.len(),
                        seed::MAX_AGENT >> 20
                    ),
                )
            }
            Err(e) => {
                return api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("reading this node's --guest-agent: {e}"),
                )
            }
        }
    } else {
        None
    };
    let asked_gib = req.disk_gib;
    let disk_gib = req.disk_gib.unwrap_or(8);
    if !(1..=2048).contains(&disk_gib) {
        return api_error(StatusCode::BAD_REQUEST, "diskGiB is 1 to 2048");
    }
    if let Some(network) = &req.network {
        // Refused now, not at its first boot.
        if let Err(e) = network.decide(&state).await {
            return api_error(StatusCode::BAD_REQUEST, format!("network: {e}"));
        }
    }
    let node = Sizes::of(&state.opts);
    let cpus = if wasm {
        match req.cpus {
            Some(1) | None => 1,
            Some(_) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "a wasm machine has one vCPU; omit cpuCount or set it to 1",
                );
            }
        }
    } else {
        match decide_cpus(req.cpus, from_image, node.cpus) {
            Ok(cpus) => cpus,
            Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
        }
    };
    let wasm_oci_cpio = if wasm {
        state.wasm_initrds.read().get(&template).cloned()
    } else {
        None
    };
    let wasm_cfg = if wasm { state.process.clone() } else { None };
    let mut machine = Stored {
        id: machine_id(team.as_ref(), &req.name),
        name: req.name,
        team,
        template,
        cpus,
        memory_mb: req
            .memory_mb
            .unwrap_or(node.memory_mb)
            .clamp(128, 1024 * 1024),
        disk_gib,
        autostart: req.autostart.unwrap_or(true),
        restart: req.restart.unwrap_or_default(),
        desired: Desired::Stopped,
        created_ms: now_ms(),
        network: req.network,
        image: req.image,
        cloud_init: req.user_data.is_some(),
        guest_agent: wants_agent,
        agents,
        desktop,
        ports: Vec::new(),
    };
    let dir = dir_of(&state, &machine.id);
    if let Err(e) = std::fs::create_dir_all(root(&state)) {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return api_error(
                StatusCode::CONFLICT,
                format!("machine {} exists", machine.name),
            );
        }
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
    let image = dir.join("root.img");
    let seed_path = dir.join("seed.img");
    let (seed_id, seed_name) = (machine.id.clone(), machine.name.clone());
    let user_data = req.user_data.take();
    let built = tokio::task::spawn_blocking(move || {
        // The instance ID is the machine's own, so cloud-init does its
        // first-boot steps once in the machine's life and not at each start.
        if user_data.is_some() || agent.is_some() {
            seed::Seed {
                instance_id: &seed_id,
                hostname: &seed_name,
                user_data: user_data.as_deref(),
                agent: agent.as_deref(),
                coding_agents: &coding_agents,
                desktop: desktop.map(|size| (size.width, size.height)),
            }
            .write(&seed_path)?;
        }
        if from_image {
            copy_image(&source, &image, asked_gib)
        } else if wasm {
            if let Some(oci_cpio) = wasm_oci_cpio {
                build_wasm_oci_root(&oci_cpio, &image, disk_gib).map(|()| disk_gib)
            } else {
                let proc_cfg = wasm_cfg.as_ref().ok_or_else(|| {
                    "seeding a wasm machine disk requires --backend wasm".to_string()
                })?;
                build_wasm_base_root(proc_cfg, &source, &image, disk_gib).map(|()| disk_gib)
            }
        } else {
            build_root(&source, &image, disk_gib).map(|()| disk_gib)
        }
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r)
    .and_then(|gib| {
        machine.disk_gib = gib;
        save(&state, &machine)
    });
    if let Err(e) = built {
        let _ = std::fs::remove_dir_all(&dir);
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("making the root disk: {e}"),
        );
    }
    announce(&state, &machine, "machine-created").await;
    if req.start.unwrap_or(true) {
        if let Err(response) = set_running(&state, &machine.id, true).await {
            return response;
        }
    }
    let machine = load(&state, &machine.id).unwrap_or(machine);
    (StatusCode::CREATED, Json(describe(&machine))).into_response()
}

/// Record a machine's lifecycle event and send it to the webhooks that name
/// its type. The machine's own team hears it, and no one else's.
async fn announce(state: &AppState, machine: &Stored, kind: &str) {
    let mut event = ClusterEvent::new(kind, &state.node_id, None);
    event.machine = Some(machine.name.clone());
    event.team_id.clone_from(&machine.team);
    let _ = state.events.store().publish(&event).await;
    state.events.deliver(&event);
}

/// Start or stop `id` and record it as what should be. Holds [`OPS`].
// The error is the reply, returned by the handler at once.
#[allow(clippy::result_large_err)]
async fn set_running(state: &Arc<AppState>, id: &str, running: bool) -> Result<(), Response> {
    let _ops = OPS.lock().await;
    let Some(mut machine) = load(state, id) else {
        return Err(api_error(StatusCode::NOT_FOUND, format!("no machine {id}")));
    };
    if running {
        boot(state, &machine)
            .await
            .map_err(|e| api_error(StatusCode::SERVICE_UNAVAILABLE, format!("starting: {e}")))?;
        machine.desired = Desired::Running;
    } else {
        halt(state, id).await;
        machine.desired = Desired::Stopped;
    }
    save(state, &machine).map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    announce(
        state,
        &machine,
        if running {
            "machine-started"
        } else {
            "machine-stopped"
        },
    )
    .await;
    Ok(())
}

/// `GET /machines`.
pub(crate) async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let team = match caller_team(&state, &headers) {
        Ok(team) => team,
        Err(response) => return response,
    };
    Json(
        all(&state)
            .iter()
            .filter(|machine| machine.reachable_by(team.as_ref()))
            .map(describe)
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// `GET /machines/{name}`.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    match named(&state, &headers, &name) {
        Ok(machine) => Json(describe(&machine)).into_response(),
        Err(response) => response,
    }
}

/// `POST /machines/{name}/{start,stop,restart}`.
pub(crate) async fn action(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((name, action)): Path<(String, String)>,
) -> Response {
    let machine = match named(&state, &headers, &name) {
        Ok(machine) => machine,
        Err(response) => return response,
    };
    let result = match action.as_str() {
        "start" => set_running(&state, &machine.id, true).await,
        "stop" => set_running(&state, &machine.id, false).await,
        "restart" => match set_running(&state, &machine.id, false).await {
            Ok(()) => set_running(&state, &machine.id, true).await,
            Err(e) => Err(e),
        },
        other => {
            return api_error(
                StatusCode::NOT_FOUND,
                format!("no action {other}: start, stop or restart"),
            )
        }
    };
    match result {
        Ok(()) => {
            let machine = load(&state, &machine.id).unwrap_or(machine);
            Json(describe(&machine)).into_response()
        }
        Err(response) => response,
    }
}

/// `DELETE /machines/{name}`: a stopped machine and its disk.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let _ops = OPS.lock().await;
    let machine = match named(&state, &headers, &name) {
        Ok(machine) => machine,
        Err(response) => return response,
    };
    if live(|l| l.contains_key(&machine.id)) {
        return api_error(
            StatusCode::CONFLICT,
            format!("machine {name} is running; stop it first"),
        );
    }
    runs::forget(&machine.id);
    prompts::forget(&machine.id);
    conversations::forget(&machine.id);
    ports::forget(&machine.id);
    match std::fs::remove_dir_all(dir_of(&state, &machine.id)) {
        Ok(()) => {
            announce(&state, &machine, "machine-deleted").await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ExecRequest {
    cmd: String,
    timeout_secs: Option<u64>,
}

// The error is the reply, returned by the handler at once.
#[allow(clippy::result_large_err)]
fn running_vm(state: &AppState, headers: &HeaderMap, name: &str) -> Result<Arc<AgentVM>, Response> {
    running(state, headers, name).map(|(vm, _)| vm)
}

/// A running machine's VM, and whether its guest runs the agent.
// The error is the reply, returned by the handler at once.
#[allow(clippy::result_large_err)]
fn running(
    state: &AppState,
    headers: &HeaderMap,
    name: &str,
) -> Result<(Arc<AgentVM>, bool), Response> {
    let machine = named(state, headers, name)?;
    live(|l| l.get(&machine.id).map(|m| (Arc::clone(&m.vm), m.agent))).ok_or_else(|| {
        api_error(
            StatusCode::CONFLICT,
            format!("machine {name} is not running"),
        )
    })
}

/// `POST /machines/{name}/exec`.
pub(crate) async fn exec(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<ExecRequest>,
) -> Response {
    let vm = match running(&state, &headers, &name) {
        Ok((vm, true)) => vm,
        Ok((_, false)) => {
            return api_error(
                StatusCode::CONFLICT,
                format!(
                    "machine {name} has no guest agent answering: it was booted from an image, \
                     and either was not created with guestAgent or its agent has not started \
                     yet; use its console"
                ),
            )
        }
        Err(response) => return response,
    };
    let timeout = Duration::from_secs(req.timeout_secs.unwrap_or(30).clamp(1, 3600));
    match vm
        .exec_in_guest("/bin/sh", &["-c".to_string(), req.cmd], timeout)
        .await
    {
        Ok(out) => Json(json!({
            "exit_code": out.exit_code,
            "signal": out.signal,
            "stdout": out.stdout,
            "stderr": out.stderr,
        }))
        .into_response(),
        Err(e) if crate::guest_setup::guest_has_no_shell(&e.to_string()) => api_error(
            StatusCode::BAD_REQUEST,
            crate::guest_setup::no_shell_message(false, &e.to_string()),
        ),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, format!("exec: {e}")),
    }
}

/// `GET /machines/{name}/processes`: every process in its guest, as `ps`
/// lists them. See processes.rs.
pub(crate) async fn processes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    axum::extract::Query(query): axum::extract::Query<super::processes::Listing>,
) -> Response {
    let vm = match running(&state, &headers, &name) {
        Ok((vm, true)) => vm,
        Ok((_, false)) => {
            return api_error(
                StatusCode::CONFLICT,
                format!(
                    "machine {name} has no guest agent answering, and its processes are listed \
                     through one"
                ),
            )
        }
        Err(response) => return response,
    };
    match super::processes::list(&vm, &query).await {
        Ok(listed) => Json(listed).into_response(),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, e),
    }
}

/// `GET /machines/{name}/ports/{hostPort}/reverse`, upgraded to
/// `hv2-reverse/1`: a port of the caller's, reached from inside the machine's
/// guest. As [`super::forwards::reverse_tunnel`] does for a sandbox.
pub(crate) async fn reverse_tunnel(
    State(state): State<Arc<AppState>>,
    Path((name, port)): Path<(String, u16)>,
    request: axum::extract::Request,
) -> Response {
    if let Err(message) = hv2_api::tcp_tunnel::validate_reverse(&request) {
        return api_error(StatusCode::BAD_REQUEST, message);
    }
    if port == 0 {
        return api_error(StatusCode::BAD_REQUEST, "guest port must be nonzero");
    }
    let (id, vm) = match named(&state, request.headers(), &name) {
        Ok(machine) => match running(&state, request.headers(), &name) {
            Ok((vm, true)) => (machine.id, vm),
            Ok((_, false)) => {
                return api_error(
                    StatusCode::CONFLICT,
                    format!(
                        "machine {name} has no guest agent answering, and a reverse port needs one"
                    ),
                )
            }
            Err(response) => return response,
        },
        Err(response) => return response,
    };
    super::forwards::reverse_with(state, id, vm, port, request).await
}

/// `GET /machines/{name}/network/decisions`: what its gateway allowed and
/// refused, since this boot.
pub(crate) async fn network_decisions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let machine = match named(&state, &headers, &name) {
        Ok(machine) => machine,
        Err(response) => return response,
    };
    let gateway = live(|l| {
        l.get(&machine.id)
            .map(|m| m.network.as_ref().map(|n| n.gateway.clone()))
    });
    match gateway {
        None => api_error(
            StatusCode::CONFLICT,
            format!("machine {name} is not running"),
        ),
        Some(None) => api_error(StatusCode::BAD_REQUEST, "this machine has no network"),
        Some(Some(gateway)) => Json(super::gateway_decisions(&gateway)).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ConsoleQuery {
    /// Return this many of the console's last bytes, as the guest wrote them.
    tail: Option<usize>,
}

/// `GET /machines/{name}/console`: the end of its serial console. With
/// `?tail=N`, its last N bytes exactly as written (up to 1 MiB, which is all
/// the console keeps); without, a
/// one-line summary with what its vCPUs are doing.
pub(crate) async fn console(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    axum::extract::Query(query): axum::extract::Query<ConsoleQuery>,
) -> Response {
    let vm = match running_vm(&state, &headers, &name) {
        Ok(vm) => vm,
        Err(response) => return response,
    };
    let Some(tail) = query.tail else {
        return super::guest_report(&vm).await.into_response();
    };
    let output = vm.console_output().await.unwrap_or_default();
    let mut start = output.len().saturating_sub(tail.min(1 << 20));
    while !output.is_char_boundary(start) {
        start += 1;
    }
    output[start..].to_string().into_response()
}

/// `POST /machines/{name}/console`: type the request body at its serial
/// console, as a terminal would send it. Up to 4 KiB a request.
pub(crate) async fn console_input(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let vm = match running_vm(&state, &headers, &name) {
        Ok(vm) => vm,
        Err(response) => return response,
    };
    if body.is_empty() || body.len() > 4096 {
        return api_error(StatusCode::BAD_REQUEST, "console input is 1 to 4096 bytes");
    }
    match vm.console_input(&body).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error(StatusCode::CONFLICT, "this machine has no serial console"),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, format!("console input: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A newc archive built the way `initramfs.rs` and `cpio -H newc` build
    /// them, read back: directories, files with their modes, symlinks; device
    /// nodes and escapes skipped.
    #[test]
    fn a_newc_initramfs_reads_back_as_its_tree() {
        use std::io::Write;
        fn entry(out: &mut Vec<u8>, name: &str, mode: u32, data: &[u8]) {
            let name_size = name.len() + 1;
            let header = format!(
                "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
                1, mode, 0, 0, 1, 0, data.len(), 0, 0, 0, 0, name_size, 0
            );
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            out.resize(out.len() + (4 - (110 + name_size) % 4) % 4, 0);
            out.extend_from_slice(data);
            out.resize(out.len() + (4 - data.len() % 4) % 4, 0);
        }
        let mut archive = Vec::new();
        entry(&mut archive, "bin", 0o040_755, b"");
        entry(&mut archive, "init", 0o100_755, b"#!/bin/sh\n");
        entry(&mut archive, "bin/sh", 0o120_777, b"busybox");
        entry(&mut archive, "dev/console", 0o020_600, b"");
        entry(&mut archive, "../escape", 0o100_644, b"x");
        entry(&mut archive, "TRAILER!!!", 0, b"");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&archive).unwrap();
        let entries = read_cpio(&gz.finish().unwrap()).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(matches!(entries["bin"], CpioEntry::Dir(0o755)));
        match &entries["init"] {
            CpioEntry::File(mode, data) => {
                assert_eq!(*mode, 0o755);
                assert_eq!(data, b"#!/bin/sh\n");
            }
            _ => panic!("init is a file"),
        }
        assert!(matches!(&entries["bin/sh"], CpioEntry::Symlink(t) if t == "busybox"));
        assert!(read_cpio(b"not gzip").is_err());
    }

    /// A wasm OCI archive built by `initramfs::build_wasm_rootfs` unpacks its
    /// `hv2/root/` tree directly to `/`, resolves hardlinks across records of
    /// the same inode, and drops the outer `/hv2/oci-init` helper.
    #[test]
    fn a_wasm_oci_cpio_strips_hv2_root_and_resolves_hardlinks() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "bin/busybox".to_string(),
            crate::oci::Entry::File {
                mode: 0o755,
                data: b"ELF-bb".to_vec(),
            },
        );
        entries.insert(
            "bin/sh".to_string(),
            crate::oci::Entry::Link {
                target: "bin/busybox".to_string(),
            },
        );
        entries.insert(
            "bin/ash".to_string(),
            crate::oci::Entry::Symlink {
                target: "busybox".to_string(),
            },
        );
        let image = crate::oci::Image {
            entries,
            env: vec!["ROLE=machine".to_string()],
            entrypoint: vec![],
            cmd: vec![],
            workdir: Some("/srv".to_string()),
            user: None,
            digest: "sha256:test".to_string(),
        };
        let raw = crate::initramfs::build_wasm_rootfs(&image, b"ELF-agent").unwrap();
        let tree = read_wasm_oci_cpio(&raw).unwrap();
        assert!(!tree.contains_key("hv2/oci-init"));
        assert!(!tree.contains_key("hv2/root"));
        assert!(matches!(
            &tree["hv2/agentd"],
            CpioEntry::File(0o755, data) if data == b"ELF-agent"
        ));
        assert!(matches!(
            &tree["bin/busybox"],
            CpioEntry::File(0o755, data) if data == b"ELF-bb"
        ));
        assert!(matches!(
            &tree["bin/sh"],
            CpioEntry::File(0o755, data) if data == b"ELF-bb"
        ));
        assert!(matches!(&tree["bin/ash"], CpioEntry::Symlink(t) if t == "busybox"));
        assert!(tree.contains_key("etc/hv2/defaults.json"));
    }

    /// A machine written before networks existed still loads, with none.
    /// A processor count that cannot be honoured is refused at creation,
    /// with what is possible, and never changed quietly.
    #[test]
    fn a_processor_count_that_cannot_be_given_is_refused() {
        let most = hv2_core::boot::mptable::MAX_CPUS;
        assert_eq!(decide_cpus(Some(4), false, 2), Ok(4));
        assert_eq!(decide_cpus(Some(most), false, 2), Ok(most));
        assert_eq!(decide_cpus(None, false, 2), Ok(2));
        // The node's own default is not a request, and is brought in range.
        assert_eq!(decide_cpus(None, false, most + 8), Ok(most));
        assert_eq!(decide_cpus(None, false, 0), Ok(1));
        // More than the hypervisor starts: once stored, and found at boot.
        let refused = decide_cpus(Some(most + 1), false, 2).unwrap_err();
        assert!(refused.contains(&format!("1 to {most}")), "{refused}");
        assert!(decide_cpus(Some(0), false, 2).is_err());
        // From an image: one unless it says, and then what it says.
        assert_eq!(decide_cpus(None, true, 8), Ok(1));
        assert_eq!(decide_cpus(Some(1), true, 8), Ok(1));
        assert_eq!(decide_cpus(Some(4), true, 8), Ok(4));
        assert!(decide_cpus(Some(most + 1), true, 8).is_err());
    }

    #[test]
    fn a_machine_without_a_network_still_loads() {
        let old = r#"{"machineID":"vm-a","name":"a","templateID":"base","cpuCount":1,
            "memoryMB":512,"diskGiB":1,"autostart":true,"restartPolicy":"always",
            "desired":"running","createdAt":1}"#;
        let machine: Stored = serde_json::from_str(old).unwrap();
        assert!(machine.network.is_none());
        assert!(!serde_json::to_string(&machine).unwrap().contains("network"));

        let new = old.replace(
            r#""createdAt":1"#,
            r#""createdAt":1,"network":{"allowOut":["10.0.0.0/8"]}"#,
        );
        let machine: Stored = serde_json::from_str(&new).unwrap();
        let network = machine.network.unwrap();
        assert_eq!(network.allow_out, ["10.0.0.0/8"]);
        assert!(network.deny_out.is_empty() && network.allow_internet_access.is_none());
    }

    /// An image becomes a root disk of its own size, or a larger one when
    /// asked; never a smaller one, which would cut the image short.
    #[test]
    fn an_image_is_copied_whole_and_only_ever_grown() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("image.raw");
        std::fs::write(&source, vec![7u8; 3 << 20]).unwrap();

        let same = dir.path().join("same.img");
        assert_eq!(copy_image(&source, &same, None).unwrap(), 1);
        assert_eq!(std::fs::metadata(&same).unwrap().len(), 3 << 20);

        let grown = dir.path().join("grown.img");
        assert_eq!(copy_image(&source, &grown, Some(2)).unwrap(), 2);
        assert_eq!(std::fs::metadata(&grown).unwrap().len(), 2 << 30);
        let head = std::fs::read(&grown).unwrap();
        assert!(head[..3 << 20].iter().all(|b| *b == 7));
        assert!(head[3 << 20..(3 << 20) + 4096].iter().all(|b| *b == 0));

        let big = dir.path().join("big.raw");
        std::fs::File::create(&big)
            .unwrap()
            .set_len((1 << 30) + 1)
            .unwrap();
        let error = copy_image(&big, &dir.path().join("cut.img"), Some(1)).unwrap_err();
        assert!(error.contains("smaller than the image"), "{error}");

        // A machine written before images still loads, booting the kernel.
        let old = r#"{"machineID":"vm-a","name":"a","templateID":"base","cpuCount":1,
            "memoryMB":512,"diskGiB":1,"autostart":true,"restartPolicy":"always",
            "desired":"running","createdAt":1}"#;
        let machine: Stored = serde_json::from_str(old).unwrap();
        assert!(machine.image.is_none());
        assert_eq!(describe(&machine)["boot"], "kernel");
    }

    #[test]
    fn names_and_ids() {
        assert!(valid_name("web-01"));
        assert!(!valid_name("../x"));
        assert!(!valid_name(""));
        assert_eq!(machine_id(None, "web-01"), machine_id(None, "web-01"));
        assert!(machine_id(None, "web-01").starts_with("vm-"));
    }

    /// Two teams each have their own machine of a name, and a machine made
    /// before teams keeps the ID it had.
    #[test]
    fn a_team_has_its_own_machine_of_a_name() {
        let red = TeamId::parse("red").unwrap();
        let blue = TeamId::parse("blue").unwrap();
        let teamless = machine_id(None, "web-01");
        assert_ne!(machine_id(Some(&red), "web-01"), teamless);
        assert_ne!(
            machine_id(Some(&red), "web-01"),
            machine_id(Some(&blue), "web-01")
        );
        let volume = hv2_cluster::model::volume_id("web-01");
        assert_eq!(
            teamless,
            format!("vm-{}", volume.trim_start_matches("vol-"))
        );
    }

    /// A team reaches its own machines and no other's; a caller without a
    /// team reaches all of them.
    #[test]
    fn a_machine_is_reachable_by_its_team_and_by_callers_without_one() {
        let red = TeamId::parse("red").unwrap();
        let blue = TeamId::parse("blue").unwrap();
        let old = r#"{"machineID":"vm-a","name":"a","templateID":"base","cpuCount":1,
            "memoryMB":512,"diskGiB":1,"autostart":true,"restartPolicy":"always",
            "desired":"running","createdAt":1}"#;
        let mut machine: Stored = serde_json::from_str(old).unwrap();
        assert!(machine.team.is_none());
        assert!(machine.reachable_by(None) && !machine.reachable_by(Some(&red)));
        machine.team = Some(red.clone());
        assert!(machine.reachable_by(None) && machine.reachable_by(Some(&red)));
        assert!(!machine.reachable_by(Some(&blue)));
        assert_eq!(describe(&machine)["teamID"], "red");
    }

    #[test]
    fn restarts_are_limited_within_the_window() {
        let id = "vm-crashloop";
        for _ in 0..MAX_RESTARTS {
            assert!(admit_restart(id));
        }
        assert!(!admit_restart(id));
    }
}

/// A template is somebody else's image, and its tree is written to this host's
/// disk: a symlink it makes must never be followed.
#[cfg(test)]
mod tree_tests {
    use super::*;
    use std::io::Write;

    /// One `newc` record.
    fn record(out: &mut Vec<u8>, name: &str, mode: u32, data: &[u8]) {
        let name_size = name.len() + 1;
        let header =
            format!(
            "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
            1, mode, 0, 0, 1, 0, data.len(), 0, 0, 0, 0, name_size, 0
        );
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.resize(out.len() + (4 - (110 + name_size) % 4) % 4, 0);
        out.extend_from_slice(data);
        out.resize(out.len() + (4 - data.len() % 4) % 4, 0);
    }

    /// A gzipped newc archive of `(name, mode, data)` records, in the order given.
    fn archive(records: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut raw = Vec::new();
        for (name, mode, data) in records {
            record(&mut raw, name, *mode, data);
        }
        record(&mut raw, "TRAILER!!!", 0, b"");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&raw).unwrap();
        gz.finish().unwrap()
    }

    const DIR: u32 = 0o040_755;
    const FILE: u32 = 0o100_644;
    const LINK: u32 = 0o120_777;

    /// A scratch area with a directory outside the tree for an attack to aim
    /// at, a template, and where the image would go.
    struct Setup {
        _dir: tempfile::TempDir,
        outside: PathBuf,
        initrd: PathBuf,
        image: PathBuf,
    }

    fn setup(records: impl FnOnce(&str) -> Vec<(String, u32, Vec<u8>)>) -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
        let records = records(outside.to_str().unwrap());
        let borrowed: Vec<(&str, u32, &[u8])> = records
            .iter()
            .map(|(n, m, d)| (n.as_str(), *m, d.as_slice()))
            .collect();
        let initrd = dir.path().join("t.cpio.gz");
        std::fs::write(&initrd, archive(&borrowed)).unwrap();
        let image = dir.path().join("root.img");
        Setup {
            _dir: dir,
            outside,
            initrd,
            image,
        }
    }

    use std::os::unix::fs::PermissionsExt;

    fn nothing_escaped(s: &Setup) {
        let leaked: Vec<_> = std::fs::read_dir(&s.outside)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(leaked.is_empty(), "written outside the tree: {leaked:?}");
        let mode = std::fs::metadata(&s.outside).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700, "the directory outside was chmod-ed");
        assert!(
            !s.image.with_extension("tree").exists(),
            "the scratch tree is cleaned up"
        );
    }

    /// A symlink to a directory outside the tree, then a file below the link:
    /// written through it, that was a file in the host's `/etc/cron.d`.
    #[test]
    fn a_file_below_a_symlink_is_refused_and_nothing_is_written_outside() {
        let s = setup(|outside| {
            vec![
                ("a".into(), LINK, outside.as_bytes().to_vec()),
                ("a/x".into(), FILE, b"* * * * * root id\n".to_vec()),
            ]
        });
        let err = build_root(&s.initrd, &s.image, 1).unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
        nothing_escaped(&s);
        assert!(
            !s.image.exists(),
            "no image is made from a refused template"
        );
    }

    /// The same with the symlink further up, and a directory below it first.
    #[test]
    fn a_nested_directory_below_a_symlink_is_refused() {
        let s = setup(|outside| {
            vec![
                ("d".into(), DIR, vec![]),
                ("d/a".into(), LINK, outside.as_bytes().to_vec()),
                ("d/a/sub".into(), DIR, vec![]),
                ("d/a/sub/x".into(), FILE, b"x".to_vec()),
            ]
        });
        let err = build_root(&s.initrd, &s.image, 1).unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
        nothing_escaped(&s);
    }

    /// `a/` is not a second entry beside `a`, but the same one -- so a
    /// directory `a/` after a symlink `a` cannot reach the link's target
    /// to chmod it.
    #[test]
    fn a_trailing_slash_does_not_make_a_second_entry() {
        let s = setup(|outside| {
            vec![
                ("a".into(), LINK, outside.as_bytes().to_vec()),
                ("a/".into(), 0o040_777, vec![]),
            ]
        });
        // One entry now; whichever the archive's last word on `a` is, nothing
        // outside the tree is touched.
        let entries = read_cpio(&std::fs::read(&s.initrd).unwrap()).unwrap();
        assert_eq!(entries.len(), 1);
        let _ = build_root(&s.initrd, &s.image, 1);
        nothing_escaped(&s);
    }

    /// Even if a tree reached the writer with such a pair (the archive reader
    /// is not the only caller one day), the writer refuses it on its own.
    #[test]
    fn the_tree_writer_refuses_a_directory_below_a_symlink_on_its_own() {
        let s = setup(|_| vec![]);
        let tree = s._dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let mut entries = BTreeMap::new();
        entries.insert(
            "a".to_string(),
            CpioEntry::Symlink(s.outside.to_str().unwrap().to_string()),
        );
        entries.insert("a/".to_string(), CpioEntry::Dir(0o777));
        let err = write_tree(&tree, &entries).unwrap_err();
        assert!(err.contains("refused"), "{err}");
        nothing_escaped(&s);

        // And a file made where the template already put a symlink.
        let tree = s._dir.path().join("tree2");
        std::fs::create_dir(&tree).unwrap();
        std::os::unix::fs::symlink(&s.outside, tree.join("b")).unwrap();
        let mut entries = BTreeMap::new();
        entries.insert("b".to_string(), CpioEntry::File(0o644, b"x".to_vec()));
        assert!(write_tree(&tree, &entries).is_err());
        let mut entries = BTreeMap::new();
        entries.insert("b/x".to_string(), CpioEntry::File(0o644, b"x".to_vec()));
        assert!(write_tree(&tree, &entries).is_err());
        nothing_escaped(&s);
    }

    /// An ordinary tree is written as it is: directories, nested files, links
    /// (including one that points outside, which is only data), and the modes
    /// mkfs needs, a setuid one among them.
    #[test]
    fn an_ordinary_tree_is_written_with_its_modes_and_links() {
        let s = setup(|_| vec![]);
        let tree = s._dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let archive = archive(&[
            ("./", DIR, b""),
            ("./usr", 0o040_555, b""),
            ("usr/bin", DIR, b""),
            ("usr/bin/sudo", 0o104_755, b"sudo"),
            ("usr/bin/sh", LINK, b"busybox"),
            ("bin", LINK, b"usr/bin"),
            ("etc", 0o040_700, b""),
            ("etc/passwd", 0o100_600, b"root:x:0:0\n"),
            ("tmp", 0o041_777, b""),
            ("lib/deep/er", 0o100_755, b"x"),
            ("abs", LINK, b"/etc/passwd"),
        ]);
        let entries = read_cpio(&archive).unwrap();
        write_tree(&tree, &entries).unwrap();
        let mode = |p: &str| {
            std::fs::symlink_metadata(tree.join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("usr/bin/sudo"), 0o4755);
        assert_eq!(mode("etc/passwd"), 0o600);
        assert_eq!(mode("usr"), 0o555);
        assert_eq!(mode("etc"), 0o700);
        assert_eq!(mode("tmp"), 0o1777);
        assert_eq!(mode("lib/deep"), 0o700, "an implied parent is private");
        assert_eq!(std::fs::read(tree.join("lib/deep/er")).unwrap(), b"x");
        assert_eq!(
            std::fs::read_link(tree.join("bin")).unwrap(),
            PathBuf::from("usr/bin")
        );
        assert_eq!(
            std::fs::read_link(tree.join("abs")).unwrap(),
            PathBuf::from("/etc/passwd")
        );
        std::fs::set_permissions(tree.join("usr"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The scratch tree is private to the node's user while it is written.
    #[test]
    fn the_scratch_tree_is_private() {
        // `build_root` makes it with this builder; check the mode it gives.
        use std::os::unix::fs::DirBuilderExt;
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("root.tree");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&tree)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&tree).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn cpio_names_are_normalised() {
        assert_eq!(cpio_path("a/"), Some("a".into()));
        assert_eq!(cpio_path("./a/b/"), Some("a/b".into()));
        assert_eq!(cpio_path("/a"), Some("a".into()));
        assert_eq!(cpio_path("././a"), Some("a".into()));
        for bad in [
            "", ".", "./", "/", "..", "a/..", "../a", "a//b", "a/./b", "a\0b",
        ] {
            assert_eq!(cpio_path(bad), None, "{bad:?}");
        }
    }
}
