//! End-to-end tests for `hv2-sandboxd --backend process`: E2B and Daytona
//! 0.x/2.x APIs driving real sandboxes in Linux namespaces and overlayfs, with
//! no VM, no KVM, no kernel, no initrd and no root.
//!
//! Needs `hv2-guest-agentd`: `HV2_GUEST_AGENTD` names it (CI builds it first).
//! Without it, or on a host that cannot enforce the namespaces, this prints
//! `skipping:` and passes, so CI's containment job fails on that line.
#![cfg(target_os = "linux")]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hv2_sandbox::{Control, ProcessSandbox, Sandbox};
use serde_json::{json, Value};

struct Scratch {
    base: PathBuf,
    image: PathBuf,
    process_dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("hv2-sd-proc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let image = base.join("image");
        let process_dir = base.join("process");
        std::fs::create_dir_all(image.join("etc")).expect("image/etc");
        std::fs::create_dir_all(image.join("root")).expect("image/root");
        std::fs::create_dir_all(image.join("tmp")).expect("image/tmp");
        std::fs::create_dir_all(&process_dir).expect("process_dir");
        for (link, target) in [
            ("bin", "usr/bin"),
            ("sbin", "usr/sbin"),
            ("lib", "usr/lib"),
            ("lib64", "usr/lib64"),
        ] {
            std::os::unix::fs::symlink(target, image.join(link)).expect("symlink");
        }
        std::fs::write(image.join("etc/hostname"), "image\n").expect("hostname");
        Self {
            base,
            image,
            process_dir,
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .status();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

struct Daemon {
    child: Child,
    base_url: String,
    log_path: PathBuf,
}

impl Daemon {
    async fn start(scratch: &Scratch, agent: &Path) -> Self {
        Self::start_with(scratch, agent, &[]).await
    }

    async fn start_with(scratch: &Scratch, agent: &Path, extra: &[&str]) -> Self {
        let api_port = free_port();
        let proxy_port = free_port();
        let log_path = scratch.base.join("daemon.log");
        let log_file = std::fs::File::create(&log_path).expect("log file");
        let log_err = log_file.try_clone().expect("clone log file");

        let child = Command::new(env!("CARGO_BIN_EXE_hv2-sandboxd"))
            .env_remove("HV2_KERNEL")
            .env_remove("HV2_INITRD")
            .env_remove("HV2_CLUSTER_TOKEN")
            .args([
                "--backend",
                "process",
                "--rootfs",
                scratch.image.to_str().expect("utf-8 image path"),
                "--guest-agent",
                agent.to_str().expect("utf-8 agent path"),
                "--process-dir",
                scratch
                    .process_dir
                    .to_str()
                    .expect("utf-8 process_dir path"),
                "--process-bind",
                "/usr:/usr",
                "--port",
                &api_port.to_string(),
                "--proxy-port",
                &proxy_port.to_string(),
            ])
            .args(extra)
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .expect("spawn hv2-sandboxd");

        let base_url = format!("http://127.0.0.1:{api_port}");
        let mut daemon = Self {
            child,
            base_url,
            log_path,
        };
        daemon.wait_ready().await;
        daemon
    }

    async fn wait_ready(&mut self) {
        let client = hv2_tls::http_client_new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                let log = std::fs::read_to_string(&self.log_path).unwrap_or_default();
                panic!("hv2-sandboxd exited early ({status}):\n{log}");
            }
            if let Ok(resp) = client
                .get(format!("{}/sandboxes", self.base_url))
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return;
                }
            }
            if Instant::now() >= deadline {
                let log = std::fs::read_to_string(&self.log_path).unwrap_or_default();
                panic!("hv2-sandboxd did not become ready:\n{log}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local_addr")
        .port()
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

/// `cmd` through the node's `/exec`, as `(exit code, stdout)`; `None` when
/// the sandbox is not running to answer.
async fn exec(
    client: &reqwest::Client,
    daemon: &Daemon,
    id: &str,
    cmd: &str,
) -> Option<(i64, String)> {
    let resp = client
        .post(format!("{}/sandboxes/{id}/exec", daemon.base_url))
        .json(&json!({ "cmd": cmd }))
        .send()
        .await
        .expect("exec");
    if !resp.status().is_success() {
        return None;
    }
    let out: Value = resp.json().await.expect("exec json");
    Some((
        out["exit_code"].as_i64().unwrap_or(-1),
        out["stdout"].as_str().unwrap_or_default().to_string(),
    ))
}

async fn state_of(client: &reqwest::Client, daemon: &Daemon, id: &str) -> String {
    let detail: Value = client
        .get(format!("{}/sandboxes/{id}", daemon.base_url))
        .send()
        .await
        .expect("detail")
        .json()
        .await
        .expect("detail json");
    detail["state"].as_str().unwrap_or_default().to_string()
}

/// Whether `systemd-run` can make this user a delegated scope, as the
/// daemon will try to.
fn can_make_a_scope() -> bool {
    use std::os::unix::fs::MetadataExt;
    let root = std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0);
    let mut cmd = Command::new("systemd-run");
    if !root {
        cmd.arg("--user");
    }
    cmd.args([
        "--scope",
        "--quiet",
        "--collect",
        "-p",
        "Delegate=yes",
        "--",
        "true",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .is_ok_and(|s| s.success())
}

/// The cgroup v2 path a process is in.
fn cgroup_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .expect("cgroup")
        .trim()
        .trim_start_matches("0::")
        .to_string()
}

/// A sandbox's own `memory.max` and `cpu.max`, from inside it.
async fn limits_inside(client: &reqwest::Client, daemon: &Daemon) -> (String, String) {
    let created: Value = client
        .post(format!("{}/sandboxes", daemon.base_url))
        .json(&json!({ "templateID": "base", "timeout": 120 }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["sandboxID"]
        .as_str()
        .expect("sandboxID")
        .to_string();
    let (_, out) = exec(
        client,
        daemon,
        &id,
        "cat /sys/fs/cgroup/memory.max 2>&1; cat /sys/fs/cgroup/cpu.max 2>&1",
    )
    .await
    .expect("running");
    let del = client
        .delete(format!("{}/sandboxes/{id}", daemon.base_url))
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), 204);
    let mut lines = out.lines().map(str::to_string);
    (
        lines.next().unwrap_or_default(),
        lines.next().unwrap_or_default(),
    )
}

/// A daemon with no delegated cgroup moves itself into a systemd scope that
/// is one, and each sandbox gets a memory and CPU cap; with
/// `--process-scope off` it stays put and caps nothing. Where neither a
/// delegated cgroup nor a systemd manager is available this skips, and CI
/// runs it once in each arrangement.
#[tokio::test]
async fn a_daemon_without_a_delegated_cgroup_moves_into_a_scope_and_caps_sandboxes() {
    let Some(agent) = agent_binary() else {
        return;
    };
    let delegated = ProcessSandbox::new().controls().enforces(Control::Memory);
    if !delegated && !can_make_a_scope() {
        eprintln!("skipping: no delegated cgroup, and systemd-run cannot make one");
        return;
    }
    let client = hv2_tls::http_client_new();
    let ours = cgroup_of(std::process::id());

    let scratch = Scratch::new("scope");
    let daemon = Daemon::start(&scratch, &agent).await;
    let theirs = cgroup_of(daemon.child.id());
    if delegated {
        assert_eq!(theirs, ours, "moved though already delegated");
    } else {
        assert!(
            theirs != ours && theirs.ends_with(".scope"),
            "not in a scope of its own: {theirs} (ours {ours})"
        );
        let log = std::fs::read_to_string(&daemon.log_path).unwrap_or_default();
        assert!(log.contains("in a delegated systemd scope"), "{log}");
    }
    let (memory, cpu) = limits_inside(&client, &daemon).await;
    assert!(
        memory.parse::<u64>().is_ok_and(|m| m > 0),
        "memory.max inside is {memory:?}"
    );
    assert!(
        cpu.split(' ')
            .next()
            .is_some_and(|q| q.parse::<u64>().is_ok()),
        "cpu.max inside is {cpu:?}"
    );
    drop(daemon);

    if !delegated {
        // Asked not to: no scope, and nothing capped.
        let scratch = Scratch::new("noscope");
        let daemon = Daemon::start_with(&scratch, &agent, &["--process-scope", "off"]).await;
        assert_eq!(cgroup_of(daemon.child.id()), ours);
        let (memory, _) = limits_inside(&client, &daemon).await;
        assert!(
            memory.parse::<u64>().is_err(),
            "capped without a delegated cgroup: memory.max {memory:?}"
        );
    }
}

/// A process sandbox over its memory loses the process holding the most
/// and lives on: killed by the kernel in a delegated cgroup, or, with none
/// (`--process-scope off` on a host that delegates nothing), by the node's
/// measured watch. CI runs it both ways.
#[tokio::test]
async fn a_process_sandbox_over_its_memory_loses_its_largest_process_and_lives_on() {
    let Some(agent) = agent_binary() else {
        return;
    };
    assert!(
        Path::new("/usr/bin/python3").exists(),
        "/usr/bin/python3 is needed to allocate memory in the sandbox"
    );
    let kernel = ProcessSandbox::new().controls().enforces(Control::Memory);
    let scratch = Scratch::new("memory");
    let daemon = Daemon::start_with(&scratch, &agent, &["--process-scope", "off"]).await;
    let client = hv2_tls::http_client_new();
    let created: Value = client
        .post(format!("{}/sandboxes", daemon.base_url))
        .json(&json!({ "templateID": "base", "timeout": 120, "memoryMB": 256 }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("create failed: {created}"))
        .to_string();
    let log = || std::fs::read_to_string(&daemon.log_path).unwrap_or_default();
    assert_eq!(
        log().contains("memory is measured every"),
        !kernel,
        "the watch runs exactly where the kernel caps nothing:\n{}",
        log()
    );

    let python = |mib: u32, word: &str| {
        format!(
            "/usr/bin/python3 -c \"import time; b = b'x' * ({mib} << 20); time.sleep(3); \
             print('{word}')\""
        )
    };
    // Under its size: left alone.
    let (code, out) = exec(&client, &daemon, &id, &python(64, "small"))
        .await
        .expect("running");
    assert_eq!((code, out.as_str()), (0, "small\n"));
    // Over it: killed, and the sandbox runs on.
    let (code, out) = exec(&client, &daemon, &id, &python(1024, "big"))
        .await
        .expect("running");
    assert!(code != 0 && !out.contains("big"), "survived: {code} {out}");
    let (_, out) = exec(&client, &daemon, &id, "echo alive")
        .await
        .expect("still running");
    assert_eq!(out, "alive\n");
    if !kernel {
        assert!(log().contains("killed its largest process"), "{}", log());
    }

    let del = client
        .delete(format!("{}/sandboxes/{id}", daemon.base_url))
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), 204);
}

/// A process sandbox has the users `/etc/subuid` gives the daemon's beyond
/// root: root inside gives one a home, that user writes in it, and deleting
/// the sandbox removes what it wrote (which the daemon's own uid could not).
/// Where no range is given, or with `HV2_EXPECT_IDS` unset and none found,
/// a sandbox has root alone and says so; CI sets `HV2_EXPECT_IDS=1` for the
/// unprivileged run, so it cannot pass by finding none.
#[tokio::test]
async fn a_process_sandbox_has_other_users_and_deleting_it_removes_their_files() {
    let Some(agent) = agent_binary() else {
        return;
    };
    let scratch = Scratch::new("ids");
    let daemon = Daemon::start(&scratch, &agent).await;
    let log = || std::fs::read_to_string(&daemon.log_path).unwrap_or_default();
    let ranged = log().contains("users beyond root");
    if std::env::var_os("HV2_EXPECT_IDS").is_some() {
        assert!(ranged, "no users beyond root:\n{}", log());
    }
    assert!(
        ranged || log().contains("a sandbox has one user"),
        "{}",
        log()
    );

    let client = hv2_tls::http_client_new();
    let created: Value = client
        .post(format!("{}/sandboxes", daemon.base_url))
        .json(&json!({ "templateID": "base", "timeout": 120 }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("create failed: {created}\n{}", log()))
        .to_string();
    let (code, out) = exec(
        &client,
        &daemon,
        &id,
        "mkdir -p /srv/u1000 && chown 1000:1000 /srv/u1000 && chmod 700 /srv/u1000 && \
         setpriv --reuid=1000 --regid=1000 --clear-groups sh -c 'id -u > /srv/u1000/who' && \
         cat /srv/u1000/who",
    )
    .await
    .expect("running");
    if ranged {
        assert_eq!((code, out.as_str()), (0, "1000\n"), "{}", log());
    } else {
        // Root alone: uid 1000 is not mapped, and root has no capabilities.
        assert_ne!(code, 0, "{out}");
    }

    let del = client
        .delete(format!("{}/sandboxes/{id}", daemon.base_url))
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), 204);
    let dir = scratch.process_dir.join("sandboxes").join(&id);
    for _ in 0..50 {
        if !dir.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !dir.exists(),
        "{} was left behind:\n{}",
        dir.display(),
        log()
    );
}

/// A one-core process sandbox running two busy loops for three seconds gets
/// one core's worth of time: held by the kernel in a delegated cgroup, or,
/// with none (`--process-scope off`), by the node's measured watch pausing
/// its processes. The shell's `times` reports what the loops it reaped used.
#[tokio::test]
async fn a_process_sandbox_gets_its_cores_and_no_more() {
    let Some(agent) = agent_binary() else {
        return;
    };
    let kernel = ProcessSandbox::new().controls().enforces(Control::CpuRate);
    let scratch = Scratch::new("cpu");
    let daemon = Daemon::start_with(&scratch, &agent, &["--process-scope", "off"]).await;
    let log = || std::fs::read_to_string(&daemon.log_path).unwrap_or_default();
    assert_eq!(
        log().contains("CPU time is measured every"),
        !kernel,
        "the watch runs exactly where the kernel caps nothing:\n{}",
        log()
    );
    let client = hv2_tls::http_client_new();
    let created: Value = client
        .post(format!("{}/sandboxes", daemon.base_url))
        .json(&json!({ "templateID": "base", "timeout": 120, "cpuCount": 1 }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("create failed: {created}\n{}", log()))
        .to_string();

    let spin = "timeout 3 sh -c 'while :; do :; done'";
    let (code, out) = exec(
        &client,
        &daemon,
        &id,
        &format!("{spin} & {spin} & wait; times"),
    )
    .await
    .expect("running");
    assert_eq!(code, 0, "{out}");
    // `times`: the shell's user and system time, then its children's.
    let seconds = |field: &str| -> f64 {
        let (minutes, rest) = field.split_once('m').expect("NmS.SSs");
        minutes.parse::<f64>().expect("minutes") * 60.0
            + rest.trim_end_matches('s').parse::<f64>().expect("seconds")
    };
    let children: f64 = out
        .lines()
        .nth(1)
        .unwrap_or_else(|| panic!("no times: {out}"))
        .split_whitespace()
        .map(seconds)
        .sum();
    eprintln!("two loops for three seconds on one core: {children:.2} s of CPU");
    assert!(children > 1.0, "the loops hardly ran: {out}");
    assert!(
        children < 3.9,
        "{children:.2} s of CPU on one core in three seconds"
    );
    if !kernel {
        assert!(log().contains("its processes are paused"), "{}", log());
    }

    let del = client
        .delete(format!("{}/sandboxes/{id}", daemon.base_url))
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), 204);
}

/// A process sandbox held to `--process-disk-mb 8`, the best way the host
/// has: as root, an ext4 image of its own; otherwise `hv2-quotafs`, where
/// FUSE mounts in a user namespace (CI sets `HV2_EXPECT_QUOTAFS` where it
/// must); otherwise measured. Held by a file system, its writes stop at the
/// cap with ENOSPC and it keeps running. Measured, no file grows past the
/// cap, and the sandbox is paused once its files together are over it. CI
/// runs this as root and not.
#[tokio::test]
async fn a_process_sandbox_is_held_to_its_disk_cap() {
    held_to_its_disk_cap(true).await;
}

/// The same with `--process-disk-fuse off`: measured, unless root.
#[tokio::test]
async fn a_process_sandbox_is_held_to_its_disk_cap_without_fuse() {
    held_to_its_disk_cap(false).await;
}

async fn held_to_its_disk_cap(fuse: bool) {
    let Some(agent) = agent_binary() else {
        return;
    };
    let scratch = Scratch::new(if fuse { "disk" } else { "disk-measured" });
    let mut args = vec!["--process-disk-mb", "8"];
    if !fuse {
        args.extend(["--process-disk-fuse", "off"]);
    }
    let daemon = Daemon::start_with(&scratch, &agent, &args).await;
    let client = hv2_tls::http_client_new();
    let created: Value = client
        .post(format!("{}/sandboxes", daemon.base_url))
        .json(&json!({ "templateID": "base", "timeout": 120 }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["sandboxID"]
        .as_str()
        .unwrap_or_else(|| {
            panic!(
                "create failed: {created}\n{}",
                std::fs::read_to_string(&daemon.log_path).unwrap_or_default()
            )
        })
        .to_string();

    let log = std::fs::read_to_string(&daemon.log_path).unwrap_or_default();
    let root = std::fs::metadata("/proc/self").is_ok_and(|m| {
        use std::os::unix::fs::MetadataExt;
        m.uid() == 0
    });
    let image = log.contains("writes to an ext4 image");
    let quotafs = log.contains("writes through a file system");
    assert_eq!(
        image, root,
        "each sandbox has an image of its own exactly when the daemon is root:\n{log}"
    );
    assert!(
        fuse || !quotafs,
        "a capped file system with --process-disk-fuse off:\n{log}"
    );
    if fuse && !root && !quotafs {
        assert!(
            std::env::var_os("HV2_EXPECT_QUOTAFS").is_none(),
            "no capped file system where one was expected:\n{log}"
        );
        eprintln!("note: FUSE cannot be mounted in a user namespace here; measured instead");
    }
    if image || quotafs {
        // Past the cap: the write fails as on a full disk, short of 8 MiB
        // (the file system's own records come out of it), and nothing is
        // paused.
        let (code, out) = exec(
            &client,
            &daemon,
            &id,
            "dd if=/dev/zero of=/root/big bs=1M count=12 2>&1; echo \"exit $?\"; \
             stat -c %s /root/big",
        )
        .await
        .expect("running");
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("No space left on device"), "{out}");
        assert!(!out.contains("exit 0"), "{out}");
        let size: u64 = out
            .lines()
            .last()
            .and_then(|l| l.trim().parse().ok())
            .unwrap_or_else(|| panic!("no size: {out}"));
        assert!(
            size > 4 << 20 && size <= 8 << 20,
            "{size} bytes written under an 8 MiB cap"
        );
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(state_of(&client, &daemon, &id).await, "running");
        // Freed, the space is there again.
        let (_, out) = exec(
            &client,
            &daemon,
            &id,
            "rm /root/big && dd if=/dev/zero of=/root/f bs=1M count=4 2>/dev/null && echo ok",
        )
        .await
        .expect("running");
        assert_eq!(out, "ok\n");
        // A pause and a resume keep the disk and what is on it.
        let pause = client
            .post(format!("{}/sandboxes/{id}/pause", daemon.base_url))
            .send()
            .await
            .expect("pause");
        assert!(pause.status().is_success(), "pause: {}", pause.status());
        let connect = client
            .post(format!("{}/sandboxes/{id}/connect", daemon.base_url))
            .json(&json!({ "timeout": 120 }))
            .send()
            .await
            .expect("connect");
        assert_eq!(connect.status(), 201);
        let (_, out) = exec(&client, &daemon, &id, "stat -c %s /root/f")
            .await
            .expect("running");
        assert_eq!(out.trim(), (4u64 << 20).to_string());
        let del = client
            .delete(format!("{}/sandboxes/{id}", daemon.base_url))
            .send()
            .await
            .expect("delete");
        assert_eq!(del.status(), 204);
        // Its disk is unmounted and gone with it (the capped file system
        // was only ever mounted in the sandbox's own mount namespace).
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        assert!(!mounts.contains(&id), "still mounted:\n{mounts}");
        return;
    }

    // One file stops at the cap: the write past it fails, and the writer
    // lives to say so. Removed in the same exec: at the cap, with its
    // directories, the sandbox is already over it.
    let (code, out) = exec(
        &client,
        &daemon,
        &id,
        "dd if=/dev/zero of=/root/big bs=1M count=12 2>/dev/null; echo $?; stat -c %s /root/big; \
         rm /root/big",
    )
    .await
    .expect("running");
    assert_eq!(code, 0, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert_ne!(lines[0], "0", "dd wrote 12 MiB under an 8 MiB cap: {out}");
    assert_eq!(lines[1], (8u64 * 1024 * 1024).to_string(), "{out}");

    // Several files under it each, over it together: the next sweep pauses
    // the sandbox.
    let (code, out) = exec(
        &client,
        &daemon,
        &id,
        "for i in 1 2 3; do dd if=/dev/zero of=/root/f$i bs=1M count=4 \
         2>/dev/null || exit 1; done; echo written",
    )
    .await
    .expect("running");
    assert_eq!((code, out.as_str()), (0, "written\n"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while state_of(&client, &daemon, &id).await != "paused" {
        assert!(
            Instant::now() < deadline,
            "not paused over its cap:\n{}",
            std::fs::read_to_string(&daemon.log_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        std::fs::read_to_string(&daemon.log_path)
            .unwrap_or_default()
            .contains("over its cap"),
        "the pause was not for the cap"
    );

    // Resumed, its owner deletes files, and it stays running. A sweep that
    // lands between the resume and the delete pauses it again: resume again.
    let mut deleted = false;
    for _ in 0..3 {
        let connect = client
            .post(format!("{}/sandboxes/{id}/connect", daemon.base_url))
            .json(&json!({ "timeout": 120 }))
            .send()
            .await
            .expect("connect");
        assert_eq!(connect.status(), 201);
        if let Some((0, _)) = exec(&client, &daemon, &id, "rm /root/f1 /root/f2").await {
            deleted = true;
            break;
        }
    }
    assert!(deleted, "never got to delete the files");
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(state_of(&client, &daemon, &id).await, "running");
    let (_, out) = exec(&client, &daemon, &id, "ls /root")
        .await
        .expect("running");
    assert_eq!(out, "f3\n");

    let del = client
        .delete(format!("{}/sandboxes/{id}", daemon.base_url))
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), 204);
}

#[tokio::test]
async fn e2b_and_envd_drive_process_sandboxes_across_pause_and_resume() {
    let Some(agent) = agent_binary() else {
        return;
    };
    let scratch = Scratch::new("e2b");
    let daemon = Daemon::start(&scratch, &agent).await;
    let client = hv2_tls::http_client_new();

    // Create a sandbox through E2B's POST /sandboxes with envVars.
    let resp = client
        .post(format!("{}/sandboxes", daemon.base_url))
        .json(&json!({
            "templateID": "base",
            "timeout": 120,
            "envVars": { "HELLO": "from-e2b" },
        }))
        .send()
        .await
        .expect("create");
    assert_eq!(resp.status(), 201, "create failed");
    let created: Value = resp.json().await.expect("create json");
    let id = created["sandboxID"].as_str().expect("sandboxID");
    let process_port = created["processPort"].as_u64().expect("processPort");
    let token = created["envdAccessToken"]
        .as_str()
        .expect("envdAccessToken");

    // Verify isolation and envVars via /sandboxes/{id}/exec.
    let exec: Value = client
        .post(format!("{}/sandboxes/{id}/exec", daemon.base_url))
        .json(&json!({
            "cmd": "cat /proc/1/comm; id -u; cat /etc/hostname; \
                    ls /sys/class/net 2>/dev/null | tr '\\n' ' '; echo; \
                    test -e /home || echo no-host-home; echo \"$HELLO\""
        }))
        .send()
        .await
        .expect("exec")
        .json()
        .await
        .expect("exec json");
    assert_eq!(exec["exit_code"], 0, "{exec}");
    assert_eq!(
        exec["stdout"],
        "agentd\n0\nimage\nlo \nno-host-home\nfrom-e2b\n"
    );

    // Exercise the per-sandbox envd listener directly (/files upload & read).
    let put = client
        .post(format!(
            "http://127.0.0.1:{process_port}/files?path=/root/envd.txt"
        ))
        .header("X-Access-Token", token)
        .header("Content-Type", "application/octet-stream")
        .body("via-envd\n")
        .send()
        .await
        .expect("envd upload");
    assert!(put.status().is_success(), "envd upload: {}", put.status());
    let got = client
        .get(format!(
            "http://127.0.0.1:{process_port}/files?path=/root/envd.txt"
        ))
        .header("X-Access-Token", token)
        .send()
        .await
        .expect("envd read")
        .text()
        .await
        .expect("envd text");
    assert_eq!(got, "via-envd\n");

    // Write a file and spawn a background sleep; image remains untouched.
    let exec: Value = client
        .post(format!("{}/sandboxes/{id}/exec", daemon.base_url))
        .json(&json!({
            // The backgrounded sleep may not have started when pgrep looks:
            // look until it has (without a sleep of our own to count).
            "cmd": "echo kept > /root/kept.txt && (sleep 300 >/dev/null 2>&1 &) && \
                    for _ in $(seq 500); do pgrep -x sleep >/dev/null && break; done; \
                    pgrep -c sleep"
        }))
        .send()
        .await
        .expect("exec write")
        .json()
        .await
        .expect("exec write json");
    assert_eq!(exec["exit_code"], 0, "{exec}");
    assert_eq!(exec["stdout"].as_str().unwrap().trim(), "1");
    assert!(!scratch.image.join("root/kept.txt").exists());
    assert_eq!(
        std::fs::read_to_string(
            scratch
                .process_dir
                .join(format!("sandboxes/{id}/changes/root/kept.txt"))
        )
        .unwrap(),
        "kept\n"
    );

    // VM-only fork is honestly refused.
    let fork = client
        .post(format!("{}/sandboxes/{id}/fork", daemon.base_url))
        .json(&json!({}))
        .send()
        .await
        .expect("fork");
    assert_eq!(fork.status(), 501);

    // Pause ends processes and keeps files; connect brings it back over the same changes.
    let pause = client
        .post(format!("{}/sandboxes/{id}/pause", daemon.base_url))
        .send()
        .await
        .expect("pause");
    assert_eq!(pause.status(), 204);

    let connect = client
        .post(format!("{}/sandboxes/{id}/connect", daemon.base_url))
        .json(&json!({ "timeout": 120 }))
        .send()
        .await
        .expect("connect");
    assert_eq!(connect.status(), 201);

    let after: Value = client
        .post(format!("{}/sandboxes/{id}/exec", daemon.base_url))
        .json(&json!({
            "cmd": "cat /root/kept.txt /root/envd.txt; echo \"$HELLO\"; pgrep -c sleep || true"
        }))
        .send()
        .await
        .expect("exec after resume")
        .json()
        .await
        .expect("exec after resume json");
    assert_eq!(after["exit_code"], 0, "{after}");
    assert_eq!(after["stdout"], "kept\nvia-envd\nfrom-e2b\n0\n");

    // Delete stops the sandbox and cleans up its per-sandbox directory.
    let del = client
        .delete(format!("{}/sandboxes/{id}", daemon.base_url))
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), 204);
    assert!(!scratch.process_dir.join(format!("sandboxes/{id}")).exists());
}

#[tokio::test]
async fn daytona_v0_and_v2_drive_process_sandboxes_with_persistent_sessions() {
    let Some(agent) = agent_binary() else {
        return;
    };
    let scratch = Scratch::new("daytona");
    let daemon = Daemon::start(&scratch, &agent).await;
    let client = hv2_tls::http_client_new();

    // --- Daytona 0.x ---
    let dto: Value = client
        .post(format!("{}/api/sandbox", daemon.base_url))
        .json(&json!({
            "snapshot": "base",
            "labels": { "suite": "proc-v0" },
            "env": { "GREETING": "hi-daytona" },
            "autoStopInterval": 0,
        }))
        .send()
        .await
        .expect("v0 create")
        .json()
        .await
        .expect("v0 create json");
    assert_eq!(dto["state"], "started", "{dto}");
    let id = dto["id"].as_str().expect("id");
    let tb = format!("{}/api/toolbox/{id}", daemon.base_url);

    // process/execute
    let exec: Value = client
        .post(format!("{tb}/process/execute"))
        .json(&json!({
            "command": "pwd; echo \"$A $GREETING\"",
            "cwd": "/tmp",
            "envs": { "A": "ok" },
        }))
        .send()
        .await
        .expect("execute")
        .json()
        .await
        .expect("execute json");
    assert_eq!(exec["exitCode"], 0, "{exec}");
    assert_eq!(exec["result"], "/tmp\nok hi-daytona\n");

    // Persistent shell session
    let created_sess = client
        .post(format!("{tb}/process/session"))
        .json(&json!({ "sessionId": "s1" }))
        .send()
        .await
        .expect("create session");
    assert_eq!(created_sess.status(), 201);

    let r1: Value = client
        .post(format!("{tb}/process/session/s1/exec"))
        .json(&json!({ "command": "mkdir -p /tmp/work && cd /tmp/work && export FOO=bar" }))
        .send()
        .await
        .expect("session exec 1")
        .json()
        .await
        .expect("session exec 1 json");
    assert_eq!(r1["exitCode"], 0, "{r1}");

    // Stop -> toolbox refuses with 409 -> Start -> session state survives!
    let stopped: Value = client
        .post(format!("{}/api/sandbox/{id}/stop", daemon.base_url))
        .send()
        .await
        .expect("v0 stop")
        .json()
        .await
        .expect("v0 stop json");
    assert_eq!(stopped["state"], "stopped", "{stopped}");

    let refused = client
        .post(format!("{tb}/process/execute"))
        .json(&json!({ "command": "true" }))
        .send()
        .await
        .expect("exec while stopped");
    assert_eq!(refused.status(), 409);

    let started: Value = client
        .post(format!("{}/api/sandbox/{id}/start", daemon.base_url))
        .send()
        .await
        .expect("v0 start")
        .json()
        .await
        .expect("v0 start json");
    assert_eq!(started["state"], "started", "{started}");

    let r2: Value = client
        .post(format!("{tb}/process/session/s1/exec"))
        .json(&json!({ "command": "pwd; echo \"$FOO\"" }))
        .send()
        .await
        .expect("session exec 2")
        .json()
        .await
        .expect("session exec 2 json");
    assert_eq!(r2["exitCode"], 0, "{r2}");
    assert_eq!(r2["stdout"], "/tmp/work\nbar\n");

    let deleted: Value = client
        .delete(format!("{}/api/sandbox/{id}", daemon.base_url))
        .send()
        .await
        .expect("v0 delete")
        .json()
        .await
        .expect("v0 delete json");
    assert_eq!(deleted["state"], "destroyed", "{deleted}");

    // --- Daytona 2.x ---
    let v2: Value = client
        .post(format!("{}/api/v2/sandboxes", daemon.base_url))
        .json(&json!({
            "image": "base",
            "name": "proc-v2-box",
            "labels": { "suite": "proc-v2" },
        }))
        .send()
        .await
        .expect("v2 create")
        .json()
        .await
        .expect("v2 create json");
    assert_eq!(v2["status"], "running", "{v2}");
    let v2_id = v2["id"].as_str().expect("v2 id");

    let proc_res: Value = client
        .post(format!(
            "{}/api/v2/toolbox/{v2_id}/processes?waitMs=30000&logs=text",
            daemon.base_url
        ))
        .json(&json!({
            "kind": "exec",
            "shellCommand": "echo hello-v2; exit 7",
        }))
        .send()
        .await
        .expect("v2 exec")
        .json()
        .await
        .expect("v2 exec json");
    assert_eq!(proc_res["state"], "terminal", "{proc_res}");
    assert_eq!(proc_res["exitCode"], 7, "{proc_res}");

    let v2_del: Value = client
        .delete(format!("{}/api/v2/sandboxes/{v2_id}", daemon.base_url))
        .send()
        .await
        .expect("v2 delete")
        .json()
        .await
        .expect("v2 delete json");
    assert_eq!(v2_del["status"], "deleted", "{v2_del}");
}
