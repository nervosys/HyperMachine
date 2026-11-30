//! A node's shields on disk: the directory every service that keeps shields
//! shares the layout of.
//!
//! ```text
//! DIR/keyring.json    the trusted signers; the operator writes it
//! DIR/node.key        the node's attestation key, mode 0600, made once
//! DIR/registry.json   the shields and their measured log
//! DIR/lock            held, locked, by the one process that writes the registry
//! DIR/hits/<name>.json what each enforcer outside the writer has matched
//! ```
//!
//! One process writes `registry.json` and holds `lock` for as long as it
//! runs (see [`hold`]); the operating system lets go of it when that process
//! ends, however it ends. Others may only read the registry, through a
//! [`Follower`], which checks it as the writer did on start and refuses one
//! that does not extend the log it last accepted.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::live::Live;
use crate::measure::Event;
use crate::registry::{Policy, Registry, Saved};
use crate::sign::{Keyring, SigningKey};

pub const KEYRING: &str = "keyring.json";
pub const NODE_KEY: &str = "node.key";
pub const REGISTRY: &str = "registry.json";
pub const LOCK: &str = "lock";
pub const HITS: &str = "hits";

/// The largest `registry.json` or hits file read, so a file grown by
/// accident or on purpose cannot take a reader's memory.
pub const FILE_LIMIT: u64 = 64 << 20;

/// The keyring in `dir`, or an empty one if there is none.
///
/// # Errors
///
/// If it is unreadable, does not parse, or (on Unix) the file or its
/// directory can be written by anyone but its owner: a keyring others can
/// write vouches for nothing.
pub fn read_keyring(dir: &Path) -> Result<Keyring, String> {
    let path = dir.join(KEYRING);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            only_its_owner_writes(dir)?;
            only_its_owner_writes(&path)?;
            Keyring::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Keyring::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Refuse a file or directory that its group or anyone else can write.
#[cfg(unix)]
fn only_its_owner_writes(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .mode();
    if mode & 0o022 != 0 {
        return Err(format!(
            "{} can be written by others (mode {:o}): a keyring they can change vouches for \
             nothing; chmod go-w it",
            path.display(),
            mode & 0o7777
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn only_its_owner_writes(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// Make `dir`, and any parent missing, as only its owner may write: a
/// shield directory others could write would let them replace its keyring.
/// One that exists is left as it is (and [`read_keyring`] judges it).
///
/// # Errors
///
/// If it cannot be made.
pub fn make_private(dir: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// The node's attestation key in `dir`: read, or made once and kept.
///
/// # Errors
///
/// If it cannot be read, parsed, made or written.
pub fn node_key(dir: &Path) -> Result<SigningKey, String> {
    let path = dir.join(NODE_KEY);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            SigningKey::from_seed_hex(text.trim()).map_err(|e| format!("{}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = SigningKey::generate().map_err(|e| format!("shield key: {e}"))?;
            write_private(&path, key.seed_hex().as_bytes())?;
            Ok(key)
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Write a file only its owner can read, by renaming a whole one into place:
/// a reader sees the old file or the new one, never part of either.
///
/// # Errors
///
/// If it cannot be written or renamed.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let partial = path.with_extension("partial");
    let fail = |e: std::io::Error| format!("{}: {e}", partial.display());
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&partial).map_err(fail)?;
        file.write_all(bytes).map_err(fail)?;
        file.sync_all().map_err(fail)?;
    }
    std::fs::rename(&partial, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Take `dir`'s lock, for as long as the returned file is kept open: no
/// other process can, so no two write one registry.
///
/// # Errors
///
/// If another process holds it, or it cannot be opened.
pub fn hold(dir: &Path) -> Result<std::fs::File, String> {
    let path = dir.join(LOCK);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "{} is held: another process already keeps the shields in {}; one writes them",
            path.display(),
            dir.display()
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}

/// Read a file of at most [`FILE_LIMIT`] bytes, or `None` if there is none.
fn read_bounded(path: &Path) -> Result<Option<String>, String> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut text = String::new();
    file.take(FILE_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() as u64 > FILE_LIMIT {
        return Err(format!("{} is over {FILE_LIMIT} bytes", path.display()));
    }
    Ok(Some(text))
}

/// The registry in `dir`, checked: the log must replay to its register, each
/// entry must be what the log says, and each signature must still verify.
/// A new registry if there is no file. With it, the events checking it gave
/// (shields the keyring no longer vouches for, and expiries), and the
/// file's own log.
///
/// # Errors
///
/// If the file is unreadable or does not check out.
pub fn read_registry(
    dir: &Path,
    policy: Policy,
    keyring: &Keyring,
    now: u64,
) -> Result<(Registry, Vec<Event>, Vec<Event>), String> {
    let path = dir.join(REGISTRY);
    let Some(text) = read_bounded(&path)? else {
        return Ok((Registry::new(policy), Vec::new(), Vec::new()));
    };
    let saved: Saved =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let logged = saved.events.clone();
    let (registry, events) = Registry::restore(saved, policy, keyring, now)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((registry, events, logged))
}

/// A reader of a registry another process writes: an enforcer that is not
/// the writer, such as a jobs worker beside `hm jobs serve`.
///
/// [`Follower::refresh`] reads the directory again and, if the registry
/// checks out, puts it in force in [`Follower::live`]. What it refuses, it
/// refuses whole, and the last registry it accepted stays in force:
///
/// - one that does not check out (edited, or its log does not replay);
/// - one whose log does not begin with the log last accepted: an older
///   registry put back would undo a shield's load, an enforcement, or a
///   revocation, so a log may only grow;
/// - a missing one, once one was accepted: deleting the file is not how a
///   shield is removed;
/// - a keyring that does not parse, or that others can write.
///
/// The keyring is read again on every refresh, so revoking a signer reaches
/// a follower without a restart.
pub struct Follower {
    dir: PathBuf,
    policy: Policy,
    live: Arc<Live>,
    /// The log of the registry file last accepted.
    accepted: Option<Vec<Event>>,
}

impl Follower {
    /// Follow the shields in `dir`, starting with what is there now.
    ///
    /// # Errors
    ///
    /// If what is there does not check out: a follower that started with no
    /// shields because the file was bad would enforce nothing.
    pub fn new(dir: impl Into<PathBuf>, policy: Policy, now: u64) -> Result<Self, String> {
        let mut follower = Self {
            dir: dir.into(),
            policy,
            live: Arc::new(Live::default()),
            accepted: None,
        };
        follower.refresh(now)?;
        Ok(follower)
    }

    /// The shields in force, for the gates that ask them.
    pub fn live(&self) -> Arc<Live> {
        Arc::clone(&self.live)
    }

    /// The directory followed.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Read the directory again. `Ok(true)` if a new registry was put in
    /// force, `Ok(false)` if it was the one in force already.
    ///
    /// # Errors
    ///
    /// If it was refused; the shields in force are unchanged.
    pub fn refresh(&mut self, now: u64) -> Result<bool, String> {
        let keyring = read_keyring(&self.dir)?;
        let path = self.dir.join(REGISTRY);
        if self.accepted.is_some() && !path.exists() {
            return Err(format!(
                "{} is gone: keeping the shields last read from it in force",
                path.display()
            ));
        }
        let (registry, _, logged) = read_registry(&self.dir, self.policy, &keyring, now)?;
        if let Some(before) = &self.accepted {
            if !logged.starts_with(before) {
                return Err(format!(
                    "{} does not extend the log last read from it ({} events then, {} now): \
                     an older registry put back would undo what was done since; keeping \
                     the shields last read in force",
                    path.display(),
                    before.len(),
                    logged.len()
                ));
            }
            if logged.len() == before.len() {
                // Same log; the keyring may still have changed.
                self.live.set_keyring(keyring, now);
                return Ok(false);
            }
        }
        self.live.replace(registry, keyring);
        self.accepted = Some(logged);
        Ok(true)
    }
}

/// Where an enforcer named `name` keeps its hits in `dir`: one file per
/// enforcer, named by it with anything but `[A-Za-z0-9._-]` replaced.
pub fn hits_path(dir: &Path, name: &str) -> PathBuf {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(128)
        .collect();
    dir.join(HITS).join(format!("{safe}.json"))
}

/// Keep an enforcer's hits where the writer reads them.
///
/// # Errors
///
/// If the file cannot be written.
pub fn write_hits(dir: &Path, name: &str, hits: &crate::HitSnapshot) -> Result<(), String> {
    let path = hits_path(dir, name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string(hits).map_err(|e| e.to_string())?;
    write_private(&path, text.as_bytes())
}

/// Every enforcer's hits in `dir`, as each last wrote them. A file that
/// cannot be read or parsed is skipped, and named in the second list.
pub fn read_hits(dir: &Path) -> (Vec<(String, crate::HitSnapshot)>, Vec<String>) {
    let mut found = Vec::new();
    let mut unreadable = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir.join(HITS)) else {
        return (found, unreadable);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        match read_bounded(&path).map(|t| t.map(|t| serde_json::from_str(&t))) {
            Ok(Some(Ok(hits))) => found.push((name, hits)),
            Ok(None) => {}
            Ok(Some(Err(e))) => unreadable.push(format!("{}: {e}", path.display())),
            Err(e) => unreadable.push(e),
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    (found, unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Mode;
    use crate::sign::{KeyringEntry, KeyringFile, SignedShield};
    use crate::to_hex;

    /// A temporary directory only its owner can write, as a shield directory
    /// must be (under a umask of 002 a plain one is not).
    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    const SPEC: &str = r#"{"name":"no-ptrace","syscalls":[{"syscall":"ptrace","action":{"kind":"errno","errno":1}}],"expiresAt":4102444800}"#;

    fn keyring_file(dir: &Path, key: &SigningKey) {
        let file = KeyringFile {
            keys: vec![KeyringEntry {
                public_key: key.public_key().to_hex(),
                label: "operator".into(),
            }],
            ..Default::default()
        };
        write_private(
            &dir.join(KEYRING),
            serde_json::to_string(&file).unwrap().as_bytes(),
        )
        .unwrap();
    }

    /// The writer's side: load, save.
    fn write(dir: &Path, registry: &Registry) {
        let text = serde_json::to_string(&registry.save()).unwrap();
        write_private(&dir.join(REGISTRY), text.as_bytes()).unwrap();
    }

    #[test]
    fn a_follower_takes_what_the_writer_saves_and_refuses_a_log_put_back() {
        let dir = private_tempdir();
        let operator = SigningKey::generate().unwrap();
        keyring_file(dir.path(), &operator);
        let keyring = read_keyring(dir.path()).unwrap();

        let mut follower = Follower::new(dir.path(), Policy::default(), 10).unwrap();
        assert!(follower.live().is_empty(), "nothing yet");

        let mut registry = Registry::new(Policy::default());
        let signed = SignedShield::sign(SPEC, &operator).unwrap();
        registry.load(&signed, &keyring, "op", 10).unwrap();
        write(dir.path(), &registry);
        let monitored = std::fs::read(dir.path().join(REGISTRY)).unwrap();
        assert!(follower.refresh(11).unwrap(), "loaded");
        assert!(!follower.refresh(12).unwrap(), "unchanged");
        assert_eq!(follower.live().syscall("job", "ptrace", &[0; 6], 12), None);

        let digest = to_hex(&signed.digest());
        registry.set_mode(&digest, Mode::Enforce, "op", 13).unwrap();
        write(dir.path(), &registry);
        assert!(follower.refresh(14).unwrap());
        assert!(follower
            .live()
            .syscall("job", "ptrace", &[0; 6], 14)
            .is_some());

        // The monitored registry put back: refused, and enforcement stays.
        std::fs::write(dir.path().join(REGISTRY), &monitored).unwrap();
        let refused = follower.refresh(15).unwrap_err();
        assert!(refused.contains("does not extend"), "{refused}");
        assert!(follower
            .live()
            .syscall("job", "ptrace", &[0; 6], 15)
            .is_some());

        // Gone: refused, and enforcement stays.
        std::fs::remove_file(dir.path().join(REGISTRY)).unwrap();
        assert!(follower.refresh(16).unwrap_err().contains("is gone"));
        assert!(follower
            .live()
            .syscall("job", "ptrace", &[0; 6], 16)
            .is_some());

        // Edited into another state: refused.
        write(dir.path(), &registry);
        let text = std::fs::read_to_string(dir.path().join(REGISTRY)).unwrap();
        std::fs::write(
            dir.path().join(REGISTRY),
            text.replace("\"enforce\"", "\"monitor\""),
        )
        .unwrap();
        assert!(follower.refresh(17).is_err());
        assert!(follower
            .live()
            .syscall("job", "ptrace", &[0; 6], 17)
            .is_some());

        // Its signer revoked in the keyring: the follower retires it on its
        // own, with the registry file unchanged.
        write(dir.path(), &registry);
        assert!(!follower.refresh(18).unwrap());
        let file = KeyringFile {
            revoked_keys: vec![operator.public_key().id()],
            ..Default::default()
        };
        write_private(
            &dir.path().join(KEYRING),
            serde_json::to_string(&file).unwrap().as_bytes(),
        )
        .unwrap();
        follower.refresh(19).unwrap();
        assert_eq!(follower.live().syscall("job", "ptrace", &[0; 6], 19), None);
    }

    #[test]
    fn a_follower_that_starts_on_a_bad_registry_does_not_start() {
        let dir = private_tempdir();
        std::fs::write(dir.path().join(REGISTRY), "{}").unwrap();
        assert!(Follower::new(dir.path(), Policy::default(), 1).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_keyring_others_can_write_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = private_tempdir();
        let operator = SigningKey::generate().unwrap();
        keyring_file(dir.path(), &operator);
        let path = dir.path().join(KEYRING);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_keyring(dir.path()).is_ok());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
        assert!(read_keyring(dir.path())
            .unwrap_err()
            .contains("written by others"));
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_made_for_shields_is_its_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = private_tempdir();
        let made = dir.path().join("a/shields");
        make_private(&made).unwrap();
        let mode = std::fs::metadata(&made).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        make_private(&made).unwrap();
    }

    #[test]
    fn one_process_holds_a_directory() {
        let dir = private_tempdir();
        let held = hold(dir.path()).unwrap();
        // A second open file description is refused, as another process's is.
        assert!(hold(dir.path()).unwrap_err().contains("is held"));
        drop(held);
        assert!(hold(dir.path()).is_ok());
    }

    #[test]
    fn hits_are_kept_per_enforcer_and_read_back() {
        let dir = private_tempdir();
        let live = Live::default();
        live.record_lost(3);
        write_hits(dir.path(), "host-1/0", &live.hits()).unwrap();
        std::fs::write(dir.path().join(HITS).join("bad.json"), "{").unwrap();
        let (found, unreadable) = read_hits(dir.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "host-1_0");
        assert_eq!(found[0].1.lost, 3);
        assert_eq!(unreadable.len(), 1);
    }
}
