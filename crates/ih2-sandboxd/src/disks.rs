//! Disks: persistent block devices, attached to one sandbox at a time.
//!
//! A volume ([`crate::volumes`]) is a directory several sandboxes share live.
//! A disk is the other kind of storage: an ext4 image the guest sees as
//! `/dev/vda` and mounts itself, at block-device speed, which one sandbox
//! holds at a time and which outlives it. End the sandbox and the disk is
//! free; create another with the same `diskMount` and it has the same files.
//!
//! - `POST /disks` (`{"name", "sizeMiB"}`), `GET /disks`, `GET` and
//!   `DELETE /disks/{diskID}`, behind the API key.
//! - `"diskMount": {"name", "path"}` on `POST /sandboxes` attaches one.
//!
//! # Whose a disk is
//!
//! A disk made for a team ([`ih2_cluster::ownership::TEAM_HEADER`], from the
//! control plane) belongs to that team: the API shows it to that team only,
//! its ID is derived from the team and the name, and a sandbox of that team
//! attaches it by name. Without the header -- an administrator, or a
//! deployment without teams -- every disk is visible, and a sandbox attaches
//! only a disk with no team. A disk's sandbox inherits the disk's team when
//! a checkpoint restore or a fork makes its copy.
//!
//! # What holds a disk
//!
//! Its `meta.json` names the sandbox it is attached to, so `GET /disks` can
//! say. That alone would make a crash leave a disk claimed forever, so the
//! claim counts only while this process holds it too: a disk whose
//! `attachedTo` is not in [`HELD`] was left by a daemon that is gone, and
//! with it every VM it ran, so it is free. Two daemons sharing one disk
//! directory would each think the other's claims stale; a disk directory is
//! one node's, which is why it is not the shared snapshot store.
//!
//! # What a sandbox with a disk can and cannot do
//!
//! - Pause and resume: it can. Its own snapshot is taken with the disk
//!   attached and the disk stays claimed; it resumes only on this node, so it
//!   is kept out of the shared store.
//! - Fork: it can, into at most `MAX_DISK_FORKS` at a time; each child gets a
//!   copy of the disk ([`fork_for`]).
//! - Reboot: it can; the disk is reattached.
//! - Restore from a template: only as a cold boot, unless the node runs with
//!   `--disk-slot`, in which case the template's guest (booted with a
//!   placeholder disk) is restored and the placeholder swapped for the disk.
//!   virtio-mmio has no hot-plug, and a template's guest booted without a
//!   disk has no driver bound to one.
//! - Checkpoint by name: it can; a copy of the disk is taken at the same
//!   moment as memory, and restoring hands the sandbox a new disk made from
//!   that copy while letting its current disk go unchanged. Automatic
//!   checkpoints and named snapshots are refused for a sandbox holding a disk.
//!
//! A wasm machine (`--backend wasm`) has the disk as `/dev/wda`. It forks and
//! checkpoints while it runs on, so its disk is copied by `iu` at the moment
//! its image is taken, and each fork's copy ([`fork_for_from`]) or checkpoint
//! copy ([`adopt_copy`]) is made from that.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use ih2_agent::AgentVM;
use ih2_cluster::ownership::TeamId;

use super::{
    api_error, caller_team, AppState, Arc, Deserialize, HeaderMap, IntoResponse, Json, Path,
    Response, Serialize, State, StatusCode,
};

/// Smallest disk: ext4 needs room for its journal.
const MIN_MIB: u64 = 16;
/// Largest disk, unless an operator raises it. The image is sparse, so this
/// bounds what a guest can fill, not what creation costs.
const MAX_MIB: u64 = 1024 * 1024;
/// How long a guest has to mount its disk.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// Serialises every read-modify-write of a disk's metadata, so two sandboxes
/// asking for one disk at once cannot both be told yes.
static LOCK: Mutex<()> = Mutex::new(());

/// Sandboxes that hold a disk claim made by this process.
static HELD: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn held(sandbox_id: &str) -> bool {
    HELD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|h| h.contains(sandbox_id))
}

fn set_held(sandbox_id: &str, on: bool) {
    let mut guard = HELD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let set = guard.get_or_insert_with(HashSet::new);
    if on {
        set.insert(sandbox_id.to_string());
    } else {
        set.remove(sandbox_id);
    }
}

/// What is kept about a disk beside its image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Meta {
    #[serde(rename = "diskID")]
    id: String,
    name: String,
    #[serde(rename = "sizeMiB")]
    size_mib: u64,
    /// The sandbox holding it, as last recorded. See the module docs for
    /// when that is believed.
    #[serde(rename = "attachedTo", default)]
    attached_to: Option<String>,
    /// Where that sandbox mounts it, so a reboot can mount it there again.
    #[serde(rename = "mountPath", default, skip_serializing_if = "Option::is_none")]
    mount_path: Option<String>,
    /// The vsock context ID that sandbox's guest booted with. A guest resumed
    /// from a pause is the same guest, and must find the address it had.
    #[serde(rename = "guestCID", default, skip_serializing_if = "Option::is_none")]
    guest_cid: Option<u64>,
    /// The team it belongs to; `None` for a disk made without one, which is
    /// also what every disk made before teams reads back as.
    #[serde(rename = "teamID", default, skip_serializing_if = "Option::is_none")]
    team: Option<TeamId>,
}

impl Meta {
    /// The sandbox that really holds it, if any.
    fn holder(&self) -> Option<&str> {
        self.attached_to.as_deref().filter(|id| held(id))
    }

    /// Whether a caller acting for `team` may reach it: a caller without a
    /// team reaches every disk, a team only its own. The same rule as a
    /// volume's.
    fn reachable_by(&self, team: Option<&TeamId>) -> bool {
        team.is_none_or(|team| self.team.as_ref() == Some(team))
    }

    fn describe(&self) -> Value {
        json!({
            "diskID": self.id,
            "name": self.name,
            "sizeMiB": self.size_mib,
            "attachedTo": self.holder(),
            "teamID": self.team,
        })
    }
}

fn root(state: &AppState) -> PathBuf {
    match &state.opts.disk_dir {
        Some(dir) => PathBuf::from(dir),
        None => std::env::temp_dir().join("ih2-sandboxd-disks"),
    }
}

fn image(state: &AppState, id: &str) -> PathBuf {
    root(state).join(id).join("disk.img")
}

fn read_meta(dir: &std::path::Path) -> Option<Meta> {
    serde_json::from_slice(&std::fs::read(dir.join("meta.json")).ok()?).ok()
}

/// Publish `meta` by rename, so a reader sees the old record or the new one
/// and never half of either.
fn write_meta(state: &AppState, meta: &Meta) -> std::io::Result<()> {
    write_meta_in(&root(state), meta)
}

fn write_meta_in(root: &std::path::Path, meta: &Meta) -> std::io::Result<()> {
    let dir = root.join(&meta.id);
    let temporary = dir.join(".meta.json");
    let bytes = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
    write_synced(&temporary, &bytes)?;
    std::fs::rename(&temporary, dir.join("meta.json"))
}

fn all(state: &AppState) -> Vec<Meta> {
    all_in(&root(state))
}

fn all_in(root: &std::path::Path) -> Vec<Meta> {
    let Ok(listing) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut disks: Vec<Meta> = listing
        .flatten()
        .filter_map(|e| read_meta(&e.path()))
        .collect();
    disks.sort_by(|a, b| a.name.cmp(&b.name));
    disks
}

/// `team`'s disk named `name`. Names are unique within a team, and the same
/// name in two teams is two disks.
fn by_name(state: &AppState, team: Option<&TeamId>, name: &str) -> Option<Meta> {
    by_name_in(&root(state), team, name)
}

fn by_name_in(root: &std::path::Path, team: Option<&TeamId>, name: &str) -> Option<Meta> {
    all_in(root)
        .into_iter()
        .find(|d| d.name == name && d.team.as_ref() == team)
}

fn by_id(state: &AppState, id: &str) -> Option<Meta> {
    by_id_in(&root(state), id)
}

fn by_id_in(root: &std::path::Path, id: &str) -> Option<Meta> {
    if !valid_name(id) {
        return None;
    }
    read_meta(&root.join(id))
}

/// The disk `id`, if `team` may reach it. Another team's is not there,
/// rather than forbidden: its ID says nothing to a team that did not make it.
fn reachable_in(root: &std::path::Path, team: Option<&TeamId>, id: &str) -> Option<Meta> {
    by_id_in(root, id).filter(|meta| meta.reachable_by(team))
}

/// The same rule as a volume's name, which an ID also meets.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A disk's ID: derived from its name, as a volume's is, and from its team
/// too, so two teams each have their own disk of a name.
fn disk_id(team: Option<&TeamId>, name: &str) -> String {
    let volume = ih2_cluster::model::team_volume_id(team, name);
    format!("disk-{}", volume.trim_start_matches("vol-"))
}

/// A path to mount at: absolute, and nothing a shell would read as syntax.
fn valid_mount_path(path: &str) -> bool {
    path.starts_with('/')
        && path != "/"
        && path.len() <= 255
        && !path.split('/').any(|part| part == "..")
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
}

#[derive(Debug, Deserialize)]
pub(crate) struct NewDisk {
    name: String,
    #[serde(rename = "sizeMiB")]
    size_mib: u64,
}

/// `POST /disks`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<NewDisk>,
) -> Response {
    let team = match caller_team(&state, &headers) {
        Ok(team) => team,
        Err(response) => return response,
    };
    if !valid_name(&req.name) {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("disk name {:?}: letters, digits, _ and - only", req.name),
        );
    }
    if !(MIN_MIB..=MAX_MIB).contains(&req.size_mib) {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("sizeMiB must be between {MIN_MIB} and {MAX_MIB}"),
        );
    }
    let meta = Meta {
        id: disk_id(team.as_ref(), &req.name),
        name: req.name,
        size_mib: req.size_mib,
        attached_to: None,
        mount_path: None,
        guest_cid: None,
        team,
    };
    let state2 = Arc::clone(&state);
    let made = tokio::task::spawn_blocking(move || make(&state2, &meta).map(|()| meta))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        .and_then(|r| r);
    match made {
        Ok(meta) => (StatusCode::CREATED, Json(meta.describe())).into_response(),
        Err((status, message)) => api_error(status, message),
    }
}

/// Reserve the directory, make and format the image, then publish its
/// metadata. Until the metadata exists the disk does not, and a failure
/// removes only what this call made.
fn make(state: &AppState, meta: &Meta) -> Result<(), (StatusCode, String)> {
    let internal = |e: String| (StatusCode::INTERNAL_SERVER_ERROR, e);
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if by_name(state, meta.team.as_ref(), &meta.name).is_some() {
        return Err((StatusCode::CONFLICT, format!("disk {} exists", meta.name)));
    }
    let root = root(state);
    std::fs::create_dir_all(&root).map_err(|e| internal(format!("{}: {e}", root.display())))?;
    let dir = root.join(&meta.id);
    if let Err(e) = std::fs::create_dir(&dir) {
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            (StatusCode::CONFLICT, format!("disk {} exists", meta.name))
        } else {
            internal(format!("{}: {e}", dir.display()))
        });
    }
    let result = (|| {
        let path = dir.join("disk.img");
        std::fs::File::create_new(&path)
            .and_then(|f| f.set_len(meta.size_mib * 1024 * 1024))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        format(&path, &meta.name)?;
        write_meta(state, meta).map_err(|e| format!("recording disk {}: {e}", meta.name))
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(internal(e));
    }
    Ok(())
}

/// Put an empty ext4 filesystem on the image.
///
/// On the host, so a guest needs nothing but a kernel that reads ext4 to use
/// one: not every template's image carries a `mkfs`.
fn format(path: &std::path::Path, label: &str) -> Result<(), String> {
    let label: String = label.chars().take(16).collect();
    let out = std::process::Command::new("mkfs.ext4")
        .args(["-F", "-q", "-L", &label])
        .arg(path)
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
}

/// The disks `team` may see, sorted by name.
fn visible_in(root: &std::path::Path, team: Option<&TeamId>) -> Vec<Meta> {
    all_in(root)
        .into_iter()
        .filter(|meta| meta.reachable_by(team))
        .collect()
}

/// `GET /disks`.
pub(crate) async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let team = match caller_team(&state, &headers) {
        Ok(team) => team,
        Err(response) => return response,
    };
    let disks: Vec<Value> = visible_in(&root(&state), team.as_ref())
        .iter()
        .map(Meta::describe)
        .collect();
    Json(disks).into_response()
}

/// `GET /disks/{diskID}`.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let team = match caller_team(&state, &headers) {
        Ok(team) => team,
        Err(response) => return response,
    };
    match reachable_in(&root(&state), team.as_ref(), &id) {
        Some(meta) => Json(meta.describe()).into_response(),
        None => api_error(StatusCode::NOT_FOUND, format!("no disk {id}")),
    }
}

/// Remove disk `id`, if `team` may reach it. Refused while a sandbox holds
/// it: unlike a volume's, whose sandboxes are left looking at an empty
/// directory, a disk's sandbox would be left writing to a file that no
/// longer exists.
fn remove_in(
    root: &std::path::Path,
    team: Option<&TeamId>,
    id: &str,
) -> Result<(), (StatusCode, String)> {
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(meta) = reachable_in(root, team, id) else {
        return Err((StatusCode::NOT_FOUND, format!("no disk {id}")));
    };
    if let Some(holder) = meta.holder() {
        return Err((
            StatusCode::CONFLICT,
            format!("disk {} is attached to sandbox {holder}", meta.name),
        ));
    }
    std::fs::remove_dir_all(root.join(&meta.id))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// `DELETE /disks/{diskID}`.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let team = match caller_team(&state, &headers) {
        Ok(team) => team,
        Err(response) => return response,
    };
    match remove_in(&root(&state), team.as_ref(), &id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err((status, message)) => api_error(status, message),
    }
}

/// A disk a sandbox asked for, at a path in its guest. The request's
/// `diskMount`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DiskMount {
    pub name: String,
    pub path: String,
}

/// A disk claimed for one sandbox. Dropped without [`Claim::keep`], it is
/// given back: a create that fails after claiming must not leave the disk
/// held by a sandbox that never existed.
pub(crate) struct Claim {
    state: Arc<AppState>,
    sandbox_id: String,
    pub image: PathBuf,
    pub serial: String,
    pub path: String,
    /// The context ID its guest booted with, once it has booted.
    pub guest_cid: Option<u64>,
    kept: bool,
}

impl Claim {
    /// The sandbox exists now; its end gives the disk back, through
    /// [`release`].
    pub fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.kept {
            release(&self.state, &self.sandbox_id);
        }
    }
}

/// Claim `mount`'s disk for `sandbox_id`.
///
/// # Errors
///
/// 400 for a bad path, 404 for no such disk, 409 if another sandbox holds it.
pub(crate) fn claim(
    state: &Arc<AppState>,
    team: Option<&TeamId>,
    sandbox_id: &str,
    mount: &DiskMount,
) -> Result<Claim, (StatusCode, String)> {
    if !valid_mount_path(&mount.path) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "diskMount path {:?}: absolute, of letters, digits and / _ - . only",
                mount.path
            ),
        ));
    }
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(mut meta) = by_name(state, team, &mount.name) else {
        return Err((StatusCode::NOT_FOUND, format!("no disk {}", mount.name)));
    };
    if let Some(holder) = meta.holder() {
        return Err((
            StatusCode::CONFLICT,
            format!("disk {} is attached to sandbox {holder}", meta.name),
        ));
    }
    meta.attached_to = Some(sandbox_id.to_string());
    meta.mount_path = Some(mount.path.clone());
    meta.guest_cid = None;
    write_meta(state, &meta).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("claiming disk {}: {e}", meta.name),
        )
    })?;
    set_held(sandbox_id, true);
    Ok(Claim {
        state: Arc::clone(state),
        sandbox_id: sandbox_id.to_string(),
        image: image(state, &meta.id),
        serial: meta.id,
        path: mount.path.clone(),
        guest_cid: None,
        kept: false,
    })
}

/// A disk as a checkpoint kept it: a copy of its image, taken while the
/// guest was paused just after its memory was written, so that the two
/// describe the same moment. Restoring the checkpoint gives the sandbox a new
/// disk made from the copy and never writes to the disk it holds now.
#[derive(Debug, Clone)]
pub(crate) struct DiskCopy {
    /// The copy, beside the checkpoint's memory.
    pub(crate) file: PathBuf,
    name: String,
    size_mib: u64,
    mount_path: String,
    guest_cid: Option<u64>,
    /// The team of the disk it copies: the restored disk stays theirs.
    team: Option<TeamId>,
}

/// Copy a disk image sparsely, using a reflink where the filesystem supports
/// it. Removes `to` on error.
pub(crate) fn copy_image(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    let out = std::process::Command::new("cp")
        .args(["--reflink=auto", "--sparse=always"])
        .arg(from)
        .arg(to)
        .output()
        .map_err(|e| format!("running cp: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(to);
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(())
}

/// Copy the disk `sandbox_id` holds to `file`, for a checkpoint. Called with
/// its guest paused. The copy is sparse, and a reflink where the filesystem
/// has them; elsewhere it reads every allocated block while the guest waits.
pub(crate) fn copy_out(
    state: &AppState,
    sandbox_id: &str,
    file: &std::path::Path,
) -> Result<DiskCopy, String> {
    if !held(sandbox_id) {
        return Err(format!("sandbox {sandbox_id} holds no disk"));
    }
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let source = all(state)
        .into_iter()
        .find(|m| m.attached_to.as_deref() == Some(sandbox_id))
        .ok_or_else(|| format!("sandbox {sandbox_id} holds no disk"))?;
    let mount_path = source
        .mount_path
        .clone()
        .ok_or("the disk has no recorded mount path")?;
    copy_image(&image(state, &source.id), file)
        .map_err(|e| format!("copying disk {}: {e}", source.name))?;
    Ok(DiskCopy {
        file: file.to_path_buf(),
        name: source.name,
        size_mib: source.size_mib,
        mount_path,
        guest_cid: source.guest_cid,
        team: source.team,
    })
}

/// Adopt a disk copy `taken` that `iu` wrote beside a wasm checkpoint image
/// at the exact moment memory was saved, moving it to `dest` and capturing
/// the attached disk's metadata for a later [`restore_copy`].
pub(crate) fn adopt_copy(
    state: &AppState,
    sandbox_id: &str,
    taken: &std::path::Path,
    dest: &std::path::Path,
) -> Result<DiskCopy, String> {
    if !held(sandbox_id) {
        return Err(format!("sandbox {sandbox_id} holds no disk"));
    }
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let source = all(state)
        .into_iter()
        .find(|m| m.attached_to.as_deref() == Some(sandbox_id))
        .ok_or_else(|| format!("sandbox {sandbox_id} holds no disk"))?;
    let mount_path = source
        .mount_path
        .clone()
        .ok_or("the disk has no recorded mount path")?;
    if std::fs::rename(taken, dest).is_err() {
        copy_image(taken, dest).map_err(|e| format!("copying disk {}: {e}", source.name))?;
        let _ = std::fs::remove_file(taken);
    }
    Ok(DiskCopy {
        file: dest.to_path_buf(),
        name: source.name,
        size_mib: source.size_mib,
        mount_path,
        guest_cid: source.guest_cid,
        team: source.team,
    })
}

/// A new disk made from a checkpoint's copy, named for the disk it came
/// from, to attach to the replacement guest of `sandbox_id`. The sandbox
/// still holds its present disk until [`finish_restore`] hands it over, or
/// [`abandon_restore`] throws the new one away.
pub(crate) fn restore_copy(
    state: &Arc<AppState>,
    sandbox_id: &str,
    copy: &DiskCopy,
) -> Result<Claim, String> {
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tag = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() % 100_000_000);
    let tag = format!("{tag:08}");
    let stem: String = copy.name.chars().take(64 - 10 - tag.len()).collect();
    let name = format!("{stem}-restored-{tag}");
    let meta = Meta {
        id: disk_id(copy.team.as_ref(), &name),
        name,
        size_mib: copy.size_mib,
        attached_to: Some(sandbox_id.to_string()),
        mount_path: Some(copy.mount_path.clone()),
        guest_cid: copy.guest_cid,
        team: copy.team.clone(),
    };
    let dir = root(state).join(&meta.id);
    std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let made = (|| {
        copy_image(&copy.file, &dir.join("disk.img"))
            .map_err(|e| format!("copying the checkpoint's disk: {e}"))?;
        write_meta(state, &meta).map_err(|e| format!("recording disk {}: {e}", meta.name))
    })();
    if let Err(e) = made {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    set_held(sandbox_id, true);
    Ok(Claim {
        state: Arc::clone(state),
        sandbox_id: sandbox_id.to_string(),
        image: image(state, &meta.id),
        serial: meta.id,
        path: copy.mount_path.clone(),
        guest_cid: copy.guest_cid,
        kept: true,
    })
}

/// The replacement guest is up with disk `keep`: every other disk
/// `sandbox_id` held is let go, whole and unchanged, for its owner to attach
/// elsewhere or delete. Returns the names of those it let go.
pub(crate) fn finish_restore(state: &AppState, sandbox_id: &str, keep: &str) -> Vec<String> {
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut let_go = Vec::new();
    for mut meta in all(state) {
        if meta.attached_to.as_deref() == Some(sandbox_id) && meta.id != keep {
            meta.attached_to = None;
            meta.mount_path = None;
            meta.guest_cid = None;
            match write_meta(state, &meta) {
                Ok(()) => let_go.push(meta.name),
                Err(e) => tracing::warn!("letting go of disk {}: {e}", meta.name),
            }
        }
    }
    let_go
}

/// The replacement guest did not come up: the new disk goes, and the sandbox
/// keeps the one it had.
pub(crate) fn abandon_restore(state: &AppState, new_disk: &str) {
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(mut meta) = by_id(state, new_disk) {
        meta.attached_to = None;
        let _ = write_meta(state, &meta);
        let _ = std::fs::remove_dir_all(root(state).join(new_disk));
    }
}

/// Copy the disk `parent` holds into a new disk held by `child`: what a fork
/// of a sandbox with a disk mounts.
///
/// Called while the parent's guest is paused, just after its memory was
/// written, so the copy is the disk that memory describes: the same page
/// cache, the same journal. The copy is sparse, and a reflink where the
/// filesystem under the disk directory has them, which makes it take no time
/// and no space until the two diverge. Elsewhere it copies every allocated
/// block, and the parent stays paused for as long as that takes.
///
/// The new disk is named after its parent and its sandbox, belongs to no one
/// when that sandbox ends, and can be attached, moved and deleted like any
/// other.
pub(crate) fn fork_for(state: &Arc<AppState>, parent: &str, child: &str) -> Result<Claim, String> {
    fork_for_from(state, parent, child, None)
}

/// [`fork_for`], copying `from` instead of the parent's disk when given: a
/// copy of that disk taken at the moment the fork's memory was, which is
/// how a wasm machine is forked while it runs on.
pub(crate) fn fork_for_from(
    state: &Arc<AppState>,
    parent: &str,
    child: &str,
    from: Option<&std::path::Path>,
) -> Result<Claim, String> {
    if !held(parent) {
        return Err(format!("sandbox {parent} holds no disk"));
    }
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let source = all(state)
        .into_iter()
        .find(|m| m.attached_to.as_deref() == Some(parent))
        .ok_or_else(|| format!("sandbox {parent} holds no disk"))?;
    let path = source
        .mount_path
        .clone()
        .ok_or("the disk has no recorded mount path")?;
    // Unique by the child's ID, and within a name's 64 characters.
    let tag: String = child
        .trim_start_matches("sbx-")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(10)
        .collect();
    let stem: String = source.name.chars().take(64 - 6 - tag.len()).collect();
    let meta = Meta {
        id: String::new(),
        name: format!("{stem}-fork-{tag}"),
        size_mib: source.size_mib,
        attached_to: Some(child.to_string()),
        mount_path: Some(path.clone()),
        guest_cid: source.guest_cid,
        team: source.team.clone(),
    };
    let meta = Meta {
        id: disk_id(meta.team.as_ref(), &meta.name),
        ..meta
    };
    let dir = root(state).join(&meta.id);
    std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let copied = (|| {
        let src = from.map_or_else(|| image(state, &source.id), std::path::Path::to_path_buf);
        copy_image(&src, &dir.join("disk.img"))
            .map_err(|e| format!("copying disk {}: {e}", source.name))?;
        write_meta(state, &meta).map_err(|e| format!("recording disk {}: {e}", meta.name))
    })();
    if let Err(e) = copied {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    set_held(child, true);
    Ok(Claim {
        state: Arc::clone(state),
        sandbox_id: child.to_string(),
        image: image(state, &meta.id),
        serial: meta.id,
        path,
        guest_cid: meta.guest_cid,
        kept: false,
    })
}

/// Remove the disk `id` if no sandbox holds it: a fork's copy whose sandbox
/// never came to be.
pub(crate) fn discard(state: &AppState, id: &str) {
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if by_id(state, id).is_some_and(|meta| meta.holder().is_none()) {
        let _ = std::fs::remove_dir_all(root(state).join(id));
    }
}

/// Record the context ID `sandbox_id`'s guest booted with, beside the disk it
/// holds, for a resume to give it back.
pub(crate) fn remember_guest(state: &AppState, sandbox_id: &str, cid: u64) {
    if !held(sandbox_id) {
        return;
    }
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for mut meta in all(state) {
        if meta.attached_to.as_deref() == Some(sandbox_id) {
            meta.guest_cid = Some(cid);
            if let Err(e) = write_meta(state, &meta) {
                tracing::warn!("recording disk {}'s guest: {e}", meta.name);
            }
        }
    }
}

/// Give back every disk `sandbox_id` holds. Called when a sandbox ends; a
/// sandbox that held none costs a directory listing.
pub(crate) fn release(state: &AppState, sandbox_id: &str) {
    if !held(sandbox_id) {
        return;
    }
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for mut meta in all(state) {
        if meta.attached_to.as_deref() == Some(sandbox_id) {
            meta.attached_to = None;
            meta.mount_path = None;
            meta.guest_cid = None;
            if let Err(e) = write_meta(state, &meta) {
                // Still free: the claim is believed only while held.
                tracing::warn!("releasing disk {}: {e}", meta.name);
            }
        }
    }
    set_held(sandbox_id, false);
}

/// The disk `sandbox_id` already holds, to attach to its next guest: what a
/// reboot boots with. Dropping it gives nothing back; the sandbox's end does.
pub(crate) fn reattach(state: &Arc<AppState>, sandbox_id: &str) -> Option<Claim> {
    if !held(sandbox_id) {
        return None;
    }
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let meta = all(state)
        .into_iter()
        .find(|m| m.attached_to.as_deref() == Some(sandbox_id))?;
    Some(Claim {
        state: Arc::clone(state),
        sandbox_id: sandbox_id.to_string(),
        image: image(state, &meta.id),
        path: meta.mount_path.clone()?,
        guest_cid: meta.guest_cid,
        serial: meta.id,
        kept: true,
    })
}

/// Whether `sandbox_id` holds a disk, for the operations it rules out.
pub(crate) fn holds_one(sandbox_id: &str) -> bool {
    held(sandbox_id)
}

/// Whether `sandbox_id` holds a disk and booted with it attached, as against
/// being restored from a template and given it afterwards. A guest that
/// booted has memory that is a change against no image, which decides how it
/// is paused and forked.
pub(crate) fn cold_booted(state: &AppState, sandbox_id: &str) -> bool {
    if !held(sandbox_id) {
        return false;
    }
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all(state)
        .into_iter()
        .any(|m| m.attached_to.as_deref() == Some(sandbox_id) && m.guest_cid.is_some())
}

/// Mount, at `path`, a disk of `bytes` that was just put behind a guest's
/// block device in place of the placeholder its template booted with.
///
/// Three things first. The guest learns the new size from an interrupt and a
/// piece of deferred work, so this waits until it reports it. The guest read
/// the placeholder when it probed it, and those blocks are in its cache:
/// they are dropped, or the mount would read the placeholder's zeros where
/// the disk's superblock is. Only then is it mounted.
pub(crate) async fn mount_swapped(vm: &Arc<AgentVM>, path: &str, bytes: u64) -> Result<(), String> {
    let sectors = bytes / 512;
    match vm
        .mount_block_in_guest("/dev/vda", path, Some(sectors), true, MOUNT_TIMEOUT)
        .await
    {
        Ok(true) => {
            tracing::debug!("mounting the swapped disk at {path}: using agent op");
            return Ok(());
        }
        Ok(false) => return Err("the guest never saw its disk change size".to_string()),
        Err(e) if ih2_agent::is_unsupported_op(&e) => {
            tracing::debug!("mounting the swapped disk at {path}: falling back to shell");
        }
        Err(e) => return Err(format!("mounting the disk at {path} failed: {e}")),
    }
    let script = format!(
        "i=0; while [ \"$(/bin/busybox cat /sys/block/vda/size 2>/dev/null)\" != \"{sectors}\" ]; do \
         i=$((i+1)); [ $i -gt 200 ] && exit 9; /bin/busybox sleep 0.01; done; \
         /bin/busybox sync; echo 1 > /proc/sys/vm/drop_caches; \
         /bin/busybox mkdir -p {path} && /bin/busybox mount -t ext4 /dev/vda {path}"
    );
    let out = vm
        .exec_in_guest(
            "/bin/busybox",
            &["sh".to_string(), "-c".to_string(), script],
            MOUNT_TIMEOUT,
        )
        .await
        .map_err(|e| format!("mounting the disk: {e}"))?;
    match out.exit_code {
        Some(0) => Ok(()),
        Some(9) => Err("the guest never saw its disk change size".to_string()),
        code => Err(format!(
            "mounting the disk at {path} failed ({code:?}): {}",
            out.stderr.trim()
        )),
    }
}

/// Mount the attached disk in the guest at `path`.
pub(crate) async fn mount(vm: &Arc<AgentVM>, path: &str) -> Result<(), String> {
    mount_device(vm, "/dev/vda", path).await
}

/// Mount the disk at `device` in the guest at `path`: `/dev/vda` in a
/// microVM, `/dev/wda` in a wasm machine.
pub(crate) async fn mount_device(
    vm: &Arc<AgentVM>,
    device: &str,
    path: &str,
) -> Result<(), String> {
    match vm
        .mount_block_in_guest(device, path, None, false, MOUNT_TIMEOUT)
        .await
    {
        Ok(_) => {
            tracing::debug!("mounting the disk at {path}: using agent op");
            return Ok(());
        }
        Err(e) if ih2_agent::is_unsupported_op(&e) => {
            tracing::debug!("mounting the disk at {path}: falling back to shell");
        }
        Err(e) => return Err(format!("mounting the disk at {path} failed: {e}")),
    }
    let script =
        format!("/bin/busybox mkdir -p {path} && /bin/busybox mount -t ext4 {device} {path}");
    let out = vm
        .exec_in_guest(
            "/bin/busybox",
            &["sh".to_string(), "-c".to_string(), script],
            MOUNT_TIMEOUT,
        )
        .await
        .map_err(|e| format!("mounting the disk: {e}"))?;
    if out.exit_code == Some(0) {
        Ok(())
    } else {
        Err(format!(
            "mounting the disk at {path} failed ({:?}): {}",
            out.exit_code,
            out.stderr.trim()
        ))
    }
}

/// Write `bytes` to `path`, replacing what was there, and onto the disk. All
/// through one handle: Windows flushes only one that may write.
pub(crate) fn write_synced(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_written_and_replaced_on_every_platform() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        for bytes in [b"a longer first one".as_slice(), b"second"] {
            write_synced(&path, bytes).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn a_disk_id_is_derived_from_its_name() {
        assert_eq!(disk_id(None, "data"), disk_id(None, "data"));
        assert_ne!(disk_id(None, "data"), disk_id(None, "other"));
        assert!(disk_id(None, "data").starts_with("disk-"));
        assert!(valid_name(&disk_id(None, "data")));
    }

    /// Two teams' disks of one name have two IDs, and neither is the
    /// teamless disk's.
    #[test]
    fn a_disk_id_is_derived_from_its_team_too() {
        let red = TeamId::parse("red").unwrap();
        let blue = TeamId::parse("blue").unwrap();
        assert_ne!(disk_id(Some(&red), "data"), disk_id(Some(&blue), "data"));
        assert_ne!(disk_id(Some(&red), "data"), disk_id(None, "data"));
        assert_eq!(disk_id(Some(&red), "data"), disk_id(Some(&red), "data"));
    }

    /// A temporary disk directory with one disk of each of three teams and
    /// one teamless, all named "data".
    fn three_teams_one_name() -> (PathBuf, [String; 4]) {
        let root = std::env::temp_dir().join(format!("ih2-disks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let red = TeamId::parse("red").unwrap();
        let blue = TeamId::parse("blue").unwrap();
        let green = TeamId::parse("green").unwrap();
        let mut ids = [String::new(), String::new(), String::new(), String::new()];
        for (i, team) in [Some(&red), Some(&blue), Some(&green), None]
            .into_iter()
            .enumerate()
        {
            let meta = Meta {
                id: disk_id(team, "data"),
                name: "data".into(),
                size_mib: 16,
                attached_to: None,
                mount_path: None,
                guest_cid: None,
                team: team.cloned(),
            };
            std::fs::create_dir_all(root.join(&meta.id)).unwrap();
            // Not `write_meta_in`: its fsync of a read-only handle is refused on
            // Windows, and the record's bytes are all these tests need.
            let bytes = serde_json::to_vec(&meta).unwrap();
            std::fs::write(root.join(&meta.id).join("meta.json"), bytes).unwrap();
            ids[i] = meta.id;
        }
        (root, ids)
    }

    /// A team sees its own disks and no other's; a caller without a team
    /// sees all of them.
    #[test]
    fn a_team_lists_gets_and_names_only_its_own_disks() {
        let (root, [red, blue, green, teamless]) = three_teams_one_name();
        let red_team = TeamId::parse("red").unwrap();
        let blue_team = TeamId::parse("blue").unwrap();
        let ids = |team: Option<&TeamId>| -> Vec<String> {
            visible_in(&root, team).into_iter().map(|m| m.id).collect()
        };
        assert_eq!(ids(Some(&red_team)), vec![red.clone()]);
        assert_eq!(ids(Some(&blue_team)), vec![blue.clone()]);
        assert!(!ids(Some(&red_team)).contains(&teamless));
        let mut every = ids(None);
        every.sort();
        let mut expected = [red.clone(), blue.clone(), green, teamless.clone()].to_vec();
        expected.sort();
        assert_eq!(every, expected);
        assert!(reachable_in(&root, Some(&blue_team), &red).is_none());
        assert!(reachable_in(&root, Some(&red_team), &red).is_some());
        assert!(reachable_in(&root, Some(&red_team), &teamless).is_none());
        assert!(reachable_in(&root, None, &teamless).is_some());
        // A name is one team's disk: each team finds its own by name.
        let named = |team: Option<&TeamId>| by_name_in(&root, team, "data").map(|m| m.id);
        assert_eq!(named(Some(&red_team)), Some(red.clone()));
        assert_eq!(named(None), Some(teamless.clone()));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Another team's disk answers as a missing one does, and is not removed;
    /// the owner's is.
    #[test]
    fn a_team_cannot_delete_another_teams_disk() {
        let (root, [red, blue, _green, teamless]) = three_teams_one_name();
        let red_team = TeamId::parse("red").unwrap();
        let blue_team = TeamId::parse("blue").unwrap();
        let (status, _) = remove_in(&root, Some(&blue_team), &red).unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = remove_in(&root, Some(&red_team), &teamless).unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(root.join(&red).join("meta.json").exists());
        assert!(root.join(&teamless).join("meta.json").exists());
        assert!(remove_in(&root, Some(&red_team), &red).is_ok());
        assert!(!root.join(&red).exists());
        assert!(remove_in(&root, None, &blue).is_ok(), "no team deletes any");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The disk record keeps its team, and a record from before teams has none.
    #[test]
    fn a_disk_record_keeps_its_team_and_an_old_one_has_none() {
        let old: Meta =
            serde_json::from_str(r#"{"diskID":"disk-1","name":"data","sizeMiB":16}"#).unwrap();
        assert!(old.team.is_none());
        assert!(old.reachable_by(None));
        assert!(!old.reachable_by(Some(&TeamId::parse("red").unwrap())));
        let red = TeamId::parse("red").unwrap();
        let reds = Meta {
            team: Some(red.clone()),
            ..old
        };
        assert_eq!(serde_json::to_value(&reds).unwrap()["teamID"], "red");
    }

    #[test]
    fn mount_paths_cannot_smuggle_shell_or_escape() {
        assert!(valid_mount_path("/data"));
        assert!(valid_mount_path("/mnt/disk-1"));
        assert!(!valid_mount_path("data"));
        assert!(!valid_mount_path("/"));
        assert!(!valid_mount_path("/data; rm -rf /"));
        assert!(!valid_mount_path("/a/../etc"));
        assert!(!valid_mount_path("/$(id)"));
    }

    #[test]
    fn a_claim_counts_only_while_this_process_holds_it() {
        let meta = Meta {
            id: disk_id(None, "x"),
            name: "x".into(),
            size_mib: 16,
            attached_to: Some("sbx-from-a-dead-daemon".into()),
            mount_path: Some("/data".into()),
            guest_cid: None,
            team: None,
        };
        assert_eq!(meta.holder(), None, "a claim nobody holds is stale");
        set_held("sbx-from-a-dead-daemon", true);
        assert_eq!(meta.holder(), Some("sbx-from-a-dead-daemon"));
        set_held("sbx-from-a-dead-daemon", false);
        assert_eq!(meta.holder(), None);
    }
}
