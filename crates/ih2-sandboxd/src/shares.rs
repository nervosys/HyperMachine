//! Folders of this host that a machine may mount.
//!
//! The daemon may hold rights its callers do not, so a caller never names a
//! folder: the operator offers some by name, and a machine asks for a name.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Names beginning so are the daemon's own.
pub(crate) const RESERVED: &str = "ih-";

/// A folder the operator offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Offered {
    pub path: PathBuf,
    pub read_only: bool,
}

/// A folder a machine asked for, and where its guest finds it.
// Other hosts have no machines.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mount {
    pub name: String,
    /// Absolute, in the guest.
    pub path: String,
    #[serde(rename = "readOnly", default)]
    pub read_only: bool,
}

/// Add the folder a `--share NAME=PATH` offers.
pub(crate) fn offer(
    offered: &mut BTreeMap<String, Offered>,
    asked: &str,
    read_only: bool,
) -> Result<(), String> {
    let (name, path) = asked
        .split_once('=')
        .ok_or_else(|| format!("--share takes NAME=PATH, not {asked:?}"))?;
    let usable = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if name.is_empty() || name.len() > 32 || !name.chars().all(usable) || name.starts_with(RESERVED)
    {
        return Err(format!(
            "--share: {name:?} is not a name: up to 32 letters, digits, '-' and '_', not \
             beginning with {RESERVED}"
        ));
    }
    let path = std::path::absolute(path).map_err(|e| format!("--share {name}: {e}"))?;
    if !path.is_dir() {
        return Err(format!(
            "--share {name}: {} is not a folder",
            path.display()
        ));
    }
    if offered
        .insert(name.to_string(), Offered { path, read_only })
        .is_some()
    {
        return Err(format!("--share: {name} is given twice"));
    }
    Ok(())
}

/// Whether this node can give a machine `asked`, or why not.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(crate) fn check(offered: &BTreeMap<String, Offered>, asked: &[Mount]) -> Result<(), String> {
    for (i, mount) in asked.iter().enumerate() {
        let name = &mount.name;
        let folder = offered
            .get(name)
            .ok_or_else(|| format!("this node offers no folder named {name:?} (see --share)"))?;
        if folder.read_only && !mount.read_only {
            return Err(format!(
                "{name} is offered read-only; ask for it with readOnly"
            ));
        }
        let plain = |part: &str| !part.is_empty() && part != "." && part != "..";
        let inside = mount.path.strip_prefix('/');
        if mount.path.len() > 255
            || mount.path.contains('\0')
            || !inside.is_some_and(|p| p.split('/').all(plain))
        {
            return Err(format!(
                "{name}: {:?} is not a plain absolute path in the guest",
                mount.path
            ));
        }
        if asked[..i].iter().any(|other| other.path == mount.path) {
            return Err(format!("two folders at {}", mount.path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(name: &str, path: &str, read_only: bool) -> Vec<Mount> {
        vec![Mount {
            name: name.into(),
            path: path.into(),
            read_only,
        }]
    }

    #[test]
    fn only_a_folder_that_exists_is_offered_and_once() {
        let here = std::env::temp_dir();
        let here = here.to_str().unwrap();
        let mut offered = BTreeMap::new();
        offer(&mut offered, &format!("build={here}"), false).unwrap();
        for bad in [
            format!("build={here}"),
            format!("ih-x={here}"),
            format!("a,b={here}"),
            format!("={here}"),
            here.to_string(),
            format!("gone={here}/no-such-folder-here"),
        ] {
            assert!(offer(&mut offered, &bad, false).is_err(), "{bad}");
        }
        assert_eq!(offered.len(), 1);
    }

    #[test]
    fn a_machine_gets_only_what_was_offered() {
        let folder = |read_only| Offered {
            path: "/x".into(),
            read_only,
        };
        let offered = BTreeMap::from([
            ("rw".to_string(), folder(false)),
            ("ro".to_string(), folder(true)),
        ]);
        let good = |m: &[Mount]| check(&offered, m).is_ok();
        assert!(good(&asked("rw", "/mnt/e/build", false)));
        assert!(good(&asked("rw", "/mnt/e/build", true)));
        assert!(good(&asked("ro", "/mnt/ro", true)));
        assert!(!good(&asked("ro", "/mnt/ro", false)));
        assert!(!good(&asked("other", "/mnt/x", true)));
        for path in ["", "/", "mnt", "/mnt/../etc", "/mnt//x", "/mnt/"] {
            assert!(!good(&asked("rw", path, false)), "{path:?}");
        }
        let twice = [asked("rw", "/mnt/a", true), asked("ro", "/mnt/a", true)].concat();
        assert!(!good(&twice));
    }
}
