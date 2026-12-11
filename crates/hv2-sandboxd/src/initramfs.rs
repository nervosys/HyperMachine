//! Writing a template's initramfs from a pulled image and the guest kit --
//! what `tools/guest-image/build.sh --rootfs` does, without `cpio` or a
//! scratch directory, for a node that builds templates while it runs.
//!
//! `newc` cpio, gzipped: every entry owned by root, every mtime zero, paths
//! in sorted order -- the same image from the same inputs, byte for byte.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::oci::{Entry, Image};

/// What every template's guest needs beside the image: the agent, busybox,
/// init, and optionally a CA bundle -- the files `build.sh` installs.
#[derive(Debug, Clone)]
pub struct GuestKit {
    pub dir: PathBuf,
}

impl GuestKit {
    fn file(&self, name: &str) -> Result<Vec<u8>, String> {
        std::fs::read(self.dir.join(name))
            .map_err(|e| format!("the guest kit's {name} ({}): {e}", self.dir.display()))
    }

    /// Check the kit has what it must before anything is pulled.
    pub fn check(dir: &Path) -> Result<Self, String> {
        let kit = Self {
            dir: dir.to_path_buf(),
        };
        for name in ["hv2-guest-agentd", "busybox", "init"] {
            kit.file(name)?;
        }
        Ok(kit)
    }
}

const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;

/// Kernel command line for booting an OCI image archive built by
/// [`build_wasm_rootfs`] inside `unkernel.wasm`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const WASM_OCI_CMDLINE: &str = "console=hvc0 rdinit=/hv2/oci-init";

/// Kernel command line for booting a persistent wasm machine from its ext4
/// root disk (`/dev/wda`) via [`build_wasm_machine_init`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const WASM_MACHINE_CMDLINE: &str = "console=hvc0 rdinit=/hv2/machine-init";

/// Kernel command line for seeding a fresh ext4 root disk (`/dev/wda`) from a
/// wasm kernel's bundled initramfs via [`build_wasm_seed_init`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const WASM_SEED_CMDLINE: &str = "console=hvc0 rdinit=/hv2/seed-disk";

/// Init script run by `unkernel.wasm` to boot a persistent machine from its
/// ext4 root disk (`/dev/wda`): mounts kernel filesystems, configures loopback
/// and DHCP on `eth0` (using unkernel's bundled busybox so shell-free OCI
/// root disks get networking too), mounts `/dev/wda` on `/hv2/root`, copies
/// DHCP's `/etc/resolv.conf`, moves `/dev`, `/proc`, `/sys`, and `/run`,
/// mounts tmpfs on `/tmp`, pivots root cleanly onto `/dev/wda`, unmounts the
/// initramfs, and execs `/hv2/agentd` as PID 1.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const WASM_MACHINE_INIT: &str = "#!/bin/busybox sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
/bin/busybox mount -t devtmpfs devtmpfs /dev
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mkdir -p /dev/pts /run /hv2/root
/bin/busybox mount -t devpts devpts /dev/pts
/bin/busybox mount -t tmpfs -o mode=755 tmpfs /run
/bin/busybox ip link set lo up 2>/dev/null || true
if [ -e /sys/class/net/eth0 ]; then
\t/bin/busybox ip link set eth0 up 2>/dev/null || true
\t/bin/busybox ln -sf / /run/kw-lower
\t/bin/busybox udhcpc -i eth0 -s /usr/lib/kw/udhcpc -q -n -t 5 -T 1 >/dev/null 2>&1 || true
fi
i=0
while [ ! -b /dev/wda ] && [ $i -lt 100 ]; do
\t/bin/busybox sleep 0.02
\ti=$((i + 1))
done
/bin/busybox mount -t ext4 /dev/wda /hv2/root || exit 1
if [ -s /etc/resolv.conf ]; then
\t/bin/busybox mkdir -p /hv2/root/etc
\t/bin/busybox rm -f /hv2/root/etc/resolv.conf
\t/bin/busybox cp /etc/resolv.conf /hv2/root/etc/resolv.conf 2>/dev/null || true
fi
/bin/busybox mkdir -p /hv2/root/dev /hv2/root/proc /hv2/root/sys /hv2/root/tmp /hv2/root/run
for m in dev proc sys run; do
\t/bin/busybox mount --move \"/$m\" \"/hv2/root/$m\"
done
/bin/busybox mount -t tmpfs -o mode=1777 tmpfs /hv2/root/tmp
/bin/busybox mkdir -p /hv2/root/run/.oldroot
cd /hv2/root || exit 1
/bin/busybox pivot_root . run/.oldroot || exit 1
/run/.oldroot/bin/busybox umount -l /run/.oldroot 2>/dev/null || true
exec /hv2/agentd
";

/// One-shot init script run at `POST /machines` creation time for a
/// kernel-bundled wasm template (such as `base`): copies the kernel's bundled
/// initramfs and `/hv2/agentd` onto the freshly formatted ext4 `/dev/wda`,
/// syncs and unmounts cleanly, and powers off (`iu` exits 0). On any error it
/// calls `reboot -f` (`iu` exits non-zero) so failures are surfaced immediately.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const WASM_SEED_INIT: &str = "#!/bin/busybox sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
fail() {
\techo \"HV2_SEED_FAILED: $1\" >&2
\t/bin/busybox sync 2>/dev/null || true
\t/bin/busybox umount /hv2/root 2>/dev/null || true
\t/bin/busybox reboot -f
}
/bin/busybox mount -t devtmpfs devtmpfs /dev || fail devtmpfs
/bin/busybox mount -t proc proc /proc || fail proc
/bin/busybox mount -t sysfs sysfs /sys || fail sysfs
/bin/busybox mkdir -p /hv2/root /run || fail mkdir
i=0
while [ ! -b /dev/wda ] && [ $i -lt 100 ]; do
\t/bin/busybox sleep 0.02
\ti=$((i + 1))
done
/bin/busybox mount -t ext4 /dev/wda /hv2/root || fail mount-wda
for p in /*; do
\tn=\"${p#/}\"
\tcase \"$n\" in
\t\tdev|proc|sys|tmp|run|hv2|lost+found) continue ;;
\tesac
\t/bin/busybox cp -a \"$p\" /hv2/root/ || fail \"copy-$n\"
done
/bin/busybox mkdir -p /hv2/root/hv2 /hv2/root/dev /hv2/root/proc /hv2/root/sys /hv2/root/tmp /hv2/root/run /hv2/root/etc || fail dirs
/bin/busybox cp -a /hv2/agentd /hv2/root/hv2/agentd || fail agentd
if [ ! -e /hv2/root/etc/hosts ]; then
\tprintf '127.0.0.1 localhost\\n::1 localhost\\n' > /hv2/root/etc/hosts || fail hosts
fi
/bin/busybox sync || fail sync
/bin/busybox umount /hv2/root || fail umount
/bin/busybox poweroff -f
";

/// Build the uncompressed `newc` cpio archive passed to `iu --initrd-append`
/// when booting any persistent wasm machine from its ext4 root disk (`/dev/wda`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn build_wasm_machine_init() -> Result<Vec<u8>, String> {
    let mut entries = BTreeMap::new();
    entries.insert("hv2".to_string(), Entry::Dir { mode: 0o755 });
    entries.insert(
        "hv2/machine-init".to_string(),
        Entry::File {
            mode: 0o755,
            data: WASM_MACHINE_INIT.as_bytes().to_vec(),
        },
    );
    write_uncompressed(&entries)
}

/// Build the uncompressed `newc` cpio archive used once at `POST /machines`
/// creation time to copy a wasm kernel's bundled initramfs and `agent` onto
/// the machine's persistent ext4 root disk (`/dev/wda`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn build_wasm_seed_init(agent: &[u8]) -> Result<Vec<u8>, String> {
    let mut entries = BTreeMap::new();
    entries.insert("hv2".to_string(), Entry::Dir { mode: 0o755 });
    entries.insert(
        "hv2/seed-disk".to_string(),
        Entry::File {
            mode: 0o755,
            data: WASM_SEED_INIT.as_bytes().to_vec(),
        },
    );
    entries.insert(
        "hv2/agentd".to_string(),
        Entry::File {
            mode: 0o755,
            data: agent.to_vec(),
        },
    );
    write_uncompressed(&entries)
}

/// Init script run by `unkernel.wasm` before pivoting into `/hv2/root`:
/// mounts kernel filesystems, configures loopback and DHCP on `eth0` (using
/// unkernel's bundled busybox so even distroless/shell-free OCI images get a
/// working network and `/etc/resolv.conf`), pivots root into `/hv2/root` so
/// `/` holds exclusively the OCI image's files, detaches the old initramfs,
/// and execs `/hv2/agentd` as PID 1.
const WASM_OCI_INIT: &str = "#!/bin/busybox sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
/bin/busybox mount -t devtmpfs devtmpfs /dev
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mkdir -p /dev/pts /run
/bin/busybox mount -t devpts devpts /dev/pts
/bin/busybox mount -t tmpfs -o mode=755 tmpfs /run
/bin/busybox ip link set lo up 2>/dev/null || true
if [ -e /sys/class/net/eth0 ]; then
\t/bin/busybox ip link set eth0 up 2>/dev/null || true
\t/bin/busybox ln -sf / /run/kw-lower
\t/bin/busybox udhcpc -i eth0 -s /usr/lib/kw/udhcpc -q -n -t 5 -T 1 >/dev/null 2>&1 || true
\tif [ -s /etc/resolv.conf ]; then
\t\t/bin/busybox mkdir -p /hv2/root/etc
\t\t/bin/busybox cp /etc/resolv.conf /hv2/root/etc/resolv.conf 2>/dev/null || true
\tfi
fi
/bin/busybox mkdir -p /hv2/root/dev /hv2/root/proc /hv2/root/sys /hv2/root/tmp /hv2/root/run
/bin/busybox mount --bind /hv2/root /hv2/root
for m in dev proc sys run; do
\t/bin/busybox mount --move /$m /hv2/root/$m
done
/bin/busybox mount -t tmpfs -o mode=1777 tmpfs /hv2/root/tmp
/bin/busybox mkdir -p /hv2/root/run/.oldroot
cd /hv2/root || exit 1
/bin/busybox pivot_root . run/.oldroot || exit 1
/run/.oldroot/bin/busybox umount -l /run/.oldroot 2>/dev/null || true
exec /hv2/agentd
";

/// Build an uncompressed `newc` cpio archive for `iu --initrd-append` from a
/// pulled `linux/arm64` OCI [`Image`] and the aarch64 `hv2-guest-agentd`
/// binary.
///
/// The OCI filesystem is placed under `hv2/root/` with `/hv2/oci-init`
/// pivoting into it and execing `/hv2/agentd` as PID 1, so `/` inside the
/// running guest contains exclusively the OCI image (with zero files from
/// `unkernel.wasm`'s bundled initrd) and works even for shell-free/distroless
/// images. No `--guest-kit` is required.
pub fn build_wasm_rootfs(image: &Image, agent: &[u8]) -> Result<Vec<u8>, String> {
    let mut inner = through_links(&image.entries);
    for dir in ["dev", "proc", "sys", "tmp", "etc", "root", "run", "hv2"] {
        inner
            .entry(dir.to_string())
            .or_insert(Entry::Dir { mode: 0o755 });
    }
    // Docker's per-container files, which init and the gateway supply.
    for gone in ["etc/resolv.conf", "etc/hostname", "etc/hosts", ".dockerenv"] {
        inner.remove(gone);
    }
    inner.insert(
        resolved(&inner, "etc/hosts"),
        Entry::File {
            mode: 0o644,
            data: b"127.0.0.1 localhost\n::1 localhost\n".to_vec(),
        },
    );
    inner.insert(
        "hv2/agentd".to_string(),
        Entry::File {
            mode: 0o755,
            data: agent.to_vec(),
        },
    );

    // Preserve OCI ENV, WORKDIR, and USER via `/etc/hv2/defaults.json` so
    // `hv2-guest-agentd` applies them to every command without needing a shell.
    let mut env: BTreeMap<String, String> = image
        .env
        .iter()
        .filter_map(|line| line.split_once('='))
        .filter(|(k, _)| !k.is_empty() && !k.contains('\0'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    env.entry("PATH".to_string()).or_insert_with(|| {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()
    });
    let defaults = hv2_guest_agent::TemplateDefaults {
        cwd: image.workdir.clone(),
        user: image.user.clone(),
        env,
    };
    let defaults_bytes =
        serde_json::to_vec(&defaults).map_err(|e| format!("encoding image defaults: {e}"))?;
    inner.insert(
        resolved(&inner, "etc/hv2/defaults.json"),
        Entry::File {
            mode: 0o644,
            data: defaults_bytes,
        },
    );
    let launch =
        serde_json::json!({"entrypoint": image.entrypoint, "cmd": image.cmd, "user": image.user});
    inner.insert(
        resolved(&inner, "etc/hv2/image.json"),
        Entry::File {
            mode: 0o644,
            data: launch.to_string().into_bytes(),
        },
    );

    let mut entries = BTreeMap::new();
    entries.insert("hv2".to_string(), Entry::Dir { mode: 0o755 });
    entries.insert("hv2/root".to_string(), Entry::Dir { mode: 0o755 });
    entries.insert(
        "hv2/oci-init".to_string(),
        Entry::File {
            mode: 0o755,
            data: WASM_OCI_INIT.as_bytes().to_vec(),
        },
    );
    for (path, entry) in inner {
        let prefixed = format!("hv2/root/{path}");
        let entry = match entry {
            Entry::Link { target } => Entry::Link {
                target: format!("hv2/root/{target}"),
            },
            other => other,
        };
        entries.insert(prefixed, entry);
    }
    let parents: Vec<String> = entries
        .keys()
        .flat_map(|path| {
            let mut dirs = Vec::new();
            let mut at = path.as_str();
            while let Some((dir, _)) = at.rsplit_once('/') {
                dirs.push(dir.to_string());
                at = dir;
            }
            dirs
        })
        .collect();
    for dir in parents {
        entries.entry(dir).or_insert(Entry::Dir { mode: 0o755 });
    }
    write_uncompressed(&entries)
}

/// The image's filesystem with the kit on top, as a gzipped `newc` cpio.
pub fn build(image: &Image, kit: &GuestKit) -> Result<Vec<u8>, String> {
    // Every path through the guest's own symlinks, so no entry of the archive
    // is below a symlink: a reader that unpacks it onto a disk (the node
    // does, to make a machine's root) can then refuse any that is.
    let mut entries = through_links(&image.entries);
    let exec = |data| Entry::File { mode: 0o755, data };
    for dir in ["bin", "sbin", "dev", "proc", "sys", "tmp", "etc", "root"] {
        entries
            .entry(dir.to_string())
            .or_insert(Entry::Dir { mode: 0o755 });
    }
    // Where the image's /bin is a symlink (merged /usr), the kit goes where
    // it points, as `cp` into the directory would put it.
    let bin = resolved(&entries, "bin/x")
        .strip_suffix("/x")
        .map_or_else(|| "bin".to_string(), str::to_string);
    // The image's own busybox, if it has one (alpine, busybox), is its to
    // keep: it runs against the image's libc, and replacing it would change
    // every applet the image links to it. The kit's static one fills the gap
    // where there is none, which init needs.
    if let std::collections::btree_map::Entry::Vacant(slot) =
        entries.entry(format!("{bin}/busybox"))
    {
        slot.insert(exec(kit.file("busybox")?));
    }
    entries.insert(
        format!("{bin}/hv2-guest-agentd"),
        exec(kit.file("hv2-guest-agentd")?),
    );
    entries.insert("init".to_string(), exec(kit.file("init")?));
    let sh = format!("{bin}/sh");
    entries.entry(sh).or_insert(Entry::Symlink {
        target: "busybox".into(),
    });
    if let Ok(shim) = kit.file("bash-shim") {
        entries.entry(format!("{bin}/bash")).or_insert(exec(shim));
    }
    if let Ok(bundle) = kit.file("ca-certificates.crt") {
        // Fedora's /etc/ssl/certs is a link to /etc/pki/tls/certs.
        entries.insert(
            resolved(&entries, "etc/ssl/certs/ca-certificates.crt"),
            Entry::File {
                mode: 0o644,
                data: bundle,
            },
        );
    }
    // The image's environment, for init to load before the agent starts.
    // The keys are written bare into a shell script, so only a name the shell
    // would take as a variable is: the image's own text is not trusted not to
    // be `X=1; touch /y; export Z`.
    let env: String = image
        .env
        .iter()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| valid_env_key(key))
        .map(|(key, value)| format!("export {key}='{}'\n", value.replace('\'', "'\\''")))
        .collect();
    entries.insert(
        resolved(&entries, "etc/hv2-env"),
        Entry::File {
            mode: 0o644,
            data: env.into_bytes(),
        },
    );
    // The image's `WORKDIR` and `USER`, which the agent applies to every
    // program started without its own, and its `ENTRYPOINT` and `CMD`, which
    // a client reads to run the image as `docker run` would.
    if image.workdir.is_some() || image.user.is_some() {
        let defaults = serde_json::json!({"cwd": image.workdir, "user": image.user});
        entries.insert(
            resolved(&entries, "etc/hv2/defaults.json"),
            Entry::File {
                mode: 0o644,
                data: defaults.to_string().into_bytes(),
            },
        );
    }
    let launch =
        serde_json::json!({"entrypoint": image.entrypoint, "cmd": image.cmd, "user": image.user});
    entries.insert(
        resolved(&entries, "etc/hv2/image.json"),
        Entry::File {
            mode: 0o644,
            data: launch.to_string().into_bytes(),
        },
    );
    // Docker's per-container files, which the gateway and kernel supply.
    for gone in ["etc/resolv.conf", "etc/hostname", "etc/hosts", ".dockerenv"] {
        entries.remove(gone);
    }
    // Every parent a directory, since the kernel's unpacker makes none.
    let parents: Vec<String> = entries
        .keys()
        .flat_map(|path| {
            let mut dirs = Vec::new();
            let mut at = path.as_str();
            while let Some((dir, _)) = at.rsplit_once('/') {
                dirs.push(dir.to_string());
                at = dir;
            }
            dirs
        })
        .collect();
    for dir in parents {
        entries.entry(dir).or_insert(Entry::Dir { mode: 0o755 });
    }
    write(&entries)
}

/// Whether `key` is a shell variable name: `[A-Za-z_][A-Za-z0-9_]*`.
fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `path` as the guest's filesystem reaches it: each symlink among its parent
/// directories followed, within `entries` -- an absolute target from the
/// root, a relative one from the link's directory, `..` held at the root.
/// The last component is not followed. A path through more than 40 links (a
/// loop) is returned as it came.
pub(crate) fn resolved(entries: &BTreeMap<String, Entry>, path: &str) -> String {
    let mut pending: Vec<&str> = path.split('/').rev().collect();
    let mut done: Vec<&str> = Vec::new();
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        match part {
            "" | "." => continue,
            ".." => {
                done.pop();
                continue;
            }
            _ => {}
        }
        done.push(part);
        if pending.iter().all(|p| p.is_empty() || *p == ".") {
            break; // the last component names the entry itself
        }
        if let Some(Entry::Symlink { target }) = entries.get(&done.join("/")) {
            hops += 1;
            if hops > 40 {
                return path.to_string();
            }
            done.pop();
            if target.starts_with('/') {
                done.clear();
            }
            pending.extend(target.split('/').rev());
        }
    }
    done.join("/")
}

/// `entries` with every path (and hard link target) given as [`resolved`].
pub(crate) fn through_links(entries: &BTreeMap<String, Entry>) -> BTreeMap<String, Entry> {
    let mut out = BTreeMap::new();
    for (path, entry) in entries {
        let entry = match entry {
            Entry::Link { target } => Entry::Link {
                target: resolved(entries, target),
            },
            other => other.clone(),
        };
        out.insert(resolved(entries, path), entry);
    }
    out
}

/// The file a hard link finally names, following links to links; `None`
/// if it names no regular file (a target whited out, or never there).
fn link_root<'a>(entries: &'a BTreeMap<String, Entry>, mut target: &'a str) -> Option<&'a str> {
    for _ in 0..16 {
        match entries.get(target)? {
            Entry::File { .. } => return Some(target),
            Entry::Link { target: next } => target = next,
            _ => return None,
        }
    }
    None
}

fn write(entries: &BTreeMap<String, Entry>) -> Result<Vec<u8>, String> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    write_to(entries, &mut gz)?;
    gz.finish().map_err(|e| e.to_string())
}

fn write_uncompressed(entries: &BTreeMap<String, Entry>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    write_to(entries, &mut out)?;
    Ok(out)
}

fn write_to(entries: &BTreeMap<String, Entry>, out: &mut impl Write) -> Result<(), String> {
    // Hard links, grouped by the file they share. In an initramfs the
    // kernel keeps the data of the *first* entry of an inode it meets and
    // links every later one to it, discarding their data -- so the group's
    // first path in archive order carries the bytes, and every member the
    // same inode number and link count.
    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (path, entry) in entries {
        let root = match entry {
            Entry::Link { target } => link_root(entries, target),
            Entry::File { .. } => Some(path.as_str()),
            _ => None,
        };
        if let Some(root) = root {
            groups.entry(root).or_default().push(path);
        }
    }
    let mut group_of: BTreeMap<&str, (&str, u32)> = BTreeMap::new();
    for (root, members) in &groups {
        for member in members {
            group_of.insert(member, (root, members.len() as u32));
        }
    }
    let mut ino_of: BTreeMap<&str, u32> = BTreeMap::new();
    let mut next_ino = 1u32;
    for (path, entry) in entries {
        let mut nlink = 1;
        let mut ino = next_ino;
        let (mode, data): (u32, &[u8]) = match entry {
            Entry::Dir { mode } => (S_IFDIR | mode, &[]),
            Entry::Symlink { target } => (S_IFLNK | 0o777, target.as_bytes()),
            Entry::File { .. } | Entry::Link { .. } => {
                let Some(&(root, count)) = group_of.get(path.as_str()) else {
                    continue; // a link to nothing
                };
                let Some(Entry::File { mode, data }) = entries.get(root) else {
                    continue;
                };
                nlink = count;
                match ino_of.get(root) {
                    // A later member: the inode, no data.
                    Some(&shared) => {
                        ino = shared;
                        (S_IFREG | mode, &[][..])
                    }
                    None => {
                        ino_of.insert(root, ino);
                        (S_IFREG | mode, &data[..])
                    }
                }
            }
        };
        if ino == next_ino {
            next_ino += 1;
        }
        record(out, ino, mode, nlink, path, data).map_err(|e| e.to_string())?;
    }
    record(out, 0, 0, 1, "TRAILER!!!", &[]).map_err(|e| e.to_string())
}

/// One `newc` record: the 110-byte header, the NUL-terminated name padded
/// to four bytes, the data padded to four.
fn record(
    out: &mut impl Write,
    ino: u32,
    mode: u32,
    nlink: u32,
    name: &str,
    data: &[u8],
) -> std::io::Result<()> {
    let nlink = if mode & 0o170_000 == S_IFDIR {
        2
    } else {
        nlink
    };
    let name_len = name.len() + 1;
    let header = format!(
        "070701{ino:08x}{mode:08x}{uid:08x}{gid:08x}{nlink:08x}{mtime:08x}{size:08x}\
         {dmaj:08x}{dmin:08x}{rmaj:08x}{rmin:08x}{name_len:08x}{check:08x}",
        uid = 0,
        gid = 0,
        mtime = 0,
        size = data.len(),
        dmaj = 0,
        dmin = 0,
        rmaj = 0,
        rmin = 0,
        check = 0,
    );
    out.write_all(header.as_bytes())?;
    out.write_all(name.as_bytes())?;
    out.write_all(&[0])?;
    out.write_all(&vec![0; (4 - (110 + name_len) % 4) % 4])?;
    out.write_all(data)?;
    out.write_all(&vec![0; (4 - data.len() % 4) % 4])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(data: &str) -> Entry {
        Entry::File {
            mode: 0o644,
            data: data.as_bytes().to_vec(),
        }
    }

    fn link(target: &str) -> Entry {
        Entry::Symlink {
            target: target.into(),
        }
    }

    /// Paths are followed through symlinks the way the guest's kernel would:
    /// the last component is the entry, every other one a directory.
    #[test]
    fn a_path_is_resolved_through_the_symlinks_among_its_parents() {
        let mut entries = BTreeMap::new();
        entries.insert("bin".to_string(), link("usr/bin"));
        entries.insert("etc/ssl/certs".to_string(), link("../pki/tls/certs"));
        entries.insert("abs".to_string(), link("/opt/x"));
        entries.insert("up".to_string(), link("../../../etc"));
        entries.insert("loop".to_string(), link("loop"));
        entries.insert("usr/bin/sh".to_string(), link("busybox"));
        assert_eq!(resolved(&entries, "bin/sh"), "usr/bin/sh");
        assert_eq!(resolved(&entries, "bin"), "bin", "the last is not followed");
        assert_eq!(resolved(&entries, "usr/bin/sh"), "usr/bin/sh");
        assert_eq!(
            resolved(&entries, "etc/ssl/certs/ca.crt"),
            "etc/pki/tls/certs/ca.crt"
        );
        assert_eq!(resolved(&entries, "abs/y/z"), "opt/x/y/z");
        assert_eq!(resolved(&entries, "up/passwd"), "etc/passwd", "held at /");
        assert_eq!(resolved(&entries, "loop/x"), "loop/x", "a loop gives up");
        assert_eq!(resolved(&entries, "plain/a/b"), "plain/a/b");
    }

    /// Nothing in a built archive is below a symlink, whatever the image held.
    #[test]
    fn a_built_archive_has_no_entry_below_a_symlink() {
        let mut entries = BTreeMap::new();
        entries.insert("bin".to_string(), link("usr/bin"));
        entries.insert("usr/bin".to_string(), Entry::Dir { mode: 0o755 });
        entries.insert("bin/tool".to_string(), file("t"));
        entries.insert(
            "bin/alias".to_string(),
            Entry::Link {
                target: "bin/tool".into(),
            },
        );
        entries.insert("evil".to_string(), link("/etc/cron.d"));
        entries.insert("evil/x".to_string(), file("x"));
        let out = through_links(&entries);
        assert!(out.contains_key("usr/bin/tool"), "{:?}", out.keys());
        assert!(
            matches!(&out["usr/bin/alias"], Entry::Link { target } if target == "usr/bin/tool")
        );
        assert!(out.contains_key("etc/cron.d/x"), "inside the guest's root");
        for path in out.keys() {
            let mut at = String::new();
            for part in path.split('/') {
                if !at.is_empty() && matches!(out.get(&at), Some(Entry::Symlink { .. })) {
                    panic!("{path} is below the symlink {at}");
                }
                at = if at.is_empty() {
                    part.to_string()
                } else {
                    format!("{at}/{part}")
                };
            }
        }
    }

    #[test]
    fn only_shell_variable_names_are_environment_keys() {
        for good in ["PATH", "_", "a1", "LD_LIBRARY_PATH", "_x_9"] {
            assert!(valid_env_key(good), "{good}");
        }
        for bad in [
            "",
            "1A",
            "A B",
            "A;touch /x;B",
            "A-B",
            "A$(x)",
            "a\nb",
            "é",
            "A=B",
        ] {
            assert!(!valid_env_key(bad), "{bad:?}");
        }
    }

    /// A written archive reads back with `cpio`'s own format rules: each
    /// header where the last record's padding ends, names and sizes intact.
    #[test]
    fn records_are_newc_and_aligned() {
        let mut entries = BTreeMap::new();
        entries.insert("bin".to_string(), Entry::Dir { mode: 0o755 });
        entries.insert(
            "bin/tool".to_string(),
            Entry::File {
                mode: 0o755,
                data: b"abcde".to_vec(),
            },
        );
        entries.insert(
            "bin/sh".to_string(),
            Entry::Symlink {
                target: "busybox".into(),
            },
        );
        let gz = write(&entries).unwrap();
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&gz[..]), &mut raw).unwrap();

        let mut at = 0;
        let mut seen = Vec::new();
        loop {
            assert_eq!(&raw[at..at + 6], b"070701", "a header at {at}");
            let field = |i: usize| {
                usize::from_str_radix(
                    std::str::from_utf8(&raw[at + 6 + 8 * i..at + 14 + 8 * i]).unwrap(),
                    16,
                )
                .unwrap()
            };
            let (mode, size, name_len) = (field(1), field(6), field(11));
            let name = std::str::from_utf8(&raw[at + 110..at + 110 + name_len - 1])
                .unwrap()
                .to_string();
            let data_at = (at + 110 + name_len + 3) & !3;
            let data = &raw[data_at..data_at + size];
            at = (data_at + size + 3) & !3;
            if name == "TRAILER!!!" {
                break;
            }
            seen.push((name, mode as u32 & 0o170_000, data.to_vec()));
        }
        assert_eq!(
            seen,
            vec![
                ("bin".to_string(), S_IFDIR, vec![]),
                ("bin/sh".to_string(), S_IFLNK, b"busybox".to_vec()),
                ("bin/tool".to_string(), S_IFREG, b"abcde".to_vec()),
            ]
        );
    }

    /// Hard links become one inode: data once, on the first in archive
    /// order, the same inode number and link count on every member.
    #[test]
    fn hard_links_share_one_inode_and_carry_data_once() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "bin/busybox".to_string(),
            Entry::File {
                mode: 0o755,
                data: vec![7; 1000],
            },
        );
        for applet in ["bin/ash", "bin/cat", "sbin/init"] {
            entries.insert(
                applet.to_string(),
                Entry::Link {
                    target: "bin/busybox".into(),
                },
            );
        }
        entries.insert(
            "bin/dangling".to_string(),
            Entry::Link {
                target: "bin/gone".into(),
            },
        );
        let gz = write(&entries).unwrap();
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&gz[..]), &mut raw).unwrap();

        let mut at = 0;
        let mut seen = Vec::new();
        loop {
            let field = |i: usize| {
                usize::from_str_radix(
                    std::str::from_utf8(&raw[at + 6 + 8 * i..at + 14 + 8 * i]).unwrap(),
                    16,
                )
                .unwrap()
            };
            let (ino, nlink, size, name_len) = (field(0), field(4), field(6), field(11));
            let name = std::str::from_utf8(&raw[at + 110..at + 110 + name_len - 1])
                .unwrap()
                .to_string();
            let data_at = (at + 110 + name_len + 3) & !3;
            at = (data_at + size + 3) & !3;
            if name == "TRAILER!!!" {
                break;
            }
            seen.push((name, ino, nlink, size));
        }
        let inos: std::collections::BTreeSet<usize> = seen.iter().map(|s| s.1).collect();
        assert_eq!(inos.len(), 1, "one inode: {seen:?}");
        assert!(seen.iter().all(|s| s.2 == 4), "nlink 4 on each: {seen:?}");
        assert_eq!(seen[0].0, "bin/ash", "archive order");
        assert_eq!(seen[0].3, 1000, "the first carries the data");
        assert!(
            seen[1..].iter().all(|s| s.3 == 0),
            "the rest carry none: {seen:?}"
        );
        assert!(
            !seen.iter().any(|s| s.0 == "bin/dangling"),
            "a link to nothing is dropped"
        );
    }

    #[test]
    fn wasm_oci_rootfs_prefixes_entries_hardlinks_defaults_and_init() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "bin/busybox".to_string(),
            Entry::File {
                mode: 0o755,
                data: b"ELF-bb".to_vec(),
            },
        );
        entries.insert(
            "bin/sh".to_string(),
            Entry::Link {
                target: "bin/busybox".to_string(),
            },
        );
        entries.insert(
            "etc/resolv.conf".to_string(),
            Entry::File {
                mode: 0o644,
                data: b"stale".to_vec(),
            },
        );
        let image = Image {
            entries,
            env: vec!["APP_ENV=wasm-oci".to_string()],
            entrypoint: vec!["/bin/sh".to_string()],
            cmd: vec!["-c".to_string(), "id".to_string()],
            workdir: Some("/app".to_string()),
            user: Some("1000".to_string()),
            digest: "sha256:abc".to_string(),
        };
        let raw = build_wasm_rootfs(&image, b"ELF-agent").unwrap();
        let mut at = 0;
        let mut names = BTreeMap::new();
        let mut inos = BTreeMap::new();
        loop {
            let field = |i: usize| {
                usize::from_str_radix(
                    std::str::from_utf8(&raw[at + 6 + 8 * i..at + 14 + 8 * i]).unwrap(),
                    16,
                )
                .unwrap()
            };
            let (ino, size, name_len) = (field(0), field(6), field(11));
            let name = std::str::from_utf8(&raw[at + 110..at + 110 + name_len - 1])
                .unwrap()
                .to_string();
            let data_at = (at + 110 + name_len + 3) & !3;
            let data = raw[data_at..data_at + size].to_vec();
            at = (data_at + size + 3) & !3;
            if name == "TRAILER!!!" {
                break;
            }
            inos.insert(name.clone(), ino);
            names.insert(name, data);
        }
        assert!(names.contains_key("hv2/oci-init"));
        assert_eq!(
            names.get("hv2/root/hv2/agentd").map(Vec::as_slice),
            Some(b"ELF-agent".as_slice())
        );
        assert!(
            !names.contains_key("hv2/root/etc/resolv.conf"),
            "container resolv.conf must be stripped"
        );
        assert_eq!(
            inos.get("hv2/root/bin/busybox"),
            inos.get("hv2/root/bin/sh"),
            "hardlinks inside the OCI image must keep sharing one inode"
        );
        let defaults: hv2_guest_agent::TemplateDefaults =
            serde_json::from_slice(names.get("hv2/root/etc/hv2/defaults.json").unwrap()).unwrap();
        assert_eq!(defaults.cwd.as_deref(), Some("/app"));
        assert_eq!(defaults.user.as_deref(), Some("1000"));
        assert_eq!(
            defaults.env.get("APP_ENV").map(String::as_str),
            Some("wasm-oci")
        );
        assert!(defaults.env.contains_key("PATH"));
    }

    #[test]
    fn wasm_machine_and_seed_inits_are_valid_uncompressed_newc_archives() {
        let parse = |raw: &[u8]| -> BTreeMap<String, Vec<u8>> {
            let mut at = 0;
            let mut out = BTreeMap::new();
            loop {
                assert_eq!(&raw[at..at + 6], b"070701");
                let field = |i: usize| {
                    usize::from_str_radix(
                        std::str::from_utf8(&raw[at + 6 + 8 * i..at + 14 + 8 * i]).unwrap(),
                        16,
                    )
                    .unwrap()
                };
                let (size, name_len) = (field(6), field(11));
                let name = std::str::from_utf8(&raw[at + 110..at + 110 + name_len - 1])
                    .unwrap()
                    .to_string();
                let data_at = (at + 110 + name_len + 3) & !3;
                let data = raw[data_at..data_at + size].to_vec();
                at = (data_at + size + 3) & !3;
                if name == "TRAILER!!!" {
                    break;
                }
                out.insert(name, data);
            }
            out
        };

        let boot = parse(&build_wasm_machine_init().unwrap());
        assert!(boot.contains_key("hv2"));
        let boot_script = std::str::from_utf8(&boot["hv2/machine-init"]).unwrap();
        assert!(boot_script.contains("mount -t ext4 /dev/wda /hv2/root"));
        assert!(boot_script.contains("pivot_root . run/.oldroot"));
        assert!(boot_script.contains("exec /hv2/agentd"));

        let seed = parse(&build_wasm_seed_init(b"ELF-agent").unwrap());
        assert_eq!(
            seed.get("hv2/agentd").map(Vec::as_slice),
            Some(b"ELF-agent".as_slice())
        );
        let seed_script = std::str::from_utf8(&seed["hv2/seed-disk"]).unwrap();
        assert!(seed_script.contains("poweroff -f"));
        assert!(seed_script.contains("umount /hv2/root"));
    }
}
