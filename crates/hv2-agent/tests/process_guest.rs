//! The guest agent in a sandbox of namespaces, no VM: started over an image,
//! driven over its Unix socket, stopped, and started again over the same
//! changes.
//!
//! Needs `hv2-guest-agentd`: `HV2_GUEST_AGENTD` names it (CI builds it
//! first). Without it, or on a host that cannot enforce the namespaces,
//! this prints `skipping:` and passes, so CI's containment job fails on that
//! line.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use hv2_agent::process_guest::{ProcessGuest, ProcessGuestConfig};
use hv2_sandbox::{Bind, Control, ProcessSandbox, Sandbox};

const TIMEOUT: Duration = Duration::from_secs(20);

struct Dirs {
    base: PathBuf,
}

impl Dirs {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("hv2-pg-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for dir in ["image/etc", "changes", "work", "run"] {
            std::fs::create_dir_all(base.join(dir)).expect("scratch");
        }
        // A merged-/usr image that borrows the host's /usr, so the agent and
        // a shell find their libraries.
        for (link, target) in [
            ("bin", "usr/bin"),
            ("sbin", "usr/sbin"),
            ("lib", "usr/lib"),
            ("lib64", "usr/lib64"),
        ] {
            std::os::unix::fs::symlink(target, base.join("image").join(link)).expect("link");
        }
        std::fs::create_dir_all(base.join("image/root")).expect("image /root");
        std::fs::create_dir_all(base.join("image/tmp")).expect("image /tmp");
        std::fs::write(base.join("image/etc/hostname"), "image\n").expect("image file");
        Self { base }
    }

    fn config(&self, agent: &Path) -> ProcessGuestConfig {
        let mut config = ProcessGuestConfig::new(
            self.base.join("image"),
            self.base.join("changes"),
            self.base.join("work"),
            agent,
            self.base.join("run"),
        );
        config.binds.push(Bind {
            host: "/usr".into(),
            inside: "/usr".into(),
            writable: false,
        });
        // The agent's trace, passed in when the test is run with it.
        if let Some(trace) = std::env::var_os("HV2_AGENT_TRACE") {
            config.env.insert(
                "HV2_AGENT_TRACE".to_string(),
                trace.to_string_lossy().into_owned(),
            );
        }
        config
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .status();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn agent_binary() -> Option<PathBuf> {
    let Some(path) = std::env::var_os("HV2_GUEST_AGENTD").map(PathBuf::from) else {
        eprintln!("skipping: HV2_GUEST_AGENTD does not name hv2-guest-agentd");
        return None;
    };
    assert!(
        path.is_file(),
        "HV2_GUEST_AGENTD={} is not a file",
        path.display()
    );
    let controls = ProcessSandbox::new().controls();
    for control in [
        Control::FilesystemIsolation,
        Control::ProcessIsolation,
        Control::NetworkIsolation,
        Control::NoNewPrivileges,
        Control::SyscallShield,
    ] {
        if !controls.enforces(control) {
            eprintln!("skipping: this host does not enforce {control}");
            return None;
        }
    }
    if !Path::new("/usr/bin/sh").exists() {
        eprintln!("skipping: no /usr/bin/sh to borrow for the image");
        return None;
    }
    Some(path)
}

fn sh(guest: &ProcessGuest, script: &str) -> String {
    let out = guest
        .agent()
        .expect("connect")
        .exec("/bin/sh", &["-c".to_string(), script.to_string()], TIMEOUT)
        .unwrap_or_else(|e| {
            panic!(
                "exec {script}: {e}; the agent printed: {}",
                guest.log_text()
            )
        });
    assert_eq!(out.exit_code, Some(0), "{script}: {}", out.stderr);
    out.stdout
}

#[test]
fn the_agent_serves_a_sandbox_of_namespaces_that_keeps_its_files_across_a_stop() {
    let Some(agent) = agent_binary() else {
        return;
    };
    let dirs = Dirs::new("lifecycle");
    let config = dirs.config(&agent);

    let guest = ProcessGuest::start(&config).expect("start");
    let version = guest.wait_ready(TIMEOUT).expect("the agent answers");
    assert!(!version.is_empty());

    // PID 1 is the agent's init; the workload is root of its namespace, on
    // loopback alone, with the image for a root.
    let seen = sh(
        &guest,
        "cat /proc/1/comm; id -u; cat /etc/hostname; \
         ls /sys/class/net 2>/dev/null | tr '\\n' ' '; echo; \
         test -e /home || echo no-host-home",
    );
    assert_eq!(seen, "agentd\n0\nimage\nlo \nno-host-home\n");

    // Files by the agent's own operations, and by a program it runs.
    let mut client = guest.agent().expect("connect");
    client
        .write_file("/root/notes.txt", b"kept\n", TIMEOUT)
        .expect("write");
    assert_eq!(
        client
            .read_file("/root/notes.txt", 1024, TIMEOUT)
            .expect("read"),
        b"kept\n"
    );
    sh(
        &guest,
        "echo made > /tmp/made && (sleep 300 >/dev/null 2>&1 &) && echo",
    );
    assert_eq!(sh(&guest, "pgrep -c sleep || true").trim(), "1");
    assert_eq!(
        std::fs::read_to_string(dirs.base.join("changes/root/notes.txt")).unwrap_or_default(),
        "kept\n"
    );
    assert!(!dirs.base.join("image/root/notes.txt").exists());

    guest.stop().expect("stopped");
    assert!(
        !dirs.base.join("run/agent.sock").exists(),
        "the socket outlived the sandbox"
    );

    // Started again: the files are there, the processes are not.
    let guest = ProcessGuest::start(&config).expect("start again");
    guest.wait_ready(TIMEOUT).expect("the agent answers again");
    assert_eq!(
        sh(
            &guest,
            "cat /root/notes.txt /tmp/made; pgrep -c sleep || true"
        ),
        "kept\nmade\n0\n"
    );
    guest.stop().expect("stopped again");
}

/// What a workload gets from a user namespace of its own, as `<unshare -U
/// exit> <mount-in-it exit> <Seccomp line>`. The sandbox's root holds no
/// capabilities, so a new user namespace, which needs none, is the way to
/// mounts: `unshare -m` makes the new mount namespace's root private with
/// `mount` before anything is executed, while the capabilities it gave are
/// still held. Without `-r`: writing the new namespace's uid map is refused
/// with or without the filter, and so is `--mount-proc` over the sandbox's
/// masked `/proc`.
fn try_denied_calls(guest: &ProcessGuest) -> String {
    sh(
        guest,
        "unshare -U true 2>/dev/null; u=$?; \
         unshare -Um true 2>/dev/null; m=$?; \
         echo \"$u $m $(grep '^Seccomp:' /proc/self/status | tr -d '\\t')\"",
    )
}

#[test]
fn the_kernel_refuses_mounts_and_new_namespaces_unless_the_deny_list_is_cleared() {
    let Some(agent) = agent_binary() else {
        return;
    };
    if !Path::new("/usr/bin/unshare").exists() || !Path::new("/usr/bin/mount").exists() {
        eprintln!("skipping: no /usr/bin/unshare or /usr/bin/mount to borrow");
        return;
    }
    let dirs = Dirs::new("denied");

    // By default: refused by the filter, which every process inside has.
    let guest = ProcessGuest::start(&dirs.config(&agent)).expect("start");
    guest.wait_ready(TIMEOUT).expect("the agent answers");
    let seen = try_denied_calls(&guest);
    let fields: Vec<&str> = seen.split_whitespace().collect();
    assert_eq!(fields.len(), 3, "{seen}");
    assert_ne!(fields[0], "0", "unshare succeeded: {seen}");
    assert_ne!(
        fields[1], "0",
        "a mount in a new namespace succeeded: {seen}"
    );
    assert_eq!(fields[2], "Seccomp:2", "{seen}");
    // The workload still runs and writes as before.
    assert_eq!(sh(&guest, "echo ok > /tmp/ok && cat /tmp/ok"), "ok\n");
    guest.stop().expect("stopped");

    // With the list cleared, the same root of its user namespace may: the
    // refusal above was the filter's, not the namespace's.
    let mut config = dirs.config(&agent);
    config.denied_syscalls.clear();
    let guest = ProcessGuest::start(&config).expect("start without a deny list");
    guest.wait_ready(TIMEOUT).expect("the agent answers");
    let seen = try_denied_calls(&guest);
    assert!(seen.starts_with("0 0 "), "{seen}");
    guest.stop().expect("stopped");
}

#[test]
fn every_default_denied_call_is_one_the_sandbox_can_deny() {
    let known = hv2_sandbox::trappable_syscalls();
    for name in hv2_agent::process_guest::DENIED_SYSCALLS {
        assert!(known.contains(name), "{name} cannot be denied on this host");
    }
}

#[test]
fn an_agent_that_cannot_start_is_reported_with_what_it_printed() {
    let Some(_) = agent_binary() else {
        return;
    };
    let dirs = Dirs::new("broken");
    // /bin/false for an agent: it runs, prints nothing and ends at once.
    let config = dirs.config(Path::new("/bin/false"));
    let guest = ProcessGuest::start(&config).expect("start");
    let err = guest
        .wait_ready(TIMEOUT)
        .expect_err("an agent that ended is not ready");
    assert!(err.to_string().contains("ended"), "{err}");
}
