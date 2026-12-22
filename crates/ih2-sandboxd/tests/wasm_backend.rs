//! End-to-end tests for `ih2-sandboxd --backend wasm`: the E2B API and envd
//! driving sandboxes that are wasm machines (unkernel's Linux compiled to
//! WebAssembly, run by IronUnkernel's `iu`), with no VM, no KVM, no root and
//! no namespaces.
//!
//! The sandbox test needs three files, named by the environment: `IH2_IU`
//! (IronUnkernel's `iu`), `IH2_WASM_KERNEL` (`unkernel.wasm`) and
//! `IH2_WASM_AGENTD` (`ih2-guest-agentd` built for aarch64 Linux). Without
//! them it prints `skipping:` and passes. The startup refusals need nothing.
#![cfg(target_os = "linux")]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Scratch {
    base: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("ih2-sd-wasm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("scratch");
        Self { base }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local_addr")
        .port()
}

fn daemon(
    scratch: &Scratch,
    iu: &Path,
    kernel: &Path,
    agent: &Path,
    extra: &[&str],
) -> (Child, u16, PathBuf) {
    let api_port = free_port();
    let log_path = scratch.base.join("daemon.log");
    let log_file = std::fs::File::create(&log_path).expect("log file");
    let log_err = log_file.try_clone().expect("clone log file");
    let child = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"))
        .env_remove("IH2_KERNEL")
        .env_remove("IH2_INITRD")
        .env_remove("IH2_CLUSTER_TOKEN")
        .env_remove("IH2_IU")
        .env_remove("IH2_WASM_KERNEL")
        .env_remove("IH2_WASM_AGENTD")
        .arg("--backend")
        .arg("wasm")
        .arg("--wasm-iu")
        .arg(iu)
        .arg("--wasm-kernel")
        .arg(kernel)
        .arg("--guest-agent")
        .arg(agent)
        .arg("--process-dir")
        .arg(scratch.base.join("wasm"))
        .args([
            "--port",
            &api_port.to_string(),
            "--proxy-port",
            &free_port().to_string(),
        ])
        .args(extra)
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()
        .expect("spawn ih2-sandboxd");
    (child, api_port, log_path)
}

/// An agent built for the host would fail inside every machine: the node
/// says so at startup instead.
#[test]
fn an_agent_not_built_for_aarch64_is_refused_at_startup() {
    let scratch = Scratch::new("x86-agent");
    let kernel = scratch.base.join("k.wasm");
    std::fs::write(&kernel, b"\0asm\x01\0\0\0").expect("kernel");
    // The test binary itself: an ELF for the host, not for aarch64.
    let host_elf = std::env::current_exe().expect("current_exe");
    let (mut child, _, log_path) =
        daemon(&scratch, Path::new("/bin/true"), &kernel, &host_elf, &[]);
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "the daemon did not refuse");
        std::thread::sleep(Duration::from_millis(50));
    };
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(!status.success(), "{log}");
    assert!(log.contains("not an aarch64 ELF"), "{log}");
}

#[test]
fn a_wasm_node_without_iu_is_refused_with_how_to_name_it() {
    let output = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"))
        .env_remove("IH2_IU")
        .env_remove("IH2_WASM_KERNEL")
        .env_remove("IH2_WASM_AGENTD")
        .args(["--backend", "wasm"])
        .output()
        .expect("run ih2-sandboxd");
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("--wasm-iu"), "{err}");
}

fn files() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let mut found = Vec::new();
    for name in ["IH2_IU", "IH2_WASM_KERNEL", "IH2_WASM_AGENTD"] {
        match std::env::var_os(name).map(PathBuf::from) {
            Some(path) if path.is_file() => found.push(path),
            _ => {
                eprintln!("skipping: {name} does not name a file");
                return None;
            }
        }
    }
    let agent = found.pop()?;
    let kernel = found.pop()?;
    let iu = found.pop()?;
    Some((iu, kernel, agent))
}

#[tokio::test]
async fn e2b_and_envd_drive_a_wasm_machine_that_pauses_resumes_and_forks() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("e2b");
    // With a shared snapshot store: a diskless wasm sandbox pauses into
    // `<store>/paused/<id>.iusnap` (owner-only 0o700) and is claimed on resume.
    let store = scratch.base.join("store");
    let store_arg = store.to_str().expect("utf-8 scratch");
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &["--snapshot-store", store_arg],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            panic!("ih2-sandboxd exited early ({status}):\n{log}");
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let started = Instant::now();
    let resp = client
        .post(format!("{base}/sandboxes"))
        .json(&json!({
            "templateID": "base",
            "timeout": 120,
            "envVars": { "HELLO": "from-e2b" },
        }))
        .send()
        .await
        .expect("create");
    let status = resp.status();
    let created: Value = resp.json().await.unwrap_or_default();
    if status != 201 {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        panic!("create: {status} {created}\n{log}");
    }
    eprintln!("sandbox created in {:.2?}", started.elapsed());
    let id = created["sandboxID"].as_str().expect("sandboxID");
    let process_port = created["processPort"].as_u64().expect("processPort");
    let token = created["envdAccessToken"]
        .as_str()
        .expect("envdAccessToken");

    let exec: Value = client
        .post(format!("{base}/sandboxes/{id}/exec"))
        .json(&json!({ "cmd": "uname -m; echo \"$HELLO\"; echo $((6*7))" }))
        .send()
        .await
        .expect("exec")
        .json()
        .await
        .expect("exec json");
    assert_eq!(exec["exit_code"], 0, "{exec}");
    assert_eq!(exec["stdout"], "aarch64\nfrom-e2b\n42\n", "{exec}");

    // A node without --network gives its machines no network device.
    let nic: Value = client
        .post(format!("{base}/sandboxes/{id}/exec"))
        .json(&json!({ "cmd": "[ -e /sys/class/net/eth0 ] && echo eth0 || echo none" }))
        .send()
        .await
        .expect("exec")
        .json()
        .await
        .expect("exec json");
    assert_eq!(nic["stdout"], "none\n", "{nic}");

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

    // A program that keeps counting, to show the pause kept it.
    let counter: Value = client
        .post(format!("{base}/sandboxes/{id}/exec"))
        .json(&json!({ "cmd": "setsid sh -c 'i=0; while :; do i=$((i+1)); echo $i > /root/count; \
             sleep 0.2; done' </dev/null >/dev/null 2>&1 & echo $! > /root/pid; sleep 1; cat /root/count" }))
        .send()
        .await
        .expect("exec counter")
        .json()
        .await
        .expect("exec json");
    assert_eq!(counter["exit_code"], 0, "{counter}");

    // A pause that would drop the memory is refused: the files are in it.
    let memoryless = client
        .post(format!("{base}/sandboxes/{id}/pause"))
        .json(&json!({ "memory": false }))
        .send()
        .await
        .expect("pause memory=false");
    assert_eq!(memoryless.status(), 400);

    let paused_at = Instant::now();
    let pause = client
        .post(format!("{base}/sandboxes/{id}/pause"))
        .send()
        .await
        .expect("pause");
    if pause.status() != 204 {
        let status = pause.status();
        let body = pause.text().await.unwrap_or_default();
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        panic!("pause: {status} {body}\n{log}");
    }
    eprintln!("paused in {:.2?}", paused_at.elapsed());
    let image = store.join("paused").join(format!("{id}.iusnap"));
    let on_disk = {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&image).expect("the pause wrote a portable memory image");
        let dir = std::fs::metadata(image.parent().expect("parent")).expect("its directory");
        assert_eq!(
            dir.mode() & 0o777,
            0o700,
            "the image is in a directory only the owner can enter"
        );
        let paused_json: Value = serde_json::from_slice(
            &std::fs::read(store.join("paused").join(format!("{id}.json")))
                .expect("portable paused meta"),
        )
        .expect("parse paused meta");
        assert_eq!(paused_json["wasm"].as_bool(), Some(true), "{paused_json}");
        meta.blocks() * 512
    };
    eprintln!("memory image: {} KiB on disk", on_disk / 1024);
    let described: Value = client
        .get(format!("{base}/sandboxes/{id}"))
        .send()
        .await
        .expect("get paused")
        .json()
        .await
        .expect("get json");
    assert_eq!(described["state"], "paused", "{described}");

    // Long enough that a clock left where it was would show. (This kernel
    // reads the host's real time, so it is right even before the agent
    // sets it, as it does for any restored guest.)
    tokio::time::sleep(Duration::from_secs(5)).await;
    let resumed_at = Instant::now();
    let resume = client
        .post(format!("{base}/sandboxes/{id}/resume"))
        .json(&json!({ "timeout": 120 }))
        .send()
        .await
        .expect("resume");
    let status = resume.status();
    let resumed: Value = resume.json().await.unwrap_or_default();
    if status != 201 {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        panic!("resume: {status} {resumed}\n{log}");
    }
    eprintln!("resumed in {:.2?}", resumed_at.elapsed());
    assert!(!image.exists(), "a resumed sandbox's image is removed");

    let after: Value = client
        .post(format!("{base}/sandboxes/{id}/exec"))
        .json(
            &json!({ "cmd": "cat /root/envd.txt; kill -0 $(cat /root/pid) && echo alive; \
             a=$(cat /root/count); sleep 1; b=$(cat /root/count); [ $b -gt $a ] && echo counting; \
             date +%s" }),
        )
        .send()
        .await
        .expect("exec after resume")
        .json()
        .await
        .expect("exec json");
    assert_eq!(after["exit_code"], 0, "{after}");
    let lines: Vec<&str> = after["stdout"].as_str().unwrap_or("").lines().collect();
    assert_eq!(
        lines.get(..3),
        Some(&["via-envd", "alive", "counting"][..]),
        "files and processes came back: {after}"
    );
    let guest_now: u64 = lines.get(3).and_then(|t| t.parse().ok()).expect("date +%s");
    let host_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    assert!(
        guest_now.abs_diff(host_now) <= 3,
        "the resumed guest's clock is now: guest {guest_now}, host {host_now}"
    );

    // envd answers on the resumed sandbox's own port.
    let process_port = resumed["processPort"].as_u64().expect("processPort");
    let got = client
        .get(format!(
            "http://127.0.0.1:{process_port}/files?path=/root/envd.txt"
        ))
        .header("X-Access-Token", token)
        .send()
        .await
        .expect("envd read after resume")
        .text()
        .await
        .expect("envd text");
    assert_eq!(got, "via-envd\n");

    // Forked: the source is saved while it runs on, and each fork starts
    // from that image with its files and processes, and draws randomness
    // of its own. (This kernel takes the host's randomness through WASI
    // `random_get`, so forks differ even without the agent's reseed, which
    // is here for kernels that do not.)
    let forked_at = Instant::now();
    let forks: Value = client
        .post(format!("{base}/sandboxes/{id}/fork"))
        .json(&json!({ "count": 2, "timeout": 60 }))
        .send()
        .await
        .expect("fork")
        .json()
        .await
        .expect("fork json");
    let fork_ids: Vec<String> = forks
        .as_array()
        .map(|all| {
            all.iter()
                .filter_map(|f| f["sandbox"]["sandboxID"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if fork_ids.len() != 2 {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        panic!("fork: {forks}\n{log}");
    }
    eprintln!("forked 2 in {:.2?}", forked_at.elapsed());
    let draw = "cat /root/envd.txt; kill -0 $(cat /root/pid) && echo alive; \
                head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \\n'";
    let mut drawn = Vec::new();
    for sandbox in fork_ids.iter().map(String::as_str).chain([id]) {
        let out: Value = client
            .post(format!("{base}/sandboxes/{sandbox}/exec"))
            .json(&json!({ "cmd": draw }))
            .send()
            .await
            .expect("exec in a fork")
            .json()
            .await
            .expect("exec json");
        let text = out["stdout"].as_str().unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.get(..2),
            Some(&["via-envd", "alive"][..]),
            "{sandbox}: {out}"
        );
        drawn.push(lines.get(2).copied().unwrap_or_default().to_string());
    }
    assert!(
        drawn.iter().all(|d| d.len() == 32)
            && drawn[0] != drawn[1]
            && drawn[0] != drawn[2]
            && drawn[1] != drawn[2],
        "each fork and its source draw their own randomness: {drawn:?}"
    );
    // A fork's writes are its own.
    let wrote: Value = client
        .post(format!("{base}/sandboxes/{}/exec", fork_ids[0]))
        .json(&json!({ "cmd": "echo mine > /root/fork.txt" }))
        .send()
        .await
        .expect("exec")
        .json()
        .await
        .expect("exec json");
    assert_eq!(wrote["exit_code"], 0, "{wrote}");
    let source: Value = client
        .post(format!("{base}/sandboxes/{id}/exec"))
        .json(&json!({ "cmd": "[ -e /root/fork.txt ] && echo shared || echo own" }))
        .send()
        .await
        .expect("exec")
        .json()
        .await
        .expect("exec json");
    assert_eq!(source["stdout"], "own\n", "{source}");
    let leftover: Vec<_> = std::fs::read_dir(scratch.base.join("wasm/sandboxes").join(id))
        .map(|dir| {
            dir.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".iusnap"))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        leftover.is_empty(),
        "the fork image is removed: {leftover:?}"
    );
    for fork in &fork_ids {
        let gone = client
            .delete(format!("{base}/sandboxes/{fork}"))
            .send()
            .await
            .expect("delete fork");
        assert!(gone.status().is_success(), "delete {fork}");
    }

    let deleted = client
        .delete(format!("{base}/sandboxes/{id}"))
        .send()
        .await
        .expect("delete");
    assert!(
        deleted.status().is_success(),
        "delete: {}",
        deleted.status()
    );
    assert!(
        !scratch.base.join("wasm/sandboxes").join(id).exists(),
        "a deleted sandbox's directory is removed"
    );

    let _ = child.kill();
    let _ = child.wait();
}

/// On a `--network` node a wasm machine's `eth0` is its own gateway's, as a
/// VM sandbox's NIC is: the guest configures itself by the gateway's DHCP,
/// and what its policy refuses is refused there and logged. Needs no
/// Internet: everything here is refused before any host socket is opened.
#[tokio::test]
async fn a_wasm_machine_on_a_network_node_is_behind_its_own_gateway() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("net");
    let (mut child, api_port, log_path) = daemon(&scratch, &iu, &kernel, &agent, &["--network"]);
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            panic!("ih2-sandboxd exited early ({status}):\n{log}");
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let resp = client
        .post(format!("{base}/sandboxes"))
        .json(&json!({
            "templateID": "base",
            "timeout": 120,
            "allowInternetAccess": false,
        }))
        .send()
        .await
        .expect("create");
    let status = resp.status();
    let created: Value = resp.json().await.unwrap_or_default();
    if status != 201 {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        panic!("create: {status} {created}\n{log}");
    }
    let id = created["sandboxID"].as_str().expect("sandboxID");
    let exec = |cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd }));
        async move {
            request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json")
        }
    };

    // Configured before the create answered: no waiting for DHCP here.
    let config = exec("ip -4 addr show eth0; ip route; cat /etc/resolv.conf").await;
    let out = config["stdout"].as_str().unwrap_or_default();
    assert!(out.contains("inet 10.0.2.15/24"), "{config}");
    assert!(out.contains("default via 10.0.2.2"), "{config}");
    assert!(out.contains("nameserver 10.0.2.3"), "{config}");

    // No Internet access: an address is refused (at the SYN, or reset once
    // the request is read when the policy has name rules), and a name is not
    // resolved (a query is itself egress).
    let refused = exec("wget -T 10 -qO- http://1.1.1.1/ 2>&1; echo rc=$?").await;
    let out = refused["stdout"].as_str().unwrap_or_default();
    assert!(
        (out.contains("refused") || out.contains("reset by peer")) && !out.contains("rc=0"),
        "{refused}"
    );
    let unresolved = exec("wget -T 10 -qO- http://example.com/ 2>&1; echo rc=$?").await;
    let out = unresolved["stdout"].as_str().unwrap_or_default();
    assert!(
        out.contains("bad address") && !out.contains("rc=0"),
        "{unresolved}"
    );

    let decisions: Value = client
        .get(format!("{base}/sandboxes/{id}/network/decisions"))
        .send()
        .await
        .expect("decisions")
        .json()
        .await
        .expect("decisions json");
    let logged = |kind: &str, what: &str| {
        decisions["decisions"].as_array().is_some_and(|all| {
            all.iter().any(|d| {
                d["kind"] == kind
                    && d["verdict"] == "deny"
                    && (d["destination"]
                        .as_str()
                        .is_some_and(|s| s.starts_with(what))
                        || d["name"] == what)
            })
        })
    };
    assert!(logged("tcp", "1.1.1.1:80"), "{decisions}");
    assert!(logged("dns", "example.com"), "{decisions}");

    // Paused and resumed, it is behind a new gateway with the same policy:
    // its address is the one it had, and what was refused still is, and is
    // logged (another address, so the log cannot be the old one's).
    let pause = client
        .post(format!("{base}/sandboxes/{id}/pause"))
        .send()
        .await
        .expect("pause");
    assert_eq!(pause.status(), 204, "pause");
    let resume = client
        .post(format!("{base}/sandboxes/{id}/resume"))
        .send()
        .await
        .expect("resume");
    assert_eq!(resume.status(), 201, "resume");
    let config = exec("ip -4 addr show eth0").await;
    assert!(
        config["stdout"]
            .as_str()
            .is_some_and(|out| out.contains("inet 10.0.2.15/24")),
        "{config}"
    );
    let refused = exec("wget -T 10 -qO- http://1.0.0.1/ 2>&1; echo rc=$?").await;
    let out = refused["stdout"].as_str().unwrap_or_default();
    assert!(
        (out.contains("refused") || out.contains("reset by peer")) && !out.contains("rc=0"),
        "{refused}"
    );
    let after: Value = client
        .get(format!("{base}/sandboxes/{id}/network/decisions"))
        .send()
        .await
        .expect("decisions")
        .json()
        .await
        .expect("decisions json");
    assert!(
        after["decisions"]
            .as_array()
            .is_some_and(|all| all.iter().any(|d| d["kind"] == "tcp"
                && d["verdict"] == "deny"
                && d["destination"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("1.0.0.1:80")))),
        "{after}"
    );

    let deleted = client
        .delete(format!("{base}/sandboxes/{id}"))
        .send()
        .await
        .expect("delete");
    assert!(
        deleted.status().is_success(),
        "delete: {}",
        deleted.status()
    );
    let _ = child.kill();
    let _ = child.wait();
}

/// Wasm machines on one `--network` node talk to each other over a named
/// network, by alias, as VM sandboxes do: through their gateways, with no
/// route between their machines. A fork joins too and answers with the
/// listener it inherited from its source: agents forked from one, talking.
#[tokio::test]
async fn wasm_machines_and_their_forks_reach_each_other_by_alias() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("peers");
    let (mut child, api_port, log_path) = daemon(&scratch, &iu, &kernel, &agent, &["--network"]);
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: String| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 60 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            let stdout = out["stdout"].as_str().unwrap_or_default().trim();
            if stdout.is_empty() {
                eprintln!("exec in {id} said nothing on stdout: {out}");
            }
            stdout.to_string()
        }
    };
    let create = || {
        post(
            "/sandboxes".to_string(),
            json!({ "templateID": "base", "timeout": 300, "allowInternetAccess": false }),
        )
    };
    // Answers every connection to its port 9000 with `word`, for good.
    let serve = |word: &str| {
        format!(
            "setsid sh -c 'while :; do echo {word} | nc -l -p 9000; done' \
             </dev/null >/dev/null 2>&1 & echo serving"
        )
    };
    // The first answer from `alias`:9000, trying for a few seconds while
    // its listener comes up.
    let ask = |alias: &str| {
        format!(
            "i=0; while [ $i -lt 20 ]; do i=$((i+1)); \
             out=$(nc -w 3 {alias} 9000 </dev/null 2>/dev/null); \
             [ -n \"$out\" ] && {{ echo \"$out\"; exit 0; }}; sleep 0.5; done; echo none"
        )
    };
    // One try, for a target that must not answer.
    let ask_once = |target: &str| {
        format!("out=$(nc -w 3 {target} 9000 </dev/null 2>/dev/null); echo \"${{out:-none}}\"")
    };

    let (status, made) = post("/networks".to_string(), json!({ "name": "agents" })).await;
    assert_eq!(status, 201, "{made}");
    let mut ids = Vec::new();
    for _ in 0..3 {
        let (status, created) = create().await;
        assert_eq!(status, 201, "create: {created}\n{}", log());
        ids.push(
            created["sandboxID"]
                .as_str()
                .expect("sandboxID")
                .to_string(),
        );
    }
    let (a, b, outsider) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    for (id, alias) in [(&a, "a"), (&b, "b")] {
        let (status, joined) = post(
            "/networks/agents/connect".to_string(),
            json!({ "sandboxID": id, "alias": alias }),
        )
        .await;
        assert!(
            status == 200 || status == 201,
            "connect {alias}: {status} {joined}"
        );
    }
    assert_eq!(exec(a.clone(), serve("from-a")).await, "serving");
    assert_eq!(exec(b.clone(), serve("from-b")).await, "serving");

    // By alias, both ways, through each one's own gateway.
    assert_eq!(exec(a.clone(), ask("b")).await, "from-b", "a reaches b");
    assert_eq!(exec(b.clone(), ask("a")).await, "from-a", "b reaches a");
    let looked_up = exec(a.clone(), "nslookup b 2>&1".to_string()).await;
    let inspected: Value = client
        .get(format!("{base}/networks/agents"))
        .send()
        .await
        .expect("inspect")
        .json()
        .await
        .expect("inspect json");
    let b_address = inspected["members"]
        .as_array()
        .and_then(|all| all.iter().find(|m| m["alias"] == "b"))
        .and_then(|m| m["address"].as_str())
        .expect("b's address")
        .to_string();
    assert!(
        looked_up.contains(&b_address),
        "b resolves to {b_address}: {looked_up}"
    );
    // Not a member: neither the name nor the address.
    for target in ["b", b_address.as_str()] {
        let started = Instant::now();
        let answer = exec(outsider.clone(), ask_once(target)).await;
        eprintln!(
            "outsider -> {target}: {answer} in {:.1?}",
            started.elapsed()
        );
        assert_eq!(answer, "none", "a non-member reaches {target}");
    }

    // A fork of a, joined as f, answers with the listener it inherited; b
    // reaches it, and it reaches b.
    let (status, forks) = post(format!("/sandboxes/{a}/fork"), json!({ "count": 1 })).await;
    assert_eq!(status, 201, "fork: {forks}");
    let f = forks[0]["sandbox"]["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("fork: {forks}\n{}", log()))
        .to_string();
    let (status, joined) = post(
        "/networks/agents/connect".to_string(),
        json!({ "sandboxID": f, "alias": "f" }),
    )
    .await;
    assert!(
        status == 200 || status == 201,
        "connect f: {status} {joined}"
    );
    assert_eq!(
        exec(b.clone(), ask("f")).await,
        "from-a",
        "b reaches the fork"
    );
    assert_eq!(
        exec(f.clone(), ask("b")).await,
        "from-b",
        "the fork reaches b"
    );

    for id in [&f, &a, &b, &outsider] {
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// A wasm sandbox with a `diskMount` has the disk at its path, keeps it
/// across a pause and a resume, and forks into a sandbox with its own copy:
/// the disk as it was when the fork was taken, which the two then write
/// apart. Ended, the disk is free for the next sandbox, with its files.
#[tokio::test]
async fn a_wasm_machine_keeps_its_disk_across_pause_resume_and_forks() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("disk");
    let disk_dir = scratch.base.join("disks");
    let disk_dir_arg = disk_dir.to_string_lossy().to_string();
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &["--disk-dir", &disk_dir_arg],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 60 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            let stdout = out["stdout"].as_str().unwrap_or_default().trim();
            if stdout.is_empty() {
                eprintln!("exec in {id} said nothing on stdout: {out}");
            }
            stdout.to_string()
        }
    };
    let with_disk = json!({
        "templateID": "base",
        "timeout": 300,
        "diskMount": { "name": "work", "path": "/work" },
    });

    let (status, made) = post(
        "/disks".to_string(),
        json!({ "name": "work", "sizeMiB": 64 }),
    )
    .await;
    assert_eq!(status, 201, "make the disk: {made}\n{}", log());
    let (status, created) = post("/sandboxes".to_string(), with_disk.clone()).await;
    assert_eq!(status, 201, "create: {created}\n{}", log());
    let a = created["sandboxID"]
        .as_str()
        .expect("sandboxID")
        .to_string();

    let mounted = exec(a.clone(), "grep ' /work ' /proc/mounts").await;
    assert!(
        mounted.contains("/dev/wda") && mounted.contains("ext4"),
        "the disk is mounted at /work: {mounted:?}"
    );
    assert_eq!(
        exec(
            a.clone(),
            "echo first > /work/kept.txt && sync && cat /work/kept.txt"
        )
        .await,
        "first"
    );

    // Paused and resumed: the same disk, still mounted, with its file.
    let pause = client
        .post(format!("{base}/sandboxes/{a}/pause"))
        .send()
        .await
        .expect("pause");
    let status = pause.status();
    assert_eq!(
        status,
        204,
        "pause: {}\n{}",
        pause.text().await.unwrap_or_default(),
        log()
    );
    let resume = client
        .post(format!("{base}/sandboxes/{a}/resume"))
        .json(&json!({ "timeout": 300 }))
        .send()
        .await
        .expect("resume");
    let status = resume.status();
    assert!(
        status.is_success(),
        "resume: {status} {}\n{}",
        resume.text().await.unwrap_or_default(),
        log()
    );
    assert_eq!(
        exec(
            a.clone(),
            "cat /work/kept.txt; echo resumed > /work/resumed.txt; sync"
        )
        .await,
        "first"
    );

    // Unsynced on purpose: the fork's copy must match its memory.
    assert_eq!(
        exec(a.clone(), "echo dirty > /work/dirty.txt; echo written").await,
        "written"
    );
    let (status, forks) = post(format!("/sandboxes/{a}/fork"), json!({ "count": 1 })).await;
    assert_eq!(status, 201, "fork: {forks}\n{}", log());
    let f = forks[0]["sandbox"]["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("fork: {forks}\n{}", log()))
        .to_string();
    assert_eq!(
        exec(
            f.clone(),
            "cat /work/kept.txt /work/resumed.txt /work/dirty.txt"
        )
        .await,
        "first\nresumed\ndirty",
        "the fork has the disk as it was"
    );
    assert_eq!(
        exec(f.clone(), "echo child > /work/child.txt && sync && echo ok").await,
        "ok"
    );
    assert_eq!(
        exec(
            a.clone(),
            "echo parent > /work/parent.txt && sync; ls /work"
        )
        .await,
        "dirty.txt\nkept.txt\nlost+found\nparent.txt\nresumed.txt",
        "the source does not see the fork's writes"
    );
    assert_eq!(
        exec(f.clone(), "ls /work/parent.txt 2>/dev/null || echo absent").await,
        "absent",
        "the fork does not see the source's"
    );
    // The disk copy taken with the fork's image is gone.
    let leftovers: Vec<_> = walk(&scratch.base.join("wasm"))
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".wda"))
        .collect();
    assert!(leftovers.is_empty(), "left behind: {leftovers:?}");
    let disks: Value = client
        .get(format!("{base}/disks"))
        .send()
        .await
        .expect("list disks")
        .json()
        .await
        .expect("disks json");
    let holders: Vec<&str> = disks
        .as_array()
        .map(|all| {
            all.iter()
                .filter_map(|d| d["attachedTo"].as_str())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        holders.contains(&a.as_str()) && holders.contains(&f.as_str()),
        "the source and the fork each hold a disk: {disks}"
    );

    // Ended, the disk is free, and the next sandbox has its files.
    for id in [&f, &a] {
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    }
    let mut next = None;
    for _ in 0..50 {
        let (status, created) = post("/sandboxes".to_string(), with_disk.clone()).await;
        if status == 201 {
            next = created["sandboxID"].as_str().map(str::to_string);
            break;
        }
        assert_eq!(status, 409, "create again: {created}\n{}", log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let b = next.expect("the disk was never given back");
    assert_eq!(
        exec(
            b.clone(),
            "cat /work/kept.txt /work/parent.txt; ls /work/child.txt 2>/dev/null || echo absent"
        )
        .await,
        "first\nparent\nabsent"
    );
    let _ = client.delete(format!("{base}/sandboxes/{b}")).send().await;
    let _ = child.kill();
    let _ = child.wait();
}

/// A wasm sandbox on a `--network` node with a `diskMount` checkpoints by name
/// (memory + disk copy, unsynced writes included), lets its checkpoint files
/// and archives be inspected from outside without touching the running sandbox
/// or its stored checkpoint disk, rolls back in place (keeping ID, network
/// policy, and processes while letting its previous disk go unchanged), and
/// cleans up when deleted.
#[tokio::test]
async fn a_wasm_machine_checkpoints_inspects_and_restores_including_with_a_disk() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("checkpoints");
    let disk_dir = scratch.base.join("disks");
    let disk_dir_arg = disk_dir.to_string_lossy().to_string();
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &["--network", "--disk-dir", &disk_dir_arg],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 60 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            out["stdout"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    };

    let (status, made) = post(
        "/disks".to_string(),
        json!({ "name": "cpwork", "sizeMiB": 64 }),
    )
    .await;
    assert_eq!(status, 201, "create disk: {made}\n{}", log());

    // Automatic checkpoints + diskMount stay refused on wasm, as on VM.
    let (status, refused) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 120,
            "autoCheckpoint": 60,
            "diskMount": { "name": "cpwork", "path": "/work" },
        }),
    )
    .await;
    assert_eq!(
        status, 400,
        "autoCheckpoint + diskMount must be refused: {refused}"
    );

    let (status, created) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 300,
            "allowInternetAccess": false,
            "diskMount": { "name": "cpwork", "path": "/work" },
        }),
    )
    .await;
    assert_eq!(status, 201, "create: {created}\n{}", log());
    let id = created["sandboxID"]
        .as_str()
        .expect("sandboxID")
        .to_string();

    // Write rootfs state, synced + unsynced disk state, and a live background counter.
    let setup = exec(
        id.clone(),
        "echo v1 > /root/state.txt && \
         echo disk-v1 > /work/v1.txt && sync && \
         echo unsynced-v1 > /work/dirty.txt || exit 1; \
         setsid sh -c 'i=0; while :; do i=$((i+1)); echo $i > /root/count; sleep 0.2; done' \
         </dev/null >/dev/null 2>&1 & echo $! > /root/sleep.pid; \
         sleep 0.6; [ -s /root/count ] && echo ready",
    )
    .await;
    assert_eq!(setup, "ready", "setup failed\n{}", log());

    let (status, cp) = post(
        format!("/sandboxes/{id}/checkpoints"),
        json!({ "name": "before" }),
    )
    .await;
    assert_eq!(status, 201, "checkpoint: {cp}\n{}", log());
    assert_eq!(cp["name"], "before");

    // Stored owner-only under --process-dir/checkpoints/<id>/ with no leftover .wda.
    let cp_dir = scratch.base.join("wasm/checkpoints").join(&id);
    {
        use std::os::unix::fs::MetadataExt;
        let dir_meta = std::fs::metadata(&cp_dir).expect("checkpoint dir");
        assert_eq!(
            dir_meta.mode() & 0o777,
            0o700,
            "checkpoint dir must be owner-only"
        );
    }
    assert!(cp_dir.join("before.iusnap").is_file(), "memory image");
    assert!(cp_dir.join("before.disk.img").is_file(), "disk copy");
    let leftover_wda: Vec<_> = walk(&scratch.base.join("wasm"))
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".wda"))
        .collect();
    assert!(leftover_wda.is_empty(), "leftover .wda: {leftover_wda:?}");

    // Duplicate name (409) and reserved name "auto" (400) are refused.
    let (status, _) = post(
        format!("/sandboxes/{id}/checkpoints"),
        json!({ "name": "before" }),
    )
    .await;
    assert_eq!(status, 409, "duplicate checkpoint name");
    let (status, _) = post(
        format!("/sandboxes/{id}/checkpoints"),
        json!({ "name": "auto" }),
    )
    .await;
    assert_eq!(status, 400, "reserved auto checkpoint name");

    let listed: Value = client
        .get(format!("{base}/sandboxes/{id}/checkpoints"))
        .send()
        .await
        .expect("list checkpoints")
        .json()
        .await
        .expect("list json");
    assert_eq!(
        listed.as_array().map(|a| a.len()),
        Some(1),
        "listed: {listed}"
    );
    assert_eq!(listed[0]["name"], "before");

    // Mutate memory, disk, and stop the background counter.
    let mutated = exec(
        id.clone(),
        "echo v2 > /root/state.txt && echo later > /root/after.txt && \
         echo disk-v2 > /work/v1.txt && echo disk-later > /work/after.txt && sync && \
         kill -9 $(cat /root/sleep.pid) 2>/dev/null || true; sleep 0.3; \
         a=$(cat /root/count); sleep 0.5; b=$(cat /root/count); \
         [ \"$a\" = \"$b\" ] && echo stopped || echo still-counting",
    )
    .await;
    assert_eq!(mutated, "stopped", "mutated: {mutated}");

    // Inspect the checkpoint from outside while the live sandbox runs:
    // /files, /file (rootfs + disk), and /archive.
    let files_resp = client
        .get(format!(
            "{base}/sandboxes/{id}/checkpoints/before/files?path=/root"
        ))
        .send()
        .await
        .expect("checkpoint files");
    assert_eq!(files_resp.status(), 200, "files\n{}", log());
    let files_json: Value = files_resp.json().await.expect("files json");
    let names: Vec<&str> = files_json["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&"state.txt"), "root entries: {names:?}");
    assert!(
        !names.contains(&"after.txt"),
        "checkpoint must not show post-checkpoint file: {names:?}"
    );

    for (path, expected) in [
        ("/root/state.txt", "v1\n"),
        ("/work/v1.txt", "disk-v1\n"),
        ("/work/dirty.txt", "unsynced-v1\n"),
    ] {
        let resp = client
            .get(format!(
                "{base}/sandboxes/{id}/checkpoints/before/file?path={path}"
            ))
            .send()
            .await
            .expect("checkpoint file");
        assert_eq!(resp.status(), 200, "read {path}\n{}", log());
        assert_eq!(resp.text().await.expect("body"), expected, "read {path}");
    }

    let archive = client
        .get(format!(
            "{base}/sandboxes/{id}/checkpoints/before/archive?path=/root"
        ))
        .send()
        .await
        .expect("checkpoint archive");
    assert_eq!(archive.status(), 200, "archive\n{}", log());
    let archive_bytes = archive.bytes().await.expect("archive bytes");
    assert!(
        archive_bytes.len() > 2 && archive_bytes[0] == 0x1f && archive_bytes[1] == 0x8b,
        "archive must be gzipped tar ({} bytes)",
        archive_bytes.len()
    );

    // Live sandbox is untouched by outside inspection.
    assert_eq!(
        exec(id.clone(), "cat /root/state.txt /work/v1.txt").await,
        "v2\ndisk-v2"
    );

    // Restore in place: rolls back rootfs, disk (unsynced writes included), and
    // background process, keeps network policy, and lets the previous disk go.
    let restore = client
        .post(format!("{base}/sandboxes/{id}/checkpoints/before/restore"))
        .send()
        .await
        .expect("restore");
    let status = restore.status();
    let restored: Value = restore.json().await.unwrap_or_default();
    assert_eq!(status, 200, "restore: {restored}\n{}", log());
    assert_eq!(restored["sandboxID"], id);
    assert_eq!(restored["checkpoint"], "before");

    let rolled_back = exec(
        id.clone(),
        "cat /root/state.txt; \
         [ -e /root/after.txt ] && echo root-after || echo no-root-after; \
         cat /work/v1.txt; cat /work/dirty.txt; \
         [ -e /work/after.txt ] && echo disk-after || echo no-disk-after; \
         a=$(cat /root/count); sleep 0.6; b=$(cat /root/count); \
         [ \"$b\" -gt \"$a\" ] && echo counting || echo stopped",
    )
    .await;
    assert_eq!(
        rolled_back,
        "v1\nno-root-after\ndisk-v1\nunsynced-v1\nno-disk-after\ncounting",
        "rolled back state mismatch\n{}",
        log()
    );

    // Network policy still enforced behind a fresh gateway after restore.
    let net_check = exec(
        id.clone(),
        "ip -4 addr show eth0 | grep -q '10.0.2.15/24' && echo ip-ok; \
         wget -T 10 -qO- http://1.1.1.1/ 2>&1; echo rc=$?",
    )
    .await;
    assert!(
        net_check.contains("ip-ok") && !net_check.contains("rc=0"),
        "network policy after restore: {net_check}"
    );
    let decisions: Value = client
        .get(format!("{base}/sandboxes/{id}/network/decisions"))
        .send()
        .await
        .expect("decisions")
        .json()
        .await
        .expect("decisions json");
    assert!(
        decisions["decisions"]
            .as_array()
            .is_some_and(|all| all.iter().any(|d| d["kind"] == "tcp"
                && d["verdict"] == "deny"
                && d["destination"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("1.1.1.1:80")))),
        "restore gateway must log deny: {decisions}"
    );

    // Original disk was let go untouched with post-checkpoint writes; attach it
    // to another sandbox to prove it.
    let disks: Value = client
        .get(format!("{base}/disks"))
        .send()
        .await
        .expect("list disks")
        .json()
        .await
        .expect("disks json");
    let orig = disks
        .as_array()
        .expect("disks array")
        .iter()
        .find(|d| d["name"] == "cpwork")
        .expect("original disk");
    assert!(
        orig["attachedTo"].is_null(),
        "original disk must be released after restore: {disks}"
    );
    let (status, verifier) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 120,
            "allowInternetAccess": false,
            "diskMount": { "name": "cpwork", "path": "/old" },
        }),
    )
    .await;
    assert_eq!(status, 201, "attach released disk: {verifier}\n{}", log());
    let vid = verifier["sandboxID"]
        .as_str()
        .expect("verifier id")
        .to_string();
    assert_eq!(
        exec(vid.clone(), "cat /old/v1.txt /old/after.txt").await,
        "disk-v2\ndisk-later",
        "released disk must preserve post-checkpoint writes"
    );
    let _ = client
        .delete(format!("{base}/sandboxes/{vid}"))
        .send()
        .await;

    // Delete checkpoint and verify image + disk copy are removed.
    let del_cp = client
        .delete(format!("{base}/sandboxes/{id}/checkpoints/before"))
        .send()
        .await
        .expect("delete checkpoint");
    assert_eq!(del_cp.status(), 204);
    assert!(!cp_dir.join("before.iusnap").exists());
    assert!(!cp_dir.join("before.disk.img").exists());

    let del = client
        .delete(format!("{base}/sandboxes/{id}"))
        .send()
        .await
        .expect("delete sandbox");
    assert_eq!(del.status(), 204);
    assert!(
        !cp_dir.exists(),
        "deleting sandbox must remove its checkpoint directory"
    );

    let _ = child.kill();
    let _ = child.wait();
}

/// A wasm node accepts `--auto-checkpoint-every` and `autoCheckpoint`, takes
/// named snapshots kept locally under `--process-dir/snapshots/` (out of any
/// VM `--snapshot-store`), starts independent E2B and Daytona sandboxes from
/// them, refuses mismatched sizes and `diskMount` from snapshots, and deletes
/// the snapshot file without disrupting sandboxes already started from it.
#[tokio::test]
async fn a_wasm_machine_snapshots_and_starts_new_sandboxes_from_the_snapshot() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("snapshots");
    let store = scratch.base.join("store");
    let store_arg = store.to_string_lossy().to_string();
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &[
            "--memory-mb",
            "256",
            "--snapshot-store",
            &store_arg,
            "--auto-checkpoint-every",
            "60",
        ],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 60 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            out["stdout"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    };

    // Create source sandbox with autoCheckpoint accepted on --backend wasm.
    let (status, src) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 300,
            "autoCheckpoint": 60,
        }),
    )
    .await;
    assert_eq!(status, 201, "create source: {src}\n{}", log());
    let src_id = src["sandboxID"].as_str().expect("sandboxID").to_string();

    let baked = exec(
        src_id.clone(),
        "echo baked-in > /root/baked.txt || exit 1; \
         setsid sh -c 'exec sleep 300' </dev/null >/dev/null 2>&1 & echo $! > /root/bg.pid; \
         kill -0 $(cat /root/bg.pid) && echo ready",
    )
    .await;
    assert_eq!(baked, "ready", "bake source\n{}", log());

    // Take named snapshot.
    let (status, snap) = post(
        format!("/sandboxes/{src_id}/snapshots"),
        json!({ "name": "warm-wasm" }),
    )
    .await;
    assert_eq!(status, 201, "snapshot: {snap}\n{}", log());
    assert_eq!(snap["snapshotID"], "warm-wasm:default");

    // Stored owner-only under `<store>/wasm-snapshots/`, keeping the VM
    // `<store>/snapshots/` directory completely untouched.
    let snap_dir = store.join("wasm-snapshots");
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&snap_dir).expect("snapshots dir");
        assert_eq!(
            meta.mode() & 0o777,
            0o700,
            "snapshots dir must be owner-only"
        );
    }
    let snap_files: Vec<_> = walk(&snap_dir)
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".iusnap"))
        .collect();
    assert_eq!(
        snap_files.len(),
        1,
        "expected one .iusnap file: {snap_files:?}"
    );
    assert!(
        walk(&store.join("snapshots")).is_empty(),
        "wasm snapshots must not be written to the VM snapshot store"
    );

    let listed: Value = client
        .get(format!("{base}/snapshots"))
        .send()
        .await
        .expect("list snapshots")
        .json()
        .await
        .expect("list json");
    assert!(
        listed.as_array().is_some_and(|all| all
            .iter()
            .any(|s| s["snapshotID"] == "warm-wasm:default"
                && s["sandboxID"] == src_id
                && s["templateID"] == "base")),
        "listed snapshots: {listed}"
    );

    // Mismatched memoryMB and diskMount from a snapshot are refused (400).
    let (status, bad_size) = post(
        "/sandboxes".to_string(),
        json!({ "templateID": "warm-wasm", "memoryMB": 512 }),
    )
    .await;
    assert_eq!(status, 400, "mismatched size from snapshot: {bad_size}");
    let (status, bad_disk) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "warm-wasm",
            "diskMount": { "name": "any", "path": "/work" },
        }),
    )
    .await;
    assert_eq!(status, 400, "diskMount from snapshot: {bad_disk}");

    // Start one sandbox via E2B API and one via Daytona API from the snapshot.
    let (status, s1) = post(
        "/sandboxes".to_string(),
        json!({ "templateID": "warm-wasm", "timeout": 300 }),
    )
    .await;
    assert_eq!(status, 201, "create from snapshot (E2B): {s1}\n{}", log());
    assert_eq!(s1["templateID"], "warm-wasm");
    let s1_id = s1["sandboxID"].as_str().expect("s1 id").to_string();

    let (status, s2) = post(
        "/api/sandbox".to_string(),
        json!({ "snapshot": "warm-wasm", "autoStopInterval": 0 }),
    )
    .await;
    assert!(
        status == 200 || status == 201,
        "create from snapshot (Daytona): {status} {s2}\n{}",
        log()
    );
    assert_eq!(s2["state"], "started", "{s2}");
    let s2_id = s2["id"].as_str().expect("s2 id").to_string();

    // Both sandboxes inherit baked file and running process, draw distinct
    // randomness, and isolate writes from each other and from the source.
    let probe = "cat /root/baked.txt; kill -0 $(cat /root/bg.pid) && echo alive; \
                 head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \\n'";
    let mut rngs = Vec::new();
    for id in [&s1_id, &s2_id, &src_id] {
        let out = exec(id.clone(), probe).await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines.get(..2),
            Some(&["baked-in", "alive"][..]),
            "{id}: {out}"
        );
        rngs.push(lines.get(2).copied().unwrap_or_default().to_string());
    }
    assert!(
        rngs.iter().all(|r| r.len() == 32)
            && rngs[0] != rngs[1]
            && rngs[0] != rngs[2]
            && rngs[1] != rngs[2],
        "each sandbox from snapshot must draw independent randomness: {rngs:?}"
    );

    assert_eq!(
        exec(s1_id.clone(), "echo mine > /root/only-s1.txt && echo ok").await,
        "ok"
    );
    assert_eq!(
        exec(
            s2_id.clone(),
            "[ -e /root/only-s1.txt ] && echo leaked || echo isolated"
        )
        .await,
        "isolated"
    );

    // Delete source sandbox and delete the snapshot template; its .iusnap is
    // removed while sandboxes already started from it keep running.
    let del_src = client
        .delete(format!("{base}/sandboxes/{src_id}"))
        .send()
        .await
        .expect("delete source");
    assert_eq!(del_src.status(), 204);

    let del_snap = client
        .delete(format!("{base}/templates/warm-wasm"))
        .send()
        .await
        .expect("delete snapshot");
    assert_eq!(del_snap.status(), 204);
    assert!(
        walk(&snap_dir).is_empty(),
        "deleting snapshot must remove its .iusnap file"
    );

    // Sandbox started from the deleted snapshot still runs, pauses, and
    // reconnects with memory=true (while memory=false is refused with 400).
    assert_eq!(
        exec(s1_id.clone(), "cat /root/baked.txt /root/only-s1.txt").await,
        "baked-in\nmine"
    );
    let pause = client
        .post(format!("{base}/sandboxes/{s1_id}/pause"))
        .send()
        .await
        .expect("pause s1");
    let pause_status = pause.status();
    let pause_body = pause.text().await.unwrap_or_default();
    assert_eq!(pause_status, 204, "pause s1: {pause_body}\n{}", log());
    let (status, _) = post(
        format!("/sandboxes/{s1_id}/connect"),
        json!({ "memory": false }),
    )
    .await;
    assert_eq!(status, 400, "connect memory=false must be refused on wasm");
    let (status, reconnected) = post(
        format!("/sandboxes/{s1_id}/connect"),
        json!({ "memory": true, "timeout": 120 }),
    )
    .await;
    assert_eq!(
        status,
        201,
        "connect memory=true on wasm: {reconnected}\n{}",
        log()
    );
    assert_eq!(
        exec(s1_id.clone(), "cat /root/baked.txt /root/only-s1.txt").await,
        "baked-in\nmine"
    );

    for id in [&s1_id, &s2_id] {
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// A wasm node pre-warms its base template at startup (unless `--no-template`),
/// honours `--require-template`, restores plain sandboxes copy-on-write with
/// pre-configured DHCP on `--network` and fresh per-sandbox gateways/RNG, and
/// falls back to cold boot for sandboxes requesting a custom `memoryMB`.
#[tokio::test]
async fn a_wasm_node_prewarms_its_base_template_for_fast_restore_and_supports_no_template() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("prewarm");
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &["--memory-mb", "256", "--network", "--require-template"],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 60 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            out["stdout"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    };

    // GET /templates reports `base` backed by a snapshot template image.
    let templates: Value = client
        .get(format!("{base}/templates"))
        .send()
        .await
        .expect("list templates")
        .json()
        .await
        .expect("templates json");
    let base_tpl = templates
        .as_array()
        .expect("templates array")
        .iter()
        .find(|t| t["templateID"] == "base")
        .expect("base template");
    assert_eq!(base_tpl["snapshot"], true, "{templates}");
    assert_eq!(base_tpl["memoryMB"], 256, "{templates}");

    let tpl_images: Vec<_> = walk(&scratch.base.join("wasm/templates"))
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "template.iusnap"))
        .collect();
    assert_eq!(tpl_images.len(), 1, "template image: {tpl_images:?}");
    {
        use std::os::unix::fs::MetadataExt;
        let dir_meta =
            std::fs::metadata(tpl_images[0].parent().expect("parent")).expect("template dir");
        assert_eq!(
            dir_meta.mode() & 0o777,
            0o700,
            "wasm template dir must be owner-only"
        );
    }

    // Plain creates restore from the pre-warmed image behind their own gateways.
    let mut ids = Vec::new();
    for _ in 0..2 {
        let t0 = Instant::now();
        let (status, created) = post(
            "/sandboxes".to_string(),
            json!({
                "templateID": "base",
                "timeout": 120,
                "allowInternetAccess": false,
            }),
        )
        .await;
        assert_eq!(
            status,
            201,
            "create from pre-warmed base: {created}\n{}",
            log()
        );
        eprintln!("pre-warmed wasm sandbox created in {:.2?}", t0.elapsed());
        ids.push(
            created["sandboxID"]
                .as_str()
                .expect("sandboxID")
                .to_string(),
        );
    }
    let (a, b) = (&ids[0], &ids[1]);

    // Independent randomness, pre-configured DHCP, isolated writes, and per-sandbox deny policy.
    let rng_a = exec(
        a.clone(),
        "ip -4 addr show eth0 | grep -q '10.0.2.15/24' && echo ip-ok; \
         echo only-a > /root/tag.txt; \
         head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \\n'",
    )
    .await;
    let rng_b = exec(
        b.clone(),
        "ip -4 addr show eth0 | grep -q '10.0.2.15/24' && echo ip-ok; \
         [ -e /root/tag.txt ] && echo leaked || echo own; \
         head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \\n'",
    )
    .await;
    let lines_a: Vec<&str> = rng_a.lines().collect();
    let lines_b: Vec<&str> = rng_b.lines().collect();
    assert_eq!(lines_a.first(), Some(&"ip-ok"), "{rng_a}");
    assert_eq!(lines_b.get(..2), Some(&["ip-ok", "own"][..]), "{rng_b}");
    assert_ne!(
        lines_a.get(1),
        lines_b.get(2),
        "sandboxes from pre-warmed template must have independent RNG"
    );

    let denied = exec(
        a.clone(),
        "wget -T 10 -qO- http://1.1.1.1/ 2>&1; echo rc=$?",
    )
    .await;
    assert!(
        !denied.contains("rc=0"),
        "policy must deny egress: {denied}"
    );
    let decisions: Value = client
        .get(format!("{base}/sandboxes/{a}/network/decisions"))
        .send()
        .await
        .expect("decisions")
        .json()
        .await
        .expect("decisions json");
    assert!(
        decisions["decisions"]
            .as_array()
            .is_some_and(|all| all.iter().any(|d| d["kind"] == "tcp"
                && d["verdict"] == "deny"
                && d["destination"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("1.1.1.1:80")))),
        "per-sandbox gateway must log deny: {decisions}"
    );

    // Custom memoryMB differs from the 256 MiB template: falls back to cold boot cleanly.
    let (status, custom) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 120,
            "memoryMB": 384,
            "allowInternetAccess": false,
        }),
    )
    .await;
    assert_eq!(status, 201, "resized create: {custom}\n{}", log());
    let custom_id = custom["sandboxID"].as_str().expect("custom id").to_string();
    assert_eq!(exec(custom_id.clone(), "echo custom-ok").await, "custom-ok");

    for id in [a, b, &custom_id] {
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    }
    let _ = child.kill();
    let _ = child.wait();

    // `--no-template` skips pre-warming and cold-boots sandboxes.
    let scratch2 = Scratch::new("notpl");
    let (mut child2, api_port2, log_path2) = daemon(
        &scratch2,
        &iu,
        &kernel,
        &agent,
        &["--memory-mb", "256", "--no-template"],
    );
    let base2 = format!("http://127.0.0.1:{api_port2}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child2.try_wait().expect("try_wait") {
            let log2 = std::fs::read_to_string(&log_path2).unwrap_or_default();
            panic!("--no-template daemon exited early ({status}):\n{log2}");
        }
        if client
            .get(format!("{base2}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            break;
        }
        assert!(Instant::now() < deadline, "--no-template daemon not ready");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let templates2: Value = client
        .get(format!("{base2}/templates"))
        .send()
        .await
        .expect("list templates2")
        .json()
        .await
        .expect("templates2 json");
    let base_tpl2 = templates2
        .as_array()
        .expect("templates2 array")
        .iter()
        .find(|t| t["templateID"] == "base")
        .expect("base template2");
    assert_eq!(base_tpl2["snapshot"], false, "{templates2}");
    assert!(
        !scratch2.base.join("wasm/templates").exists(),
        "--no-template must not write template images"
    );
    let _ = child2.kill();
    let _ = child2.wait();
}

/// A wasm node builds custom templates via E2B's step-build API (`WORKDIR`,
/// `COPY`, `ENV`, `RUN`, `startCmd`, `readyCmd`, step cache) and Daytona's
/// `Dockerfile` builder starting `FROM base`.
#[tokio::test]
async fn a_wasm_node_builds_templates_by_steps_and_daytona_dockerfiles() {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use sha2::Digest;

    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("stepbuild");
    let (mut child, api_port, log_path) =
        daemon(&scratch, &iu, &kernel, &agent, &["--memory-mb", "256"]);
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 60 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            out["stdout"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    };

    // Build a gzipped tar containing `hello.txt` for the COPY step.
    let tar_gz = {
        let gz = GzEncoder::new(Vec::new(), Compression::default());
        let mut tar = tar::Builder::new(gz);
        let data = b"from-copy\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "hello.txt", &data[..])
            .expect("append tar entry");
        tar.into_inner()
            .expect("finish tar")
            .finish()
            .expect("finish gz")
    };
    let files_hash: String = sha2::Sha256::digest(&tar_gz)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    // 1. Multi-vCPU template builds are refused on wasm (one vCPU); valid
    //    request via POST /v3/templates succeeds.
    let (status, bad_cpu) = post(
        "/v3/templates".to_string(),
        json!({ "name": "bad-cpu-wasm", "cpuCount": 2 }),
    )
    .await;
    assert_eq!(status, 400, "multi-vCPU build must be refused: {bad_cpu}");

    let (status, requested) =
        post("/v3/templates".to_string(), json!({ "name": "app-wasm" })).await;
    assert_eq!(status, 202, "request build: {requested}\n{}", log());
    let build_id = requested["buildID"].as_str().expect("buildID").to_string();

    // 2. Upload COPY archive via GET + PUT /templates/{id}/files/{hash}.
    let link_resp = client
        .get(format!("{base}/templates/app-wasm/files/{files_hash}"))
        .send()
        .await
        .expect("file link");
    assert_eq!(link_resp.status(), 201);
    let link: Value = link_resp.json().await.expect("link json");
    assert_eq!(link["present"], false, "{link}");
    let upload_url = link["url"].as_str().expect("upload url");
    let put = client
        .put(upload_url)
        .body(tar_gz)
        .send()
        .await
        .expect("upload copy tar");
    assert_eq!(put.status(), 200, "upload COPY tar failed");

    // 3. Start step build from `base` with WORKDIR, COPY, ENV, RUN, startCmd & readyCmd.
    let steps = json!([
        { "type": "WORKDIR", "args": ["/app"] },
        { "type": "COPY", "args": ["hello.txt", "/app/hello.txt"], "filesHash": files_hash },
        { "type": "ENV", "args": ["GREETING", "from-build"] },
        { "type": "RUN", "args": ["echo built >> /app/hello.txt"] },
    ]);
    let start_resp = client
        .post(format!("{base}/v2/templates/app-wasm/builds/{build_id}"))
        .json(&json!({
            "fromTemplate": "base",
            "steps": steps,
            "startCmd": "setsid sh -c 'i=0; while :; do i=$((i+1)); echo $i > /app/ticks; sleep 0.2; done' </dev/null >/dev/null 2>&1",
            "readyCmd": "[ -s /app/ticks ]",
        }))
        .send()
        .await
        .expect("start build");
    assert_eq!(start_resp.status(), 202, "start build\n{}", log());

    // Poll until ready.
    let build_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let st: Value = client
            .get(format!(
                "{base}/templates/app-wasm/builds/{build_id}/status"
            ))
            .send()
            .await
            .expect("build status")
            .json()
            .await
            .expect("status json");
        match st["status"].as_str() {
            Some("ready") => break,
            Some("error") => panic!("build failed: {st}\n{}", log()),
            _ => {
                assert!(
                    Instant::now() < build_deadline,
                    "build timed out: {st}\n{}",
                    log()
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }

    let alias = client
        .get(format!("{base}/templates/aliases/app-wasm"))
        .send()
        .await
        .expect("alias");
    assert_eq!(alias.status(), 200);

    // Sandbox started from the built template has WORKDIR, ENV, COPY+RUN output, and live startCmd.
    let (status, sbx) = post(
        "/sandboxes".to_string(),
        json!({ "templateID": "app-wasm", "timeout": 120 }),
    )
    .await;
    assert_eq!(status, 201, "create from built template: {sbx}\n{}", log());
    let sbx_id = sbx["sandboxID"].as_str().expect("sbx_id").to_string();
    let check = exec(
        sbx_id.clone(),
        "pwd; echo \"$GREETING\"; cat /app/hello.txt; \
         a=$(cat /app/ticks); sleep 0.6; b=$(cat /app/ticks); \
         [ \"$b\" -gt \"$a\" ] && echo ticking || echo stopped",
    )
    .await;
    assert_eq!(
        check,
        "/app\nfrom-build\nfrom-copy\nbuilt\nticking",
        "built template state mismatch\n{}",
        log()
    );
    let _ = client
        .delete(format!("{base}/sandboxes/{sbx_id}"))
        .send()
        .await;

    // 4. Second build with identical steps hits the step cache.
    let (status, req2) = post(
        "/v3/templates".to_string(),
        json!({ "name": "app-wasm-cached" }),
    )
    .await;
    assert_eq!(status, 202, "request build2: {req2}");
    let build2_id = req2["buildID"].as_str().expect("build2").to_string();
    let start2 = client
        .post(format!(
            "{base}/v2/templates/app-wasm-cached/builds/{build2_id}"
        ))
        .json(&json!({ "fromTemplate": "base", "steps": steps }))
        .send()
        .await
        .expect("start build2");
    assert_eq!(start2.status(), 202);
    let build2_deadline = Instant::now() + Duration::from_secs(60);
    let st2 = loop {
        let st: Value = client
            .get(format!(
                "{base}/templates/app-wasm-cached/builds/{build2_id}/status"
            ))
            .send()
            .await
            .expect("build2 status")
            .json()
            .await
            .expect("status2 json");
        match st["status"].as_str() {
            Some("ready") => break st,
            Some("error") => panic!("build2 failed: {st}\n{}", log()),
            _ => {
                assert!(Instant::now() < build2_deadline, "build2 timed out: {st}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    let hit_cache = st2["logEntries"].as_array().is_some_and(|entries| {
        entries.iter().any(|e| {
            e["message"]
                .as_str()
                .is_some_and(|m| m.contains("Steps unchanged: starting from build-cache-"))
        })
    });
    assert!(hit_cache, "expected step cache hit in logs: {st2}");

    // 5. Daytona Dockerfile build starting FROM base works.
    let (status, dt) = post(
        "/api/sandbox".to_string(),
        json!({
            "buildInfo": {
                "dockerfileContent": "FROM base\nWORKDIR /dt\nENV DT_BUILT=yes\nRUN echo daytona-wasm > /dt/proof.txt\n"
            },
            "autoStopInterval": 0,
        }),
    )
    .await;
    assert!(
        status == 200 || status == 201,
        "Daytona Dockerfile build on wasm: {status} {dt}\n{}",
        log()
    );
    assert_eq!(dt["state"], "started", "{dt}");
    let dt_id = dt["id"].as_str().expect("dt id").to_string();
    let dt_exec: Value = client
        .post(format!("{base}/api/toolbox/{dt_id}/process/execute"))
        .json(&json!({ "command": "pwd; echo \"$DT_BUILT\"; cat /dt/proof.txt" }))
        .send()
        .await
        .expect("dt exec")
        .json()
        .await
        .expect("dt exec json");
    assert_eq!(dt_exec["exitCode"], 0, "{dt_exec}");
    assert_eq!(dt_exec["result"], "/dt\nyes\ndaytona-wasm\n", "{dt_exec}");

    let _ = client
        .delete(format!("{base}/api/sandbox/{dt_id}"))
        .send()
        .await;
    let _ = child.kill();
    let _ = child.wait();
}

/// Wasm sandboxes mount persistent 9P volumes (`volumeMounts`) over vsock,
/// share files live across multiple sandboxes and the volume content API,
/// keep them mounted across pause/resume, fork (both source and child), and
/// checkpoint/restore (memory rolls back while shared volume data persists),
/// and outlive every sandbox that mounted them.
#[tokio::test]
async fn wasm_machines_share_9p_volumes_live_across_pause_fork_and_checkpoints() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("volumes");
    let vol_dir = scratch.base.join("volumes");
    let vol_dir_arg = vol_dir.to_string_lossy().to_string();
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &["--memory-mb", "256", "--volume-dir", &vol_dir_arg],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 60 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            out["stdout"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    };

    // 1. Create a volume and seed a file via the content API.
    let (status, vol) = post("/volumes".to_string(), json!({ "name": "shared" })).await;
    assert_eq!(status, 201, "create volume: {vol}\n{}", log());
    let vol_id = vol["volumeID"].as_str().expect("volumeID").to_string();
    let vol_token = vol["token"].as_str().expect("token").to_string();

    let put = client
        .put(format!("{base}/volumecontent/{vol_id}/file?path=/seed.txt"))
        .header("Authorization", format!("Bearer {vol_token}"))
        .body("from-content-api\n")
        .send()
        .await
        .expect("upload seed");
    assert!(
        put.status().is_success(),
        "upload volume seed: {}",
        put.status()
    );

    // 2. Mount the same volume simultaneously into two wasm sandboxes.
    let with_vol = json!({
        "templateID": "base",
        "timeout": 300,
        "volumeMounts": [{ "name": "shared", "path": "/shared" }],
    });
    let (status, sa) = post("/sandboxes".to_string(), with_vol.clone()).await;
    assert_eq!(status, 201, "create a: {sa}\n{}", log());
    let a = sa["sandboxID"].as_str().expect("a").to_string();
    let (status, sb) = post("/sandboxes".to_string(), with_vol).await;
    assert_eq!(status, 201, "create b: {sb}\n{}", log());
    let b = sb["sandboxID"].as_str().expect("b").to_string();

    let mounted = exec(
        a.clone(),
        "grep ' /shared 9p ' /proc/mounts && cat /shared/seed.txt",
    )
    .await;
    assert!(
        mounted.contains("/shared 9p") && mounted.contains("from-content-api"),
        "9P mount in a: {mounted:?}\n{}",
        log()
    );

    // Live bidirectional visibility: a -> b and a -> content API.
    assert_eq!(
        exec(
            a.clone(),
            "echo live-from-a > /shared/from-a.txt && echo ok"
        )
        .await,
        "ok"
    );
    assert_eq!(
        exec(b.clone(), "cat /shared/from-a.txt").await,
        "live-from-a",
        "b must see a's write live"
    );
    let got_api = client
        .get(format!(
            "{base}/volumecontent/{vol_id}/file?path=/from-a.txt"
        ))
        .header("Authorization", format!("Bearer {vol_token}"))
        .send()
        .await
        .expect("get via content api")
        .text()
        .await
        .expect("content text");
    assert_eq!(got_api, "live-from-a\n");

    // 3. Pause and resume `a`: 9P mount detaches stale socket and re-mounts live.
    let pause = client
        .post(format!("{base}/sandboxes/{a}/pause"))
        .send()
        .await
        .expect("pause");
    assert_eq!(pause.status(), 204, "pause\n{}", log());
    let resume = client
        .post(format!("{base}/sandboxes/{a}/resume"))
        .json(&json!({ "timeout": 300 }))
        .send()
        .await
        .expect("resume");
    let resume_status = resume.status();
    let resume_body = resume.text().await.unwrap_or_default();
    assert_eq!(resume_status, 201, "resume: {resume_body}\n{}", log());
    assert_eq!(
        exec(
            a.clone(),
            "cat /shared/from-a.txt && echo after-resume > /shared/resumed.txt && echo ok"
        )
        .await,
        "live-from-a\nok",
        "9P mount must work after resume\n{}",
        log()
    );
    assert_eq!(
        exec(b.clone(), "cat /shared/resumed.txt").await,
        "after-resume"
    );

    // 4. Fork `a` into `f`: BOTH the running source `a` (re-mounted after
    //    `save_running`) and the fork `f` share `/shared` live.
    let (status, forks) = post(format!("/sandboxes/{a}/fork"), json!({ "count": 1 })).await;
    assert_eq!(status, 201, "fork: {forks}\n{}", log());
    let f = forks[0]["sandbox"]["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("fork: {forks}\n{}", log()))
        .to_string();
    assert_eq!(
        exec(
            a.clone(),
            "echo src-after-fork > /shared/src-fork.txt && echo ok"
        )
        .await,
        "ok",
        "source 9P mount must stay live after wasm fork\n{}",
        log()
    );
    assert_eq!(
        exec(
            f.clone(),
            "cat /shared/src-fork.txt && echo fork-write > /shared/from-fork.txt && echo ok"
        )
        .await,
        "src-after-fork\nok",
        "fork 9P mount must work live\n{}",
        log()
    );
    assert_eq!(
        exec(b.clone(), "cat /shared/from-fork.txt").await,
        "fork-write"
    );

    // 5. Checkpoint `a`, mutate rootfs + shared volume, restore checkpoint:
    //    rootfs rolls back while shared volume retains live writes and stays mounted.
    assert_eq!(
        exec(a.clone(), "echo root-v1 > /root/mem.txt && echo ok").await,
        "ok"
    );
    let (status, cp) = post(
        format!("/sandboxes/{a}/checkpoints"),
        json!({ "name": "cp1" }),
    )
    .await;
    assert_eq!(status, 201, "checkpoint: {cp}\n{}", log());
    assert_eq!(
        exec(
            a.clone(),
            "echo root-v2 > /root/mem.txt && echo shared-post-cp > /shared/post-cp.txt && echo ok"
        )
        .await,
        "ok",
        "source 9P mount must stay live after wasm checkpoint\n{}",
        log()
    );
    let restore = client
        .post(format!("{base}/sandboxes/{a}/checkpoints/cp1/restore"))
        .send()
        .await
        .expect("restore");
    assert_eq!(restore.status(), 200, "restore\n{}", log());
    assert_eq!(
        exec(
            a.clone(),
            "cat /root/mem.txt; cat /shared/post-cp.txt; echo after-restore > /shared/restored.txt && echo ok"
        )
        .await,
        "root-v1\nshared-post-cp\nok",
        "restore rolls back rootfs while keeping live shared volume\n{}",
        log()
    );

    // 6. End every sandbox: volume files outlive them and remain readable via content API.
    for id in [&f, &b, &a] {
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    }
    let persisted = client
        .get(format!(
            "{base}/volumecontent/{vol_id}/file?path=/restored.txt"
        ))
        .header("Authorization", format!("Bearer {vol_token}"))
        .send()
        .await
        .expect("read persisted file")
        .text()
        .await
        .expect("persisted text");
    assert_eq!(persisted, "after-restore\n");

    let _ = child.kill();
    let _ = child.wait();
}

/// A wasm machine is uniprocessor, so `--template-size` with more than one
/// vCPU is refused at startup before anything boots.
#[test]
fn a_wasm_node_refuses_multi_vcpu_template_size_at_startup() {
    let output = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"))
        .env_remove("IH2_IU")
        .env_remove("IH2_WASM_KERNEL")
        .env_remove("IH2_WASM_AGENTD")
        .args([
            "--backend",
            "wasm",
            "--wasm-iu",
            "/bin/true",
            "--wasm-kernel",
            "/dev/null",
            "--guest-agent",
            "/bin/true",
            "--template-size",
            "2x512",
        ])
        .output()
        .expect("run ih2-sandboxd");
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("one vCPU"), "{err}");
}

/// `--warm-pool`, standby/wake (`POST`/`GET /sandboxes/{id}/standby`), and
/// sized templates (`--template-size 1x512`) all work end-to-end on a
/// `--backend wasm --network` node:
/// - Warm spares are pre-restored, reseeded, and held in `SIGSTOP` standby
///   with pre-accepted `net.sock` streams, served via `GET /pool` with
///   independent RNG seeds and live networking, and refilled in the background.
/// - Standby stops `iu` (`standby: true`) and wakes transparently on `/exec`,
///   on an inbound TCP frame from a peer sandbox on a private network, and
///   before `pause`.
/// - A sized wasm template (`1x512`) restores custom-memory sandboxes cleanly
///   at 512 MiB instead of cold-booting.
#[tokio::test]
async fn wasm_standby_warm_pool_and_sized_templates() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("standby-pool");
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &[
            "--network",
            "--memory-mb",
            "256",
            "--warm-pool",
            "2",
            "--template-size",
            "1x512",
        ],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 30 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            out["stdout"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    };

    // 1. Wait for `--warm-pool 2` to pre-restore and park 2 wasm spares.
    let pool_deadline = Instant::now() + Duration::from_secs(20);
    let pool = loop {
        let body: Value = client
            .get(format!("{base}/pool"))
            .send()
            .await
            .expect("get pool")
            .json()
            .await
            .expect("pool json");
        if body["ready"].as_u64() == Some(2) {
            break body;
        }
        assert!(
            Instant::now() < pool_deadline,
            "warm pool never filled: {body}\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(pool["target"].as_u64(), Some(2), "{pool}");

    // 2. Claim both warm spares on a `--network` node: fast create, fresh RNG,
    //    live networking, and automatic background pool refill.
    let create_req = json!({
        "templateID": "base",
        "timeout": 300,
        "allowInternetAccess": false,
    });
    let t0 = Instant::now();
    let (status, sa) = post("/sandboxes".to_string(), create_req.clone()).await;
    let t_a = t0.elapsed();
    assert_eq!(status, 201, "create a: {sa}\n{}", log());
    let a = sa["sandboxID"].as_str().expect("a").to_string();

    let t1 = Instant::now();
    let (status, sb) = post("/sandboxes".to_string(), create_req).await;
    let t_b = t1.elapsed();
    assert_eq!(status, 201, "create b: {sb}\n{}", log());
    let b = sb["sandboxID"].as_str().expect("b").to_string();
    eprintln!("warm-pool wasm network sandboxes created in {t_a:?} and {t_b:?}");

    let pool_after: Value = client
        .get(format!("{base}/pool"))
        .send()
        .await
        .expect("pool after")
        .json()
        .await
        .expect("pool after json");
    assert!(
        pool_after["handedOut"].as_u64().unwrap_or(0) >= 2,
        "warm pool should have served both creates: {pool_after}\n{}",
        log()
    );

    let rng_a = exec(a.clone(), "od -An -tx1 -N16 /dev/urandom | tr -d ' \\n'").await;
    let rng_b = exec(b.clone(), "od -An -tx1 -N16 /dev/urandom | tr -d ' \\n'").await;
    assert_eq!(rng_a.len(), 32, "rng_a={rng_a:?}");
    assert_eq!(rng_b.len(), 32, "rng_b={rng_b:?}");
    assert_ne!(
        rng_a, rng_b,
        "warm-pool spares must carry independent RNG seeds"
    );

    // 3. Connect both warm-pool sandboxes to a private network and start a TCP
    //    responder inside `a`.
    let (status, net) = post("/networks".to_string(), json!({ "name": "standby-net" })).await;
    assert_eq!(status, 201, "create network: {net}\n{}", log());
    for (id, alias) in [(&a, "srv"), (&b, "cli")] {
        let (status, joined) = post(
            "/networks/standby-net/connect".to_string(),
            json!({ "sandboxID": id, "alias": alias }),
        )
        .await;
        assert!(
            status == 200 || status == 201,
            "connect {alias}: {status} {joined}\n{}",
            log()
        );
    }
    assert_eq!(
        exec(
            a.clone(),
            "setsid sh -c 'while :; do echo awake-from-net | nc -l -p 9000; done' \
             </dev/null >/dev/null 2>&1 & echo serving"
        )
        .await,
        "serving"
    );
    // Warm up once so the listener is bound and DNS/ARP are settled.
    let probe = "i=0; while [ $i -lt 20 ]; do i=$((i+1)); \
                 out=$(nc -w 3 srv 9000 </dev/null 2>/dev/null); \
                 [ -n \"$out\" ] && { echo \"$out\"; exit 0; }; sleep 0.2; done; echo none";
    assert_eq!(
        exec(b.clone(), probe).await,
        "awake-from-net",
        "warm-pool sandboxes must reach each other over private network\n{}",
        log()
    );

    // 4. Standby -> wake on `/exec`.
    //    Note: `a` came from the warm pool, so `wakes` starts at 1 (from pool::take).
    let standby_resp = client
        .post(format!("{base}/sandboxes/{a}/standby"))
        .send()
        .await
        .expect("standby 1");
    assert_eq!(standby_resp.status(), 200, "standby 1\n{}", log());
    let st1: Value = standby_resp.json().await.expect("standby json");
    assert_eq!(st1["standby"].as_bool(), Some(true), "{st1}");
    let wakes_before_exec = st1["wakes"].as_u64().unwrap_or(0);

    let st_get: Value = client
        .get(format!("{base}/sandboxes/{a}/standby"))
        .send()
        .await
        .expect("get standby")
        .json()
        .await
        .expect("get standby json");
    assert_eq!(st_get["standby"].as_bool(), Some(true), "{st_get}");

    assert_eq!(exec(a.clone(), "echo woken-by-exec").await, "woken-by-exec");
    let st_after_exec: Value = client
        .get(format!("{base}/sandboxes/{a}/standby"))
        .send()
        .await
        .expect("get standby after exec")
        .json()
        .await
        .expect("standby after exec json");
    assert_eq!(
        st_after_exec["standby"].as_bool(),
        Some(false),
        "{st_after_exec}"
    );
    assert_eq!(
        st_after_exec["wakes"].as_u64(),
        Some(wakes_before_exec + 1),
        "{st_after_exec}"
    );
    assert!(
        st_after_exec["lastWakeMicros"].as_f64().unwrap_or(0.0) > 0.0,
        "{st_after_exec}"
    );

    // 5. Standby -> wake transparently on an inbound network frame from peer `b`.
    let standby_resp2 = client
        .post(format!("{base}/sandboxes/{a}/standby"))
        .send()
        .await
        .expect("standby 2");
    assert_eq!(standby_resp2.status(), 200, "standby 2\n{}", log());
    let st2: Value = standby_resp2.json().await.expect("standby 2 json");
    assert_eq!(st2["standby"].as_bool(), Some(true), "{st2}");
    let wakes_before_net = st2["wakes"].as_u64().unwrap_or(0);

    assert_eq!(
        exec(b.clone(), probe).await,
        "awake-from-net",
        "inbound peer TCP frame must wake standby wasm sandbox\n{}",
        log()
    );
    let st_after_net: Value = client
        .get(format!("{base}/sandboxes/{a}/standby"))
        .send()
        .await
        .expect("get standby after net")
        .json()
        .await
        .expect("standby after net json");
    assert_eq!(
        st_after_net["standby"].as_bool(),
        Some(false),
        "{st_after_net}"
    );
    assert_eq!(
        st_after_net["wakes"].as_u64(),
        Some(wakes_before_net + 1),
        "{st_after_net}"
    );

    // 6. Standby -> pause -> resume: saving wakes `iu` automatically before
    //    sending the snapshot command to control.sock.
    let standby_resp3 = client
        .post(format!("{base}/sandboxes/{a}/standby"))
        .send()
        .await
        .expect("standby 3");
    assert_eq!(standby_resp3.status(), 200, "standby 3\n{}", log());
    let pause = client
        .post(format!("{base}/sandboxes/{a}/pause"))
        .send()
        .await
        .expect("pause from standby");
    let pause_status = pause.status();
    let pause_body = pause.text().await.unwrap_or_default();
    assert_eq!(
        pause_status,
        204,
        "pause while in standby: {pause_body}\n{}",
        log()
    );
    let resume = client
        .post(format!("{base}/sandboxes/{a}/resume"))
        .json(&json!({ "timeout": 300 }))
        .send()
        .await
        .expect("resume");
    assert_eq!(resume.status(), 201, "resume\n{}", log());
    assert_eq!(exec(a.clone(), "echo after-pause").await, "after-pause");

    // 7. Verify warm pool refilled in the background.
    let refill_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let body: Value = client
            .get(format!("{base}/pool"))
            .send()
            .await
            .expect("get pool refill")
            .json()
            .await
            .expect("pool refill json");
        if body["ready"].as_u64() == Some(2) {
            break;
        }
        assert!(
            Instant::now() < refill_deadline,
            "warm pool did not refill: {body}\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 8. Sized wasm template (`--template-size 1x512`): wait for its image to
    //    finish building and register, then create a 512 MiB sandbox and verify
    //    it restores quickly with ~512 MiB reported by `/proc/meminfo`.
    let sized_deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if log().contains("base@1x512: restored from now on") {
            tokio::time::sleep(Duration::from_millis(25)).await;
            break;
        }
        assert!(
            Instant::now() < sized_deadline,
            "sized wasm template base@1x512 did not build:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let t_big_start = Instant::now();
    let (status, big) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 300,
            "memoryMB": 512,
            "allowInternetAccess": false,
        }),
    )
    .await;
    let t_big = t_big_start.elapsed();
    assert_eq!(status, 201, "create 512MiB: {big}\n{}", log());
    let big_id = big["sandboxID"].as_str().expect("big").to_string();
    eprintln!("sized 512MiB wasm sandbox restored in {t_big:?}");
    let mem_a_kb: u64 = exec(a.clone(), "awk '/^MemTotal:/ {print $2}' /proc/meminfo")
        .await
        .parse()
        .expect("mem_a_kb");
    let mem_big_kb: u64 = exec(
        big_id.clone(),
        "awk '/^MemTotal:/ {print $2}' /proc/meminfo",
    )
    .await
    .parse()
    .expect("mem_big_kb");
    assert!(
        mem_a_kb < 300_000 && mem_big_kb > 400_000,
        "expected 256MiB vs 512MiB guest memory, got a={mem_a_kb}kB big={mem_big_kb}kB"
    );

    for id in [&big_id, &b, &a] {
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// A wasm node builds and runs templates from `linux/arm64` OCI images with no
/// `--guest-kit` and no Docker daemon:
/// - `POST /templates` pulls `linux/arm64` from a multi-arch OCI index,
///   pivots cleanly into the OCI rootfs (zero unkernel initrd pollution),
///   preserves `ENV`/`WORKDIR`/`ENTRYPOINT`/`CMD`, brings up `eth0` DHCP
///   before `pivot_root`, pre-warms `template.iusnap`, and supports pause,
///   resume, and fork.
/// - Shell-free / distroless `linux/arm64` OCI images build and boot cleanly
///   even on `--network` nodes.
/// - Single-manifest `amd64`-only images are cleanly refused with `linux/arm64`.
/// - E2B `fromImage` step builds and Daytona `Dockerfile` `FROM <oci-image>`
///   builds work end-to-end on `--backend wasm`.
#[tokio::test]
async fn wasm_builds_and_runs_oci_image_templates_from_image_and_daytona_dockerfiles() {
    use axum::extract::{Path as AxumPath, State as AxumState};
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::Arc;

    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("oci");
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &[
            "--network",
            "--allow-private-registries",
            "--memory-mb",
            "256",
        ],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({status}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let post = |path: String, body: Value| {
        let request = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = request.send().await.expect("request");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let request = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 30 }));
        async move {
            let out = request
                .send()
                .await
                .expect("exec")
                .json::<Value>()
                .await
                .expect("exec json");
            out["stdout"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    };

    // Extract the genuine aarch64 `/bin/busybox` binary from a short-lived
    // base wasm sandbox via a 9P volume so the test constructs a real
    // `linux/arm64` OCI image with zero external internet dependency.
    let (status, vol) = post("/volumes".to_string(), json!({ "name": "bb-extract" })).await;
    assert_eq!(status, 201, "create extract volume: {vol}\n{}", log());
    let vol_id = vol["volumeID"].as_str().expect("vol_id").to_string();
    let vol_token = vol["token"].as_str().expect("vol_token").to_string();
    let (status, donor) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 120,
            "allowInternetAccess": false,
            "volumeMounts": [{ "name": "bb-extract", "path": "/out" }],
        }),
    )
    .await;
    assert_eq!(status, 201, "create donor: {donor}\n{}", log());
    let donor_id = donor["sandboxID"].as_str().expect("donor").to_string();
    assert_eq!(
        exec(donor_id.clone(), "cp /bin/busybox /out/busybox && echo ok").await,
        "ok"
    );
    let busybox = client
        .get(format!("{base}/volumecontent/{vol_id}/file?path=/busybox"))
        .header("Authorization", format!("Bearer {vol_token}"))
        .send()
        .await
        .expect("download busybox")
        .bytes()
        .await
        .expect("busybox bytes")
        .to_vec();
    assert!(
        busybox.starts_with(b"\x7fELF"),
        "expected ELF busybox, got {} bytes",
        busybox.len()
    );
    let _ = client
        .delete(format!("{base}/sandboxes/{donor_id}"))
        .send()
        .await;

    // Build real OCI blobs + manifests for a local Distribution v2 HTTP registry.
    let sha = |bytes: &[u8]| -> String {
        let h: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{h}")
    };
    let make_layer = |build: &dyn Fn(&mut tar::Builder<GzEncoder<Vec<u8>>>)| -> Vec<u8> {
        let gz = GzEncoder::new(Vec::new(), Compression::fast());
        let mut tar = tar::Builder::new(gz);
        build(&mut tar);
        tar.into_inner().unwrap().finish().unwrap()
    };
    let add_dir = |tar: &mut tar::Builder<GzEncoder<Vec<u8>>>, path: &str| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_cksum();
        tar.append_data(&mut h, path, std::io::empty()).unwrap();
    };
    let add_file =
        |tar: &mut tar::Builder<GzEncoder<Vec<u8>>>, path: &str, mode: u32, data: &[u8]| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_mode(mode);
            h.set_size(data.len() as u64);
            h.set_cksum();
            tar.append_data(&mut h, path, data).unwrap();
        };
    let add_symlink = |tar: &mut tar::Builder<GzEncoder<Vec<u8>>>, path: &str, target: &str| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        h.set_cksum();
        tar.append_link(&mut h, path, target).unwrap();
    };
    let add_hardlink = |tar: &mut tar::Builder<GzEncoder<Vec<u8>>>, path: &str, target: &str| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Link);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_cksum();
        tar.append_link(&mut h, path, target).unwrap();
    };

    let mut manifests: HashMap<(String, String), (String, Vec<u8>)> = HashMap::new();
    let mut blobs: HashMap<String, Vec<u8>> = HashMap::new();

    // Image 1: multi-arch `org/my-alpine:v1` (arm64/v8 + poisoned amd64).
    let alpine_layer = make_layer(&|tar| {
        add_dir(tar, "bin");
        add_dir(tar, "etc");
        add_dir(tar, "app");
        add_file(tar, "bin/busybox", 0o755, &busybox);
        for applet in [
            "sh", "echo", "cat", "ls", "env", "pwd", "mkdir", "awk", "tr", "od", "true", "touch",
            "cp", "rm",
        ] {
            add_symlink(tar, &format!("bin/{applet}"), "busybox");
        }
        add_hardlink(tar, "bin/ash", "bin/busybox");
        add_file(tar, "etc/os-release", 0o644, b"NAME=\"IH2-OCI-Wasm\"\n");
        add_file(tar, "etc/resolv.conf", 0o644, b"nameserver 192.0.2.99\n");
        add_file(tar, "app/banner.txt", 0o644, b"hello-from-oci-layer\n");
    });
    let alpine_layer_digest = sha(&alpine_layer);
    let alpine_cfg = serde_json::to_vec(&json!({
        "architecture": "arm64",
        "os": "linux",
        "config": {
            "Env": ["APP_MODE=from-oci-arm64", "PATH=/bin:/usr/bin"],
            "WorkingDir": "/app",
            "Entrypoint": ["/bin/sh"],
            "Cmd": ["-c", "echo hi"],
        }
    }))
    .unwrap();
    let alpine_cfg_digest = sha(&alpine_cfg);
    let alpine_arm64_manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": { "digest": alpine_cfg_digest, "size": alpine_cfg.len() },
        "layers": [{ "digest": alpine_layer_digest, "size": alpine_layer.len() }],
    }))
    .unwrap();
    let alpine_arm64_digest = sha(&alpine_arm64_manifest);
    let alpine_index = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {
                "digest": "sha256:000000000000000000000000000000000000000000000000000000000000dead",
                "platform": { "os": "linux", "architecture": "amd64" }
            },
            {
                "digest": alpine_arm64_digest,
                "platform": { "os": "linux", "architecture": "arm64", "variant": "v8" }
            }
        ]
    }))
    .unwrap();
    blobs.insert(alpine_layer_digest, alpine_layer);
    blobs.insert(alpine_cfg_digest, alpine_cfg);
    manifests.insert(
        ("org/my-alpine".into(), "v1".into()),
        (
            "application/vnd.oci.image.index.v1+json".into(),
            alpine_index,
        ),
    );
    manifests.insert(
        ("org/my-alpine".into(), alpine_arm64_digest),
        (
            "application/vnd.oci.image.manifest.v1+json".into(),
            alpine_arm64_manifest,
        ),
    );

    // Image 2: shell-free / distroless `org/distroless:v1` (`linux/arm64`).
    let distro_layer = make_layer(&|tar| {
        add_dir(tar, "etc");
        add_file(tar, "etc/marker.txt", 0o644, b"distroless-ok\n");
    });
    let distro_layer_digest = sha(&distro_layer);
    let distro_cfg = serde_json::to_vec(&json!({
        "architecture": "arm64",
        "os": "linux",
        "config": { "Env": ["MODE=distroless"] }
    }))
    .unwrap();
    let distro_cfg_digest = sha(&distro_cfg);
    let distro_manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": { "digest": distro_cfg_digest, "size": distro_cfg.len() },
        "layers": [{ "digest": distro_layer_digest, "size": distro_layer.len() }],
    }))
    .unwrap();
    blobs.insert(distro_layer_digest, distro_layer);
    blobs.insert(distro_cfg_digest, distro_cfg);
    manifests.insert(
        ("org/distroless".into(), "v1".into()),
        (
            "application/vnd.oci.image.manifest.v1+json".into(),
            distro_manifest,
        ),
    );

    // Image 3: single-manifest `amd64`-only `org/amd64-only:v1`.
    let amd_cfg = serde_json::to_vec(&json!({
        "architecture": "amd64",
        "os": "linux",
        "config": {}
    }))
    .unwrap();
    let amd_cfg_digest = sha(&amd_cfg);
    let amd_manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": { "digest": amd_cfg_digest, "size": amd_cfg.len() },
        "layers": [],
    }))
    .unwrap();
    blobs.insert(amd_cfg_digest, amd_cfg);
    manifests.insert(
        ("org/amd64-only".into(), "v1".into()),
        (
            "application/vnd.oci.image.manifest.v1+json".into(),
            amd_manifest,
        ),
    );

    #[derive(Clone)]
    struct RegState {
        manifests: Arc<HashMap<(String, String), (String, Vec<u8>)>>,
        blobs: Arc<HashMap<String, Vec<u8>>>,
    }
    let reg_state = RegState {
        manifests: Arc::new(manifests),
        blobs: Arc::new(blobs),
    };
    let reg_app = axum::Router::new()
        .route(
            "/v2/{org}/{repo}/manifests/{reference}",
            get(
                |AxumState(st): AxumState<RegState>,
                 AxumPath((org, repo, reference)): AxumPath<(String, String, String)>| async move {
                    let key = (format!("{org}/{repo}"), reference);
                    match st.manifests.get(&key) {
                        Some((ct, body)) => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, ct.clone())],
                            body.clone(),
                        )
                            .into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .route(
            "/v2/{org}/{repo}/blobs/{digest}",
            get(
                |AxumState(st): AxumState<RegState>,
                 AxumPath((_org, _repo, digest)): AxumPath<(String, String, String)>| async move {
                    match st.blobs.get(&digest) {
                        Some(body) => (StatusCode::OK, body.clone()).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .with_state(reg_state);
    let reg_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local oci registry");
    let reg_addr = reg_listener.local_addr().expect("reg addr");
    let reg_task = tokio::spawn(async move {
        let _ = axum::serve(reg_listener, reg_app).await;
    });

    let wait_template = |name: &'static str| {
        let client = client.clone();
        let base = base.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let list: Value = client
                    .get(format!("{base}/templates"))
                    .send()
                    .await
                    .expect("list templates")
                    .json()
                    .await
                    .expect("templates json");
                if let Some(entry) = list
                    .as_array()
                    .and_then(|arr| arr.iter().find(|t| t["templateID"].as_str() == Some(name)))
                {
                    let st = entry["buildStatus"].as_str().unwrap_or_default();
                    if st == "ready" || st == "error" {
                        return entry.clone();
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "template {name} did not finish: {list}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };

    // 1. Build multi-arch `org/my-alpine:v1` via POST /templates (picks linux/arm64).
    let alpine_ref = format!("{reg_addr}/org/my-alpine:v1");
    let (status, accepted) = post(
        "/templates".to_string(),
        json!({ "templateID": "oci-alpine", "image": alpine_ref }),
    )
    .await;
    assert_eq!(status, 202, "build oci-alpine: {accepted}\n{}", log());
    let ready = wait_template("oci-alpine").await;
    assert_eq!(
        ready["buildStatus"].as_str(),
        Some("ready"),
        "oci-alpine failed: {ready}\n{}",
        log()
    );

    // Create a sandbox from the OCI wasm template and verify clean pivot_root,
    // ENV, WORKDIR, hardlinks, DHCP resolv.conf, pause/resume, and fork.
    let t0 = Instant::now();
    let (status, s1) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "oci-alpine",
            "timeout": 300,
            "allowInternetAccess": false,
        }),
    )
    .await;
    let t_s1 = t0.elapsed();
    assert_eq!(status, 201, "create oci-alpine sandbox: {s1}\n{}", log());
    eprintln!("OCI wasm template sandbox created in {t_s1:?}");
    let s1_id = s1["sandboxID"].as_str().expect("s1").to_string();

    assert_eq!(
        exec(s1_id.clone(), "cat /etc/os-release").await,
        "NAME=\"IH2-OCI-Wasm\""
    );
    assert_eq!(
        exec(s1_id.clone(), "pwd && cat banner.txt && echo $APP_MODE").await,
        "/app\nhello-from-oci-layer\nfrom-oci-arm64"
    );
    assert_eq!(
        exec(s1_id.clone(), "[ -e /kw ] && echo leaked || echo clean").await,
        "clean",
        "pivot_root must leave zero unkernel initrd files in /"
    );
    assert_eq!(
        exec(s1_id.clone(), "/bin/ash -c 'echo hardlink-ok'").await,
        "hardlink-ok"
    );
    let resolv = exec(s1_id.clone(), "cat /etc/resolv.conf").await;
    assert!(
        !resolv.contains("192.0.2.99") && resolv.contains("10.0.2.3"),
        "expected gateway DHCP resolv.conf, got {resolv:?}"
    );
    let image_json = exec(s1_id.clone(), "cat /etc/ih2/image.json").await;
    assert!(
        image_json.contains("\"/bin/sh\""),
        "expected OCI entrypoint in image.json: {image_json}"
    );

    // Pause, resume, and fork the OCI-backed wasm sandbox.
    assert_eq!(
        exec(s1_id.clone(), "echo kept > /app/state.txt && echo ok").await,
        "ok"
    );
    let pause = client
        .post(format!("{base}/sandboxes/{s1_id}/pause"))
        .send()
        .await
        .expect("pause oci");
    assert_eq!(pause.status(), 204, "pause oci\n{}", log());
    let resume = client
        .post(format!("{base}/sandboxes/{s1_id}/resume"))
        .json(&json!({ "timeout": 300 }))
        .send()
        .await
        .expect("resume oci");
    assert_eq!(resume.status(), 201, "resume oci\n{}", log());
    assert_eq!(exec(s1_id.clone(), "cat /app/state.txt").await, "kept");

    let (status, forks) = post(format!("/sandboxes/{s1_id}/fork"), json!({ "count": 1 })).await;
    assert_eq!(status, 201, "fork oci: {forks}\n{}", log());
    let fork_id = forks[0]["sandbox"]["sandboxID"]
        .as_str()
        .expect("fork_id")
        .to_string();
    assert_eq!(
        exec(fork_id.clone(), "cat /app/state.txt && echo $APP_MODE").await,
        "kept\nfrom-oci-arm64"
    );

    // 2. Build and boot shell-free / distroless `org/distroless:v1` on `--network`.
    let distro_ref = format!("{reg_addr}/org/distroless:v1");
    let (status, accepted) = post(
        "/templates".to_string(),
        json!({ "templateID": "oci-distroless", "image": distro_ref }),
    )
    .await;
    assert_eq!(status, 202, "build distroless: {accepted}\n{}", log());
    let ready_distro = wait_template("oci-distroless").await;
    assert_eq!(
        ready_distro["buildStatus"].as_str(),
        Some("ready"),
        "distroless failed: {ready_distro}\n{}",
        log()
    );
    let (status, d1) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "oci-distroless",
            "timeout": 120,
            "allowInternetAccess": false,
        }),
    )
    .await;
    assert_eq!(status, 201, "create distroless sandbox: {d1}\n{}", log());
    let d1_id = d1["sandboxID"].as_str().expect("d1").to_string();
    let (status, cp) = post(
        format!("/sandboxes/{d1_id}/checkpoints"),
        json!({ "name": "inspect" }),
    )
    .await;
    assert_eq!(status, 201, "checkpoint distroless: {cp}\n{}", log());
    let marker = client
        .get(format!(
            "{base}/sandboxes/{d1_id}/checkpoints/inspect/file?path=/etc/marker.txt"
        ))
        .send()
        .await
        .expect("read distroless marker")
        .text()
        .await
        .expect("marker text");
    assert_eq!(marker, "distroless-ok\n");

    // 3. Single-manifest `amd64`-only image fails cleanly mentioning linux/arm64.
    let amd_ref = format!("{reg_addr}/org/amd64-only:v1");
    let (status, _) = post(
        "/templates".to_string(),
        json!({ "templateID": "wrong-arch", "image": amd_ref }),
    )
    .await;
    assert_eq!(status, 202);
    let failed = wait_template("wrong-arch").await;
    assert_eq!(failed["buildStatus"].as_str(), Some("error"), "{failed}");
    let err = failed["detail"].as_str().unwrap_or_default();
    assert!(
        err.contains("linux/arm64"),
        "expected arm64 error: {failed}"
    );

    // 4. E2B step build with `fromImage` on `--backend wasm`.
    let (status, req_build) = post(
        "/v3/templates".to_string(),
        json!({ "name": "oci-step-app" }),
    )
    .await;
    assert_eq!(status, 202, "request step build: {req_build}\n{}", log());
    let build_id = req_build["buildID"].as_str().expect("buildID").to_string();
    let (status, started) = post(
        format!("/v2/templates/oci-step-app/builds/{build_id}"),
        json!({
            "fromImage": alpine_ref,
            "steps": [
                { "type": "ENV", "args": ["STEP_BAKED", "yes-wasm-oci"] },
                { "type": "RUN", "args": ["echo built-on-oci > /app/step.txt"] },
            ],
        }),
    )
    .await;
    assert!(
        status == 202 || status == 204 || status == 200,
        "start fromImage build: {status} {started}\n{}",
        log()
    );
    let step_deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let st: Value = client
            .get(format!(
                "{base}/templates/oci-step-app/builds/{build_id}/status"
            ))
            .send()
            .await
            .expect("step build status")
            .json()
            .await
            .expect("step build status json");
        match st["status"].as_str() {
            Some("ready") => break,
            Some("error") => panic!("fromImage step build failed: {st}\n{}", log()),
            _ => {}
        }
        assert!(
            Instant::now() < step_deadline,
            "fromImage step build timed out: {st}\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (status, step_sbx) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "oci-step-app",
            "timeout": 120,
            "allowInternetAccess": false,
        }),
    )
    .await;
    assert_eq!(
        status,
        201,
        "create from oci-step-app: {step_sbx}\n{}",
        log()
    );
    let step_sbx_id = step_sbx["sandboxID"]
        .as_str()
        .expect("step_sbx")
        .to_string();
    assert_eq!(
        exec(
            step_sbx_id.clone(),
            "cat /app/banner.txt && cat /app/step.txt && echo $STEP_BAKED"
        )
        .await,
        "hello-from-oci-layer\nbuilt-on-oci\nyes-wasm-oci"
    );

    // 5. Daytona Dockerfile build starting `FROM <oci-image>` on `--backend wasm`.
    let (status, dt) = post(
        "/api/sandbox".to_string(),
        json!({
            "buildInfo": {
                "dockerfileContent": format!("FROM {alpine_ref}\nRUN echo daytona-oci > /app/dt.txt\n"),
            },
            "autoStopInterval": 0,
        }),
    )
    .await;
    assert!(
        status == 200 || status == 201,
        "Daytona OCI Dockerfile build: {status} {dt}\n{}",
        log()
    );
    let dt_id = dt["id"].as_str().expect("daytona id").to_string();
    let dt_exec: Value = client
        .post(format!("{base}/api/toolbox/{dt_id}/process/execute"))
        .json(&json!({ "command": "cat /app/banner.txt && cat /app/dt.txt" }))
        .send()
        .await
        .expect("daytona exec")
        .json()
        .await
        .expect("daytona exec json");
    assert_eq!(
        dt_exec["result"].as_str().unwrap_or_default().trim(),
        "hello-from-oci-layer\ndaytona-oci",
        "{dt_exec}"
    );

    for id in [&dt_id, &step_sbx_id, &d1_id, &fork_id, &s1_id] {
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    }
    reg_task.abort();
    let _ = child.kill();
    let _ = child.wait();
}

/// Long-lived persistent machines on `--backend wasm`:
/// - `POST /machines` from `base` (seeded ext4 `/dev/wda`) and from a pulled
///   `linux/arm64` OCI image template (`POST /templates`)
/// - Refusal of `cpuCount != 1` and firmware `image`
/// - Persistence across `stop`/`start`, `exec`, `files`, `processes`, `runs`,
///   published `ports`, `console` (`GET`/`POST`), and `network` + decisions
/// - Offline disk `snapshots`, `debugfs` file/archive inspection, and `restore`
/// - `PATCH /machines/{name}` resizing `memoryMB` and growing `diskGiB`
/// - `machines::supervise`: auto-restart on guest `reboot -f`, staying stopped
///   on guest `poweroff -f`, and `autostart` across a daemon restart
#[tokio::test]
async fn wasm_machines_persist_resize_snapshot_network_ports_and_supervise() {
    use axum::extract::{Path as AxumPath, State as AxumState};
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::Arc;

    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("machines");
    let machine_dir = scratch.base.join("machines");
    let machine_dir_arg = machine_dir.to_str().expect("utf-8 machine_dir").to_string();
    let pub_port = free_port();
    let pub_range = format!("{pub_port}-{}", pub_port.saturating_add(4));

    let start_daemon = |tag: &str| {
        let extra = [
            "--no-template",
            "--machine-dir",
            machine_dir_arg.as_str(),
            "--machine-ports",
            pub_range.as_str(),
            "--allow-private-registries",
            "--allow-unconfined-e2fs-tools",
        ];
        let api_port = free_port();
        let log_path = scratch.base.join(format!("daemon-{tag}.log"));
        let log_file = std::fs::File::create(&log_path).expect("log file");
        let log_err = log_file.try_clone().expect("clone log file");
        let child = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"))
            .env_remove("IH2_KERNEL")
            .env_remove("IH2_INITRD")
            .env_remove("IH2_CLUSTER_TOKEN")
            .env_remove("IH2_IU")
            .env_remove("IH2_WASM_KERNEL")
            .env_remove("IH2_WASM_AGENTD")
            .arg("--backend")
            .arg("wasm")
            .arg("--wasm-iu")
            .arg(&iu)
            .arg("--wasm-kernel")
            .arg(&kernel)
            .arg("--guest-agent")
            .arg(&agent)
            .arg("--process-dir")
            .arg(scratch.base.join("wasm"))
            .args([
                "--port",
                &api_port.to_string(),
                "--proxy-port",
                &free_port().to_string(),
            ])
            .args(extra)
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .expect("spawn ih2-sandboxd");
        (child, api_port, log_path)
    };

    let client = ih2_tls::http_client_new();
    async fn wait_ready(client: &reqwest::Client, child: &mut Child, base: &str, log_path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                let log = std::fs::read_to_string(log_path).unwrap_or_default();
                panic!("ih2-sandboxd exited early ({status}):\n{log}");
            }
            let ready = client
                .get(format!("{base}/machines"))
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            if ready {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "ih2-sandboxd did not become ready:\n{}",
                std::fs::read_to_string(log_path).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    let (mut child, api_port, log_path) = start_daemon("1");
    let base = format!("http://127.0.0.1:{api_port}");
    wait_ready(&client, &mut child, &base, &log_path).await;
    let log = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();

    let post_json = |base_url: &str, path: &str, body: Value| {
        let req = client.post(format!("{base_url}{path}")).json(&body);
        async move {
            let resp = req.send().await.expect("POST");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec_m = |base_url: &str, name: &str, cmd: &str| {
        let cmd_owned = cmd.to_string();
        let req = client
            .post(format!("{base_url}/machines/{name}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 30 }));
        async move {
            let resp = req.send().await.expect("machine exec");
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.expect("exec json");
            assert_eq!(status, 200, "exec `{cmd_owned}` failed ({status}): {v}");
            assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd_owned}`: {v}");
            v["stdout"].as_str().unwrap_or_default().trim().to_string()
        }
    };

    // 1. Validation refusals: multi-vCPU and firmware disk image.
    let (status, bad_cpu) = post_json(
        &base,
        "/machines",
        json!({ "name": "bad-cpu", "cpuCount": 2, "diskGiB": 1 }),
    )
    .await;
    assert_eq!(status, 400, "multi-vCPU refused: {bad_cpu}");
    assert!(
        bad_cpu.to_string().contains("one vCPU"),
        "clear vCPU message: {bad_cpu}"
    );
    let (status, bad_img) = post_json(
        &base,
        "/machines",
        json!({ "name": "bad-img", "image": "ubuntu.raw" }),
    )
    .await;
    assert_eq!(status, 400, "firmware image refused: {bad_img}");
    assert!(
        bad_img.to_string().contains("firmware"),
        "clear firmware message: {bad_img}"
    );

    // 2. Create and start a persistent `base` wasm machine with egress rules.
    let (status, created) = post_json(
        &base,
        "/machines",
        json!({
            "name": "m1",
            "templateID": "base",
            "memoryMB": 256,
            "diskGiB": 1,
            "autostart": true,
            "restartPolicy": "always",
            "network": {
                "allowInternetAccess": false,
                "allowOut": ["198.51.100.2/32"],
            },
        }),
    )
    .await;
    assert_eq!(
        status,
        201,
        "create wasm machine: {created}\n{}",
        log(&log_path)
    );
    assert_eq!(created["cpuCount"].as_u64(), Some(1), "{created}");
    assert_eq!(created["memoryMB"].as_u64(), Some(256), "{created}");
    assert_eq!(created["diskGiB"].as_u64(), Some(1), "{created}");
    assert_eq!(created["state"].as_str(), Some("running"), "{created}");
    assert_eq!(created["boot"].as_str(), Some("kernel"), "{created}");

    // Root filesystem is ext4 on `/dev/wda`, not RAM.
    let fs_type = exec_m(&base, "m1", "df -T / | tail -n 1").await;
    assert!(
        fs_type.contains("/dev/wda") && fs_type.contains("ext4"),
        "expected /dev/wda ext4 root, got: {fs_type}"
    );

    // 3. Files API, processes, console (summary, tail, input), and runs.
    let put_resp = client
        .put(format!("{base}/machines/m1/files?path=/etc/persist.txt"))
        .body("version-one\n")
        .send()
        .await
        .expect("PUT file");
    assert_eq!(put_resp.status().as_u16(), 204);
    let read_back = client
        .get(format!("{base}/machines/m1/files?path=/etc/persist.txt"))
        .send()
        .await
        .expect("GET file")
        .text()
        .await
        .expect("file text");
    assert_eq!(read_back, "version-one\n");

    let procs: Value = client
        .get(format!("{base}/machines/m1/processes"))
        .send()
        .await
        .expect("processes")
        .json()
        .await
        .expect("processes json");
    assert!(
        procs["processes"].as_array().is_some_and(|a| !a.is_empty()),
        "processes: {procs}"
    );

    let console_summary = client
        .get(format!("{base}/machines/m1/console"))
        .send()
        .await
        .expect("console summary")
        .text()
        .await
        .expect("summary text");
    assert!(!console_summary.is_empty());
    let console_tail = client
        .get(format!("{base}/machines/m1/console?tail=1024"))
        .send()
        .await
        .expect("console tail")
        .text()
        .await
        .expect("tail text");
    assert!(
        console_tail.contains("EXT4-fs") || console_tail.contains("Linux"),
        "expected kernel boot output on console tail, got: {console_tail}"
    );
    let console_in = client
        .post(format!("{base}/machines/m1/console"))
        .body("noop\n")
        .send()
        .await
        .expect("console input");
    assert_eq!(console_in.status().as_u16(), 204);

    // Async run with streaming output.
    let (status, started_run) = post_json(
        &base,
        "/machines/m1/runs",
        json!({ "cmd": "echo run-line-1 && echo run-line-2" }),
    )
    .await;
    assert_eq!(status, 201, "start run: {started_run}");
    let run_id = started_run["runID"].as_u64().expect("runID");
    let run_deadline = Instant::now() + Duration::from_secs(15);
    let finished_run = loop {
        let r: Value = client
            .get(format!("{base}/machines/m1/runs/{run_id}?stdout=0"))
            .send()
            .await
            .expect("get run")
            .json()
            .await
            .expect("run json");
        if r["state"].as_str() == Some("exited") {
            break r;
        }
        assert!(Instant::now() < run_deadline, "run did not finish: {r}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(finished_run["exitCode"].as_i64(), Some(0));
    assert!(
        finished_run["stdout"]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("run-line-2"),
        "run stdout: {finished_run}"
    );

    // 4. Machine egress gateway: eth0 configured by DHCP, blocked TCP & DNS
    //    egress refused and recorded in `/network/decisions`.
    let net_cfg = exec_m(
        &base,
        "m1",
        "ip -4 addr show eth0; ip route; cat /etc/resolv.conf",
    )
    .await;
    assert!(net_cfg.contains("inet 10.0.2.15/24"), "{net_cfg}");
    assert!(net_cfg.contains("default via 10.0.2.2"), "{net_cfg}");
    assert!(net_cfg.contains("nameserver 10.0.2.3"), "{net_cfg}");

    let _ = client
        .post(format!("{base}/machines/m1/exec"))
        .json(&json!({
            "cmd": "wget -T 3 -qO- http://198.51.100.1/ || true; wget -T 3 -qO- http://example.com/ || true",
            "timeout_secs": 15,
        }))
        .send()
        .await
        .expect("blocked egress");
    let decisions: Value = client
        .get(format!("{base}/machines/m1/network/decisions"))
        .send()
        .await
        .expect("decisions")
        .json()
        .await
        .expect("decisions json");
    let logged = |kind: &str, what: &str| {
        decisions["decisions"].as_array().is_some_and(|all| {
            all.iter().any(|d| {
                d["kind"] == kind
                    && d["verdict"] == "deny"
                    && (d["destination"]
                        .as_str()
                        .is_some_and(|s| s.starts_with(what))
                        || d["name"] == what)
            })
        })
    };
    assert!(logged("tcp", "198.51.100.1:80"), "{decisions}");
    assert!(logged("dns", "example.com"), "{decisions}");

    // 5. Published TCP port reaches a listener inside the wasm machine.
    let (status, _) = post_json(
        &base,
        "/machines/m1/runs",
        json!({
            "cmd": "busybox nc -lk -p 18080 -e /bin/sh -c 'printf \"HTTP/1.1 200 OK\\r\\nContent-Length: 9\\r\\n\\r\\nport-pong\"'",
        }),
    )
    .await;
    assert_eq!(status, 201);
    let (status, pub_info) = post_json(
        &base,
        "/machines/m1/ports",
        json!({ "guestPort": 18080, "hostPort": pub_port }),
    )
    .await;
    assert_eq!(status, 201, "publish port: {pub_info}");
    let port_deadline = Instant::now() + Duration::from_secs(10);
    let port_body = loop {
        match client
            .get(format!("http://127.0.0.1:{pub_port}/"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                break resp.text().await.unwrap_or_default();
            }
            _ => {}
        }
        assert!(
            Instant::now() < port_deadline,
            "published port never answered"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(port_body, "port-pong");

    // 6. Stop + Start preserves root disk files.
    let (status, stopped) = post_json(&base, "/machines/m1/stop", json!({})).await;
    assert_eq!(status, 200, "stop m1: {stopped}");
    assert_eq!(stopped["state"].as_str(), Some("stopped"));

    let (status, started) = post_json(&base, "/machines/m1/start", json!({})).await;
    assert_eq!(status, 200, "start m1: {started}\n{}", log(&log_path));
    assert_eq!(started["state"].as_str(), Some("running"));
    assert_eq!(
        exec_m(&base, "m1", "cat /etc/persist.txt").await,
        "version-one"
    );

    // 7. Offline disk snapshot, `debugfs` file/archive inspection, and restore.
    let (status, _) = post_json(&base, "/machines/m1/stop", json!({})).await;
    assert_eq!(status, 200);
    let (status, snap) = post_json(&base, "/machines/m1/snapshots", json!({ "name": "v1" })).await;
    assert_eq!(status, 201, "snapshot m1: {snap}\n{}", log(&log_path));
    let snap_id = snap["snapshotID"].as_str().expect("snapshotID").to_string();

    let snap_file = client
        .get(format!(
            "{base}/machines/m1/snapshots/{snap_id}/file?path=/etc/persist.txt"
        ))
        .send()
        .await
        .expect("snapshot file");
    assert_eq!(snap_file.status().as_u16(), 200, "{}", log(&log_path));
    assert_eq!(snap_file.text().await.expect("snap text"), "version-one\n");

    let snap_list: Value = client
        .get(format!(
            "{base}/machines/m1/snapshots/{snap_id}/files?path=/etc"
        ))
        .send()
        .await
        .expect("snapshot files")
        .json()
        .await
        .expect("snapshot files json");
    assert!(
        snap_list["entries"]
            .as_array()
            .is_some_and(|e| e.iter().any(|x| x["name"].as_str() == Some("persist.txt"))),
        "snapshot listing: {snap_list}"
    );

    let snap_archive = client
        .get(format!(
            "{base}/machines/m1/snapshots/{snap_id}/archive?path=/etc"
        ))
        .send()
        .await
        .expect("snapshot archive");
    assert_eq!(snap_archive.status().as_u16(), 200);
    assert!(!snap_archive
        .bytes()
        .await
        .expect("archive bytes")
        .is_empty());

    // Mutate file, stop, restore snapshot, start, confirm rollback.
    let (status, _) = post_json(&base, "/machines/m1/start", json!({})).await;
    assert_eq!(status, 200);
    let _ = exec_m(&base, "m1", "echo mutated > /etc/persist.txt").await;
    assert_eq!(exec_m(&base, "m1", "cat /etc/persist.txt").await, "mutated");
    let (status, _) = post_json(&base, "/machines/m1/stop", json!({})).await;
    assert_eq!(status, 200);
    let (status, restored) = post_json(
        &base,
        &format!("/machines/m1/snapshots/{snap_id}/restore"),
        json!({}),
    )
    .await;
    assert_eq!(status, 200, "restore snapshot: {restored}");

    // 8. PATCH resize while stopped: refuses `cpuCount: 2`, grows `diskGiB`
    //    and raises `memoryMB`.
    let patch_bad = client
        .patch(format!("{base}/machines/m1"))
        .json(&json!({ "cpuCount": 2 }))
        .send()
        .await
        .expect("patch bad cpu");
    assert_eq!(patch_bad.status().as_u16(), 400);

    let patch_ok = client
        .patch(format!("{base}/machines/m1"))
        .json(&json!({ "memoryMB": 384, "diskGiB": 2 }))
        .send()
        .await
        .expect("patch resize");
    assert_eq!(patch_ok.status().as_u16(), 200, "{}", log(&log_path));
    let resized: Value = patch_ok.json().await.expect("resized json");
    assert_eq!(resized["memoryMB"].as_u64(), Some(384));
    assert_eq!(resized["diskGiB"].as_u64(), Some(2));

    let (status, _) = post_json(&base, "/machines/m1/start", json!({})).await;
    assert_eq!(status, 200);
    // Snapshot restore reverted `/etc/persist.txt` AND `resize2fs` grew `/`.
    assert_eq!(
        exec_m(&base, "m1", "cat /etc/persist.txt").await,
        "version-one"
    );
    let df_kb: u64 = exec_m(&base, "m1", "df -k / | tail -n 1 | awk '{print $2}'")
        .await
        .parse()
        .expect("df kb");
    assert!(
        df_kb > 1_500_000,
        "expected grown ~2 GiB ext4 root (>1.5 GiB), got {df_kb} KiB"
    );
    let mem_kb: u64 = exec_m(&base, "m1", "awk '/MemTotal/{print $2}' /proc/meminfo")
        .await
        .parse()
        .expect("meminfo kb");
    assert!(
        mem_kb > 300_000,
        "expected ~384 MiB MemTotal (>300 MiB), got {mem_kb} KiB"
    );

    // 9. `supervise`: guest `reboot -f` restarts automatically under
    //    `restartPolicy: always`, while guest `poweroff -f` stays stopped.
    let before_reboot: Value = client
        .get(format!("{base}/machines/m1"))
        .send()
        .await
        .expect("get m1")
        .json()
        .await
        .expect("m1 json");
    let before_started = before_reboot["startedAt"].as_u64().expect("startedAt");
    let _ = client
        .post(format!("{base}/machines/m1/runs"))
        .json(&json!({ "cmd": "sleep 0.1 && /bin/busybox reboot -f" }))
        .send()
        .await
        .expect("trigger reboot");
    let reboot_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let cur: Value = client
            .get(format!("{base}/machines/m1"))
            .send()
            .await
            .expect("poll reboot")
            .json()
            .await
            .expect("poll reboot json");
        if cur["state"].as_str() == Some("running")
            && cur["startedAt"].as_u64().unwrap_or(0) > before_started
        {
            break;
        }
        assert!(
            Instant::now() < reboot_deadline,
            "supervise did not restart machine after reboot: {cur}\n{}",
            log(&log_path)
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert_eq!(
        exec_m(&base, "m1", "cat /etc/persist.txt").await,
        "version-one"
    );

    let _ = client
        .post(format!("{base}/machines/m1/runs"))
        .json(&json!({ "cmd": "sleep 0.1 && /bin/busybox poweroff -f" }))
        .send()
        .await
        .expect("trigger poweroff");
    let po_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let cur: Value = client
            .get(format!("{base}/machines/m1"))
            .send()
            .await
            .expect("poll poweroff")
            .json()
            .await
            .expect("poll poweroff json");
        if cur["state"].as_str() == Some("stopped")
            && cur["desiredState"].as_str() == Some("stopped")
        {
            break;
        }
        assert!(
            Instant::now() < po_deadline,
            "supervise did not leave powered-off machine stopped: {cur}\n{}",
            log(&log_path)
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Start `m1` again before testing daemon restart `autostart` and also
    // grab `/bin/busybox` from it to build a real `linux/arm64` OCI image.
    let (status, _) = post_json(&base, "/machines/m1/start", json!({})).await;
    assert_eq!(status, 200);
    let busybox = client
        .get(format!("{base}/machines/m1/files?path=/bin/busybox"))
        .send()
        .await
        .expect("read busybox")
        .bytes()
        .await
        .expect("busybox bytes")
        .to_vec();
    assert!(busybox.starts_with(b"\x7fELF"));

    // 10. Daemon restart + `autostart: true`: kill daemon 1, boot daemon 2 on
    //     the same `--machine-dir`, and confirm `m1` restarts automatically.
    let _ = child.kill();
    let _ = child.wait();
    let (mut child2, api_port2, log_path2) = start_daemon("2");
    let base2 = format!("http://127.0.0.1:{api_port2}");
    wait_ready(&client, &mut child2, &base2, &log_path2).await;

    let auto_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let cur: Value = client
            .get(format!("{base2}/machines/m1"))
            .send()
            .await
            .expect("poll autostart")
            .json()
            .await
            .expect("autostart json");
        if cur["state"].as_str() == Some("running") {
            break;
        }
        assert!(
            Instant::now() < auto_deadline,
            "autostart did not bring m1 back after daemon restart: {cur}\n{}",
            log(&log_path2)
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert_eq!(
        exec_m(&base2, "m1", "cat /etc/persist.txt").await,
        "version-one"
    );
    // Run history persisted across daemon restart.
    let kept_runs: Value = client
        .get(format!("{base2}/machines/m1/runs"))
        .send()
        .await
        .expect("list runs")
        .json()
        .await
        .expect("runs json");
    assert!(
        kept_runs
            .as_array()
            .is_some_and(|a| a.iter().any(|r| r["runID"].as_u64() == Some(run_id))),
        "expected run {run_id} kept across daemon restart: {kept_runs}"
    );

    // 11. Machine created from a real `linux/arm64` OCI image template.
    let sha = |bytes: &[u8]| -> String {
        let h: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{h}")
    };
    let gz = GzEncoder::new(Vec::new(), Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for dir in ["bin", "app", "etc"] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_cksum();
        tar.append_data(&mut h, dir, std::io::empty()).unwrap();
    }
    {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0o755);
        h.set_size(busybox.len() as u64);
        h.set_cksum();
        tar.append_data(&mut h, "bin/busybox", busybox.as_slice())
            .unwrap();
    }
    // Hardlink `bin/sh` -> `bin/busybox` to verify hardlink extraction into ext4.
    {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Link);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_cksum();
        tar.append_link(&mut h, "bin/sh", "bin/busybox").unwrap();
    }
    for applet in ["cat", "echo", "mkdir", "mount", "sync", "df", "pwd", "env"] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        h.set_cksum();
        tar.append_link(&mut h, format!("bin/{applet}"), "busybox")
            .unwrap();
    }
    {
        let banner = b"oci-machine-banner\n";
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0o644);
        h.set_size(banner.len() as u64);
        h.set_cksum();
        tar.append_data(&mut h, "app/banner.txt", &banner[..])
            .unwrap();
    }
    let layer = tar.into_inner().unwrap().finish().unwrap();
    let layer_digest = sha(&layer);
    let cfg = serde_json::to_vec(&json!({
        "architecture": "arm64",
        "os": "linux",
        "config": {
            "Env": ["PATH=/bin", "OCI_MACHINE_ENV=persistent"],
            "WorkingDir": "/app",
        },
        "rootfs": { "type": "layers", "diff_ids": [layer_digest] },
    }))
    .unwrap();
    let cfg_digest = sha(&cfg);
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": cfg_digest,
            "size": cfg.len(),
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
            "digest": layer_digest,
            "size": layer.len(),
        }],
    }))
    .unwrap();

    #[derive(Clone)]
    struct Reg {
        blobs: Arc<HashMap<String, Vec<u8>>>,
        manifest: Arc<Vec<u8>>,
    }
    let mut blobs = HashMap::new();
    blobs.insert(cfg_digest, cfg);
    blobs.insert(layer_digest, layer);
    let reg_state = Reg {
        blobs: Arc::new(blobs),
        manifest: Arc::new(manifest),
    };
    let reg_app = axum::Router::new()
        .route(
            "/v2/{ns}/{name}/manifests/{reference}",
            get(|AxumState(s): AxumState<Reg>| async move {
                (
                    [(
                        header::CONTENT_TYPE,
                        "application/vnd.oci.image.manifest.v1+json",
                    )],
                    (*s.manifest).clone(),
                )
                    .into_response()
            }),
        )
        .route(
            "/v2/{ns}/{name}/blobs/{digest}",
            get(
                |AxumState(s): AxumState<Reg>,
                 AxumPath((_, _, digest)): AxumPath<(String, String, String)>| async move {
                    match s.blobs.get(&digest) {
                        Some(b) => (StatusCode::OK, b.clone()).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .with_state(reg_state);
    let reg_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind oci reg");
    let reg_addr = reg_listener.local_addr().expect("reg addr");
    let reg_task = tokio::spawn(async move {
        let _ = axum::serve(reg_listener, reg_app).await;
    });

    let (status, accepted) = post_json(
        &base2,
        "/templates",
        json!({
            "templateID": "oci-machine-tpl",
            "image": format!("{reg_addr}/org/app:v1"),
        }),
    )
    .await;
    assert_eq!(status, 202, "pull oci tpl: {accepted}\n{}", log(&log_path2));
    let tpl_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list: Vec<Value> = client
            .get(format!("{base2}/templates"))
            .send()
            .await
            .expect("templates")
            .json()
            .await
            .expect("templates json");
        if let Some(t) = list
            .iter()
            .find(|t| t["templateID"].as_str() == Some("oci-machine-tpl"))
        {
            match t["buildStatus"].as_str() {
                Some("ready") => break,
                Some("error") => panic!("oci template failed: {t}\n{}", log(&log_path2)),
                _ => {}
            }
        }
        assert!(Instant::now() < tpl_deadline, "oci template timed out");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let (status, oci_m) = post_json(
        &base2,
        "/machines",
        json!({
            "name": "oci-m1",
            "templateID": "oci-machine-tpl",
            "memoryMB": 256,
            "diskGiB": 1,
        }),
    )
    .await;
    assert_eq!(
        status,
        201,
        "create oci wasm machine: {oci_m}\n{}",
        log(&log_path2)
    );
    assert_eq!(
        exec_m(
            &base2,
            "oci-m1",
            "pwd && cat /app/banner.txt && echo $OCI_MACHINE_ENV"
        )
        .await,
        "/app\noci-machine-banner\npersistent"
    );
    let _ = exec_m(&base2, "oci-m1", "echo kept-on-oci-disk > /app/kept.txt").await;
    let (status, _) = post_json(&base2, "/machines/oci-m1/stop", json!({})).await;
    assert_eq!(status, 200);
    let (status, oci_snap) = post_json(
        &base2,
        "/machines/oci-m1/snapshots",
        json!({ "name": "oci-v1" }),
    )
    .await;
    assert_eq!(status, 201, "oci machine snapshot: {oci_snap}");
    let oci_snap_id = oci_snap["snapshotID"].as_str().expect("oci snap id");
    let kept_offline = client
        .get(format!(
            "{base2}/machines/oci-m1/snapshots/{oci_snap_id}/file?path=/app/kept.txt"
        ))
        .send()
        .await
        .expect("oci snap file")
        .text()
        .await
        .expect("oci snap text");
    assert_eq!(kept_offline, "kept-on-oci-disk\n");

    let (status, _) = post_json(&base2, "/machines/oci-m1/start", json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(
        exec_m(&base2, "oci-m1", "cat /app/kept.txt").await,
        "kept-on-oci-disk"
    );

    // Clean stop and delete of both machines.
    for name in ["oci-m1", "m1"] {
        let (status, _) = post_json(&base2, &format!("/machines/{name}/stop"), json!({})).await;
        assert_eq!(status, 200);
        let del = client
            .delete(format!("{base2}/machines/{name}"))
            .send()
            .await
            .expect("delete machine");
        assert_eq!(del.status().as_u16(), 204);
    }
    let remaining: Vec<Value> = client
        .get(format!("{base2}/machines"))
        .send()
        .await
        .expect("list final machines")
        .json()
        .await
        .expect("final machines json");
    assert!(remaining.is_empty(), "expected 0 machines: {remaining:?}");

    reg_task.abort();
    let _ = child2.kill();
    let _ = child2.wait();
}

#[test]
fn a_non_wasm_node_refuses_require_wasm_confinement_at_startup() {
    let output = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"))
        .env_remove("IH2_KERNEL")
        .env_remove("IH2_INITRD")
        .args(["--backend", "vm", "--require-wasm-confinement"])
        .output()
        .expect("run ih2-sandboxd");
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("--require-wasm-confinement requires --backend wasm"),
        "{err}"
    );
}

/// Strict host-process confinement (`--require-wasm-confinement`) on
/// `--backend wasm`:
/// - `iu` runs with `NoNewPrivs: 1`, `RLIMIT_CORE = 0`, scrubbed environment
///   (daemon canary secret absent from `/proc/<iu_pid>/environ`), read-only
///   `IU_CACHE`, and Landlock FS/TCP/scope restrictions
/// - Snapshot staging inside per-sandbox `run_dir` keeps pause/resume, fork,
///   and checkpoints working while `iu` has zero write access to shared dirs
/// - `POST /sandboxes/{id}/resize` refuses `cpuCount != 1` (400) and succeeds
///   for `memoryMB` changes
#[tokio::test]
async fn wasm_confinement_hardens_iu_processes_and_resize_enforces_one_vcpu() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let status = ih2_agent::wasm_jail::probe();
    let scratch = Scratch::new("confine");
    let api_port = free_port();
    let log_path = scratch.base.join("daemon.log");
    let log_file = std::fs::File::create(&log_path).expect("log file");
    let log_err = log_file.try_clone().expect("clone log file");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"));
    cmd.env_remove("IH2_KERNEL")
        .env_remove("IH2_INITRD")
        .env_remove("IH2_CLUSTER_TOKEN")
        .env_remove("IH2_IU")
        .env_remove("IH2_WASM_KERNEL")
        .env_remove("IH2_WASM_AGENTD")
        .env("IH2_CONFINEMENT_CANARY", "do-not-leak-into-iu")
        .arg("--backend")
        .arg("wasm")
        .arg("--wasm-iu")
        .arg(&iu)
        .arg("--wasm-kernel")
        .arg(&kernel)
        .arg("--guest-agent")
        .arg(&agent)
        .arg("--process-dir")
        .arg(scratch.base.join("wasm"))
        .args([
            "--port",
            &api_port.to_string(),
            "--proxy-port",
            &free_port().to_string(),
            "--memory-mb",
            "256",
            "--network",
        ]);
    if status.landlock_abi.is_some() {
        cmd.arg("--require-wasm-confinement");
    }
    let mut child = cmd
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()
        .expect("spawn ih2-sandboxd");
    let daemon_pid = child.id();
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(exited) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({exited}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    if status.landlock_abi.is_some() {
        assert!(
            log().contains("host confinement: Landlock ABI"),
            "expected Landlock confinement in startup banner:\n{}",
            log()
        );
    }
    if status.seccomp {
        assert!(
            log().contains("seccomp(unix-only-sockets)"),
            "expected seccomp confinement in startup banner:\n{}",
            log()
        );
    }

    // Create a sandbox and inspect the live `iu` child process from `/proc`.
    let created: Value = client
        .post(format!("{base}/sandboxes"))
        .json(&json!({
            "templateID": "base",
            "timeout": 120,
            "allowInternetAccess": false,
        }))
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

    // Locate the direct `iu` child of `ih2-sandboxd` in `/proc`.
    let mut iu_pids = Vec::new();
    for entry in std::fs::read_dir("/proc").expect("read /proc").flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name
            .to_str()
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        let status_txt = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        let ppid = status_txt
            .lines()
            .find_map(|l| l.strip_prefix("PPid:\t"))
            .and_then(|v| v.trim().parse::<u32>().ok());
        if ppid == Some(daemon_pid) {
            iu_pids.push((pid_str.to_string(), status_txt));
        }
    }
    assert!(
        !iu_pids.is_empty(),
        "expected a live child iu process under daemon pid {daemon_pid}\n{}",
        log()
    );
    for (pid, status_txt) in &iu_pids {
        assert!(
            status_txt.contains("NoNewPrivs:\t1"),
            "iu pid {pid} must have NoNewPrivs=1:\n{status_txt}"
        );
        if status.seccomp {
            assert!(
                status_txt.contains("Seccomp:\t2"),
                "iu pid {pid} must have Seccomp=2 (filter mode):\n{status_txt}"
            );
        }
        let env_bytes = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        let env_text = String::from_utf8_lossy(&env_bytes);
        assert!(
            !env_text.contains("IH2_CONFINEMENT_CANARY"),
            "daemon secret env leaked into iu pid {pid}: {env_text}"
        );
        assert!(
            !env_text.contains("do-not-leak-into-iu"),
            "daemon secret value leaked into iu pid {pid}: {env_text}"
        );
        let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap_or_default();
        let core_line = limits
            .lines()
            .find(|l| l.starts_with("Max core file size"))
            .unwrap_or_default();
        assert!(
            core_line.contains(" 0 ") && core_line.contains("bytes"),
            "iu pid {pid} must have RLIMIT_CORE=0, got: {core_line}"
        );
    }

    // Verify staged snapshot saves work under strict confinement (pause/resume,
    // checkpoint/restore, and fork).
    let exec = |sbx: &str, cmd_str: &str| {
        let req = client
            .post(format!("{base}/sandboxes/{sbx}/exec"))
            .json(&json!({ "cmd": cmd_str, "timeout_secs": 30 }));
        async move {
            let v: Value = req
                .send()
                .await
                .expect("exec")
                .json()
                .await
                .expect("exec json");
            v["stdout"].as_str().unwrap_or_default().trim().to_string()
        }
    };
    assert_eq!(
        exec(&id, "echo confined-ok > /tmp/c.txt && cat /tmp/c.txt").await,
        "confined-ok"
    );
    let pause = client
        .post(format!("{base}/sandboxes/{id}/pause"))
        .send()
        .await
        .expect("pause");
    assert_eq!(pause.status().as_u16(), 204, "{}", log());
    let resume = client
        .post(format!("{base}/sandboxes/{id}/resume"))
        .send()
        .await
        .expect("resume");
    assert_eq!(resume.status().as_u16(), 201, "{}", log());
    assert_eq!(exec(&id, "cat /tmp/c.txt").await, "confined-ok");

    let cp = client
        .post(format!("{base}/sandboxes/{id}/checkpoints"))
        .json(&json!({ "name": "cp1" }))
        .send()
        .await
        .expect("checkpoint");
    assert_eq!(cp.status().as_u16(), 201, "{}", log());
    let fork_resp = client
        .post(format!("{base}/sandboxes/{id}/fork"))
        .json(&json!({ "count": 1 }))
        .send()
        .await
        .expect("fork");
    assert_eq!(fork_resp.status().as_u16(), 201, "{}", log());
    let fork_json: Value = fork_resp.json().await.expect("fork json");
    let fork_id = fork_json[0]["sandbox"]["sandboxID"]
        .as_str()
        .expect("fork_id")
        .to_string();
    assert_eq!(exec(&fork_id, "cat /tmp/c.txt").await, "confined-ok");

    // `POST /sandboxes/{id}/resize`: refuses `cpuCount != 1`, accepts new `memoryMB`.
    let bad_resize = client
        .post(format!("{base}/sandboxes/{id}/resize"))
        .json(&json!({ "cpuCount": 2 }))
        .send()
        .await
        .expect("bad resize");
    assert_eq!(bad_resize.status().as_u16(), 400);
    let bad_body = bad_resize.text().await.unwrap_or_default();
    assert!(
        bad_body.contains("one vCPU"),
        "expected vCPU refusal: {bad_body}"
    );

    let ok_resize = client
        .post(format!("{base}/sandboxes/{id}/resize"))
        .json(&json!({ "memoryMB": 384 }))
        .send()
        .await
        .expect("ok resize");
    assert_eq!(ok_resize.status().as_u16(), 200, "{}", log());
    let resized_json: Value = ok_resize.json().await.expect("resized json");
    assert_eq!(resized_json["resized"].as_bool(), Some(true));
    assert_eq!(resized_json["memoryMB"].as_u64(), Some(384));
    let mem_kb: u64 = exec(&id, "awk '/MemTotal/{print $2}' /proc/meminfo")
        .await
        .parse()
        .expect("meminfo kb");
    assert!(
        mem_kb > 300_000,
        "expected ~384 MiB MemTotal after resize, got {mem_kb} KiB"
    );

    for sbx in [&fork_id, &id] {
        let _ = client
            .delete(format!("{base}/sandboxes/{sbx}"))
            .send()
            .await;
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Resizing on resume and fork (`memoryMB`) on `--backend wasm`:
/// - `POST /sandboxes/{id}/fork` with a new `memoryMB` (with and without a
///   `diskMount`) boots forks at the requested size carrying copied disks,
///   9P `volumeMounts`, `envVars`, and gateway `network`, while refusing
///   `cpuCount != 1` (400)
/// - `POST /sandboxes/{id}/resume` with a new `memoryMB` boots at the new size
///   carrying the sandbox's `diskMount`, 9P `volumeMounts`, `envVars`, and
///   gateway `network`, while refusing `cpuCount != 1` (400)
/// - A sandbox created from a memory-only named wasm snapshot refuses resized
///   fork/resume cleanly (400)
#[tokio::test]
async fn wasm_resizes_on_resume_and_fork_keeping_disks_volumes_env_and_network() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("resize-rf");
    let disk_dir = scratch.base.join("disks");
    let vol_dir = scratch.base.join("volumes");
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &[
            "--network",
            "--memory-mb",
            "256",
            "--disk-dir",
            disk_dir.to_str().expect("disk_dir"),
            "--volume-dir",
            vol_dir.to_str().expect("vol_dir"),
        ],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(exited) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({exited}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let post = |path: String, body: Value| {
        let req = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = req.send().await.expect("POST");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let cmd_owned = cmd.to_string();
        let req = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 30 }));
        async move {
            let resp = req.send().await.expect("exec");
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.expect("exec json");
            assert_eq!(status, 200, "exec `{cmd_owned}` ({status}): {v}");
            assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd_owned}`: {v}");
            v["stdout"].as_str().unwrap_or_default().trim().to_string()
        }
    };

    // Provision a disk and a 9P volume.
    let (status, disk) = post(
        "/disks".to_string(),
        json!({ "name": "rf-disk", "sizeMiB": 64 }),
    )
    .await;
    assert_eq!(status, 201, "create disk: {disk}\n{}", log());
    let (status, vol) = post("/volumes".to_string(), json!({ "name": "rf-vol" })).await;
    assert_eq!(status, 201, "create volume: {vol}\n{}", log());

    // 1. Source sandbox at 256 MiB with diskMount, volumeMounts, envVars, and network.
    let (status, src) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 180,
            "allowInternetAccess": false,
            "diskMount": { "name": "rf-disk", "path": "/data" },
            "volumeMounts": [{ "name": "rf-vol", "path": "/shared" }],
            "envVars": { "KEEP_ME": "across-resize" },
        }),
    )
    .await;
    assert_eq!(status, 201, "create source: {src}\n{}", log());
    let src_id = src["sandboxID"].as_str().expect("src_id").to_string();
    assert_eq!(
        exec(
            src_id.clone(),
            "echo disk-v1 > /data/disk.txt && echo vol-v1 > /shared/vol.txt && echo $KEEP_ME"
        )
        .await,
        "across-resize"
    );

    // Multi-vCPU resized fork is refused (400).
    let (status, bad_fork) = post(
        format!("/sandboxes/{src_id}/fork"),
        json!({ "count": 1, "cpuCount": 2, "memoryMB": 384 }),
    )
    .await;
    assert_eq!(status, 400, "multi-vCPU fork refused: {bad_fork}");

    // 2. Resized fork WITH disk at 384 MiB keeps copied disk, shared volume,
    //    envVars, and eth0 gateway, while source stays alive and diverges cleanly.
    let (status, forks) = post(
        format!("/sandboxes/{src_id}/fork"),
        json!({ "count": 1, "memoryMB": 384 }),
    )
    .await;
    assert_eq!(status, 201, "resized fork with disk: {forks}\n{}", log());
    let fork_id = forks[0]["sandbox"]["sandboxID"]
        .as_str()
        .expect("fork_id")
        .to_string();
    let fork_mem: u64 = exec(fork_id.clone(), "awk '/MemTotal/{print $2}' /proc/meminfo")
        .await
        .parse()
        .expect("fork mem");
    assert!(
        fork_mem > 300_000,
        "expected ~384 MiB MemTotal in resized fork, got {fork_mem} KiB"
    );
    assert_eq!(
        exec(
            fork_id.clone(),
            "cat /data/disk.txt && cat /shared/vol.txt && echo $KEEP_ME"
        )
        .await,
        "disk-v1\nvol-v1\nacross-resize"
    );
    let fork_net = exec(fork_id.clone(), "ip -4 addr show eth0").await;
    assert!(fork_net.contains("10.0.2.15/24"), "{fork_net}");
    // Divergent disk write on fork does not touch source's disk.
    let _ = exec(fork_id.clone(), "echo fork-only > /data/disk.txt").await;
    assert_eq!(exec(src_id.clone(), "cat /data/disk.txt").await, "disk-v1");
    assert_eq!(exec(src_id.clone(), "cat /shared/vol.txt").await, "vol-v1");

    // 3. Pause source and test resized resume (with disk, volume, envVars, network).
    //    Write an unsynced marker before pause to verify disk durability.
    let _ = exec(src_id.clone(), "echo before-pause > /data/pause.txt").await;
    let pause = client
        .post(format!("{base}/sandboxes/{src_id}/pause"))
        .send()
        .await
        .expect("pause");
    assert_eq!(pause.status().as_u16(), 204, "{}", log());

    // Multi-vCPU resized resume is refused (400) and leaves sandbox paused.
    let (status, bad_resume) = post(
        format!("/sandboxes/{src_id}/resume"),
        json!({ "cpuCount": 2, "memoryMB": 384 }),
    )
    .await;
    assert_eq!(status, 400, "multi-vCPU resume refused: {bad_resume}");

    let (status, resumed) = post(
        format!("/sandboxes/{src_id}/resume"),
        json!({ "memoryMB": 384 }),
    )
    .await;
    assert_eq!(status, 201, "resized resume: {resumed}\n{}", log());
    let resumed_mem: u64 = exec(src_id.clone(), "awk '/MemTotal/{print $2}' /proc/meminfo")
        .await
        .parse()
        .expect("resumed mem");
    assert!(
        resumed_mem > 300_000,
        "expected ~384 MiB MemTotal after resized resume, got {resumed_mem} KiB"
    );
    assert_eq!(
        exec(
            src_id.clone(),
            "cat /data/disk.txt && cat /data/pause.txt && cat /shared/vol.txt && echo $KEEP_ME"
        )
        .await,
        "disk-v1\nbefore-pause\nvol-v1\nacross-resize"
    );
    let resumed_net = exec(src_id.clone(), "ip -4 addr show eth0").await;
    assert!(resumed_net.contains("10.0.2.15/24"), "{resumed_net}");

    // 4. Resized fork WITHOUT disk (zero source pause) + named snapshot refusal.
    let (status, plain) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 180,
            "allowInternetAccess": false,
            "volumeMounts": [{ "name": "rf-vol", "path": "/shared" }],
            "envVars": { "PLAIN_ENV": "kept-no-disk" },
        }),
    )
    .await;
    assert_eq!(status, 201, "create plain: {plain}\n{}", log());
    let plain_id = plain["sandboxID"].as_str().expect("plain_id").to_string();
    let (status, plain_forks) = post(
        format!("/sandboxes/{plain_id}/fork"),
        json!({ "count": 1, "memoryMB": 384 }),
    )
    .await;
    assert_eq!(
        status,
        201,
        "resized fork without disk: {plain_forks}\n{}",
        log()
    );
    let plain_fork_id = plain_forks[0]["sandbox"]["sandboxID"]
        .as_str()
        .expect("plain_fork_id")
        .to_string();
    assert_eq!(
        exec(
            plain_fork_id.clone(),
            "cat /shared/vol.txt && echo $PLAIN_ENV"
        )
        .await,
        "vol-v1\nkept-no-disk"
    );
    let pf_mem: u64 = exec(
        plain_fork_id.clone(),
        "awk '/MemTotal/{print $2}' /proc/meminfo",
    )
    .await
    .parse()
    .expect("pf mem");
    assert!(pf_mem > 300_000, "got {pf_mem} KiB");

    // A sandbox started from a memory-only named wasm snapshot refuses resized
    // fork/resume cleanly (400) because no bootable rootfs exists for it.
    let (status, snap) = post(
        format!("/sandboxes/{plain_id}/snapshots"),
        json!({ "name": "mem-only-snap" }),
    )
    .await;
    assert_eq!(status, 201, "create snapshot: {snap}\n{}", log());
    let (status, from_snap) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "mem-only-snap",
            "timeout": 120,
            "allowInternetAccess": false,
        }),
    )
    .await;
    assert_eq!(status, 201, "from snapshot: {from_snap}\n{}", log());
    let snap_sbx = from_snap["sandboxID"]
        .as_str()
        .expect("snap_sbx")
        .to_string();
    let (status, refused_resize) = post(
        format!("/sandboxes/{snap_sbx}/resize"),
        json!({ "memoryMB": 384 }),
    )
    .await;
    assert_eq!(
        status, 400,
        "snapshot live resize refused: {refused_resize}"
    );
    let (status, refused_fork) = post(
        format!("/sandboxes/{snap_sbx}/fork"),
        json!({ "count": 1, "memoryMB": 384 }),
    )
    .await;
    assert_eq!(status, 400, "snapshot resized fork refused: {refused_fork}");
    let pause_snap = client
        .post(format!("{base}/sandboxes/{snap_sbx}/pause"))
        .send()
        .await
        .expect("pause snap sbx");
    assert_eq!(pause_snap.status().as_u16(), 204);
    let (status, refused_resume) = post(
        format!("/sandboxes/{snap_sbx}/resume"),
        json!({ "memoryMB": 384 }),
    )
    .await;
    assert_eq!(
        status, 400,
        "snapshot resized resume refused: {refused_resume}"
    );

    for id in [&snap_sbx, &plain_fork_id, &plain_id, &fork_id, &src_id] {
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Full runtime lifecycle on `--backend wasm` under strict confinement:
/// - HTTP/1.1 sandbox proxy port forwarding (`{port}-{sandboxID}.local`)
/// - `autoPause` at timeout + transparent `autoResume` on incoming proxy traffic
/// - Live guest telemetry (`GET /sandboxes/{id}/metrics`, `GET /sandboxes/metrics`),
///   lifecycle logs (`GET /sandboxes/{id}/logs`), and Prometheus `/metrics`
/// - Capacity eviction (`--capacity 1 --evict-idle-after 1`) pausing an idle
///   `autoResume` sandbox to make room for a new create
/// - Explicit `POST /sandboxes/{id}/reboot` (carrying disk + envVars, clearing RAM)
///   and automatic crash self-recovery (`reboot::reboot_stopped`) when the guest
///   exits unexpectedly (`poweroff -f`)
#[tokio::test]
async fn wasm_lifecycle_proxy_autoresume_eviction_reboot_and_telemetry() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("lifecycle");
    let disk_dir = scratch.base.join("disks");
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &[
            "--network",
            "--memory-mb",
            "256",
            "--capacity",
            "1",
            "--evict-idle-after",
            "1",
            "--require-wasm-confinement",
            "--disk-dir",
            disk_dir.to_str().expect("disk_dir"),
        ],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(exited) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({exited}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let post = |path: String, body: Value| {
        let req = client.post(format!("{base}{path}")).json(&body);
        async move {
            let resp = req.send().await.expect("POST");
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or_default())
        }
    };
    let exec = |id: String, cmd: &str| {
        let cmd_owned = cmd.to_string();
        let req = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 30 }));
        async move {
            let resp = req.send().await.expect("exec");
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.expect("exec json");
            assert_eq!(status, 200, "exec `{cmd_owned}` ({status}): {v}");
            assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd_owned}`: {v}");
            v["stdout"].as_str().unwrap_or_default().trim().to_string()
        }
    };
    let prom_value = |text: &str, metric: &str| -> Option<f64> {
        text.lines().find_map(|l| {
            l.strip_prefix(metric)
                .and_then(|rest| rest.trim().parse().ok())
        })
    };

    // Provision a disk so we also verify disk durability across reboot + auto-reboot.
    let (status, disk) = post(
        "/disks".to_string(),
        json!({ "name": "lc-disk", "sizeMiB": 64 }),
    )
    .await;
    assert_eq!(status, 201, "create disk: {disk}\n{}", log());

    // 1. Create sandbox A with short timeout (4s), autoPause, and autoResume.
    let (status, sbx_a) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 4,
            "autoPause": true,
            "autoResume": { "enabled": true },
            "allowInternetAccess": false,
            "diskMount": { "name": "lc-disk", "path": "/data" },
            "envVars": { "PERSIST_ENV": "kept-on-reboot" },
        }),
    )
    .await;
    assert_eq!(status, 201, "create A: {sbx_a}\n{}", log());
    let a = sbx_a["sandboxID"].as_str().expect("id A").to_string();
    let proxy_port = sbx_a["proxyPort"].as_u64().expect("proxyPort");

    // Start a live HTTP/1.1 responder on port 8080 inside sandbox A and seed files.
    let start_http = r#"
mkdir -p /root/www
printf 'hello-from-wasm-proxy' > /root/www/index.html
cat <<'EOF' > /root/reply.sh
#!/bin/sh
while IFS= read -r line; do
  line=$(printf '%s' "$line" | tr -d '\r')
  [ -z "$line" ] && break
done
printf 'HTTP/1.1 200 OK\r\nContent-Length: 21\r\nConnection: close\r\n\r\nhello-from-wasm-proxy'
EOF
chmod +x /root/reply.sh
if busybox --list 2>/dev/null | grep -qx httpd; then
  busybox httpd -p 8080 -h /root/www
else
  setsid nc -lk -p 8080 -e /root/reply.sh </dev/null >/dev/null 2>&1 &
fi
echo ram-v1 > /root/ram.txt
echo disk-v1 > /data/lifecycle.txt
echo ready
"#;
    assert_eq!(exec(a.clone(), start_http).await, "ready");

    // Verify sandbox proxy forwards `{port}-{sandboxID}.local` directly to guest :8080.
    let proxy_hit = |id: &str| {
        let host = format!("8080-{id}.local");
        let url = format!("http://127.0.0.1:{proxy_port}/");
        let req = client
            .get(url)
            .header("Host", host)
            .timeout(Duration::from_secs(20));
        async move {
            let resp = req.send().await.expect("proxy request");
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            (status, body)
        }
    };
    let (status, body) = proxy_hit(&a).await;
    assert_eq!(status, 200, "initial proxy hit: {body}\n{}", log());
    assert_eq!(body, "hello-from-wasm-proxy");

    // 2. Wait for `timeout: 4` + `autoPause: true` to pause sandbox A to `.iusnap`.
    let pause_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let m = client
            .get(format!("{base}/metrics"))
            .send()
            .await
            .expect("metrics")
            .text()
            .await
            .unwrap_or_default();
        if prom_value(&m, "ih2_node_sandboxes_paused ") == Some(1.0) {
            break;
        }
        assert!(
            Instant::now() < pause_deadline,
            "sandbox A did not auto-pause:\n{m}\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // 3. Incoming proxy traffic transparently auto-resumes sandbox A with live listener + RAM intact.
    let (status, body) = proxy_hit(&a).await;
    assert_eq!(status, 200, "auto-resume proxy hit: {body}\n{}", log());
    assert_eq!(body, "hello-from-wasm-proxy");
    // Extend A's lifetime so it stays alive for telemetry + eviction + reboot checks.
    let extend = client
        .post(format!("{base}/sandboxes/{a}/timeout"))
        .json(&json!({ "timeout": 180 }))
        .send()
        .await
        .expect("extend timeout");
    assert_eq!(extend.status().as_u16(), 204, "{}", log());
    assert_eq!(exec(a.clone(), "cat /root/ram.txt").await, "ram-v1");
    let metrics_txt = client
        .get(format!("{base}/metrics"))
        .send()
        .await
        .expect("metrics")
        .text()
        .await
        .unwrap_or_default();
    assert!(
        prom_value(
            &metrics_txt,
            "ih2_node_transitions_total{kind=\"auto_resume\"} "
        )
        .unwrap_or(0.0)
            >= 1.0,
        "expected auto_resume transition counter >= 1:\n{metrics_txt}"
    );

    // 4. Live guest telemetry (`GET /sandboxes/{id}/metrics`, `GET /sandboxes/metrics`)
    //    and lifecycle logs (`GET /sandboxes/{id}/logs`).
    let sample_deadline = Instant::now() + Duration::from_secs(12);
    let samples: Value = loop {
        let v: Value = client
            .get(format!("{base}/sandboxes/{a}/metrics"))
            .send()
            .await
            .expect("sandbox metrics")
            .json()
            .await
            .expect("sandbox metrics json");
        if v.as_array().is_some_and(|arr| !arr.is_empty()) {
            break v;
        }
        assert!(
            Instant::now() < sample_deadline,
            "telemetry never sampled wasm sandbox A:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let latest_sample = samples.as_array().unwrap().last().unwrap();
    assert_eq!(
        latest_sample["cpuCount"].as_u64(),
        Some(1),
        "{latest_sample}"
    );
    assert!(
        latest_sample["memTotal"].as_u64().unwrap_or(0) > 100_000_000,
        "{latest_sample}"
    );
    assert!(
        latest_sample["memUsed"].as_u64().unwrap_or(0) > 0,
        "{latest_sample}"
    );
    let batch: Value = client
        .get(format!("{base}/sandboxes/metrics?sandbox_ids={a}"))
        .send()
        .await
        .expect("batch metrics")
        .json()
        .await
        .expect("batch metrics json");
    assert!(
        batch["sandboxes"][&a].is_object(),
        "batch metrics missing A: {batch}"
    );
    let logs: Value = client
        .get(format!("{base}/sandboxes/{a}/logs"))
        .send()
        .await
        .expect("sandbox logs")
        .json()
        .await
        .expect("sandbox logs json");
    let logs_str = logs.to_string();
    assert!(
        logs_str.contains("sandbox paused") && logs_str.contains("sandbox resumed"),
        "expected pause + resume lifecycle entries in logs: {logs}"
    );

    // 5. Capacity eviction (`--capacity 1 --evict-idle-after 1`): wait >1.2s so A is
    //    idle, then create B — node evicts (pauses) A to make room for B.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let (status, sbx_b) = post(
        "/sandboxes".to_string(),
        json!({
            "templateID": "base",
            "timeout": 120,
            "allowInternetAccess": false,
        }),
    )
    .await;
    assert_eq!(status, 201, "create B under capacity=1: {sbx_b}\n{}", log());
    let b = sbx_b["sandboxID"].as_str().expect("id B").to_string();
    assert_eq!(exec(b.clone(), "echo b-alive").await, "b-alive");
    let metrics_txt = client
        .get(format!("{base}/metrics"))
        .send()
        .await
        .expect("metrics after evict")
        .text()
        .await
        .unwrap_or_default();
    assert!(
        prom_value(&metrics_txt, "ih2_node_transitions_total{kind=\"evict\"} ").unwrap_or(0.0)
            >= 1.0,
        "expected evict transition counter >= 1:\n{metrics_txt}"
    );

    // Delete B so capacity is free, then wake evicted A through the proxy.
    let del_b = client
        .delete(format!("{base}/sandboxes/{b}"))
        .send()
        .await
        .expect("delete B");
    assert_eq!(del_b.status().as_u16(), 204);
    let (status, body) = proxy_hit(&a).await;
    assert_eq!(status, 200, "wake evicted A via proxy: {body}\n{}", log());
    assert_eq!(body, "hello-from-wasm-proxy");
    assert_eq!(exec(a.clone(), "cat /root/ram.txt").await, "ram-v1");

    // 6. Explicit `POST /sandboxes/{id}/reboot`: clears RAM, keeps disk (including
    //    an unsynced write right before reboot) and envVars.
    let _ = exec(a.clone(), "echo before-reboot > /data/reboot.txt").await;
    let (status, rebooted) = post(format!("/sandboxes/{a}/reboot"), json!({})).await;
    assert_eq!(status, 200, "explicit reboot: {rebooted}\n{}", log());
    assert_eq!(
        exec(
            a.clone(),
            "[ -e /root/ram.txt ] && echo stale || echo fresh; \
             cat /data/lifecycle.txt; cat /data/reboot.txt; echo $PERSIST_ENV"
        )
        .await,
        "fresh\ndisk-v1\nbefore-reboot\nkept-on-reboot"
    );

    // 7. Automatic crash self-recovery (`reboot::reboot_stopped`): when the guest
    //    exits itself (`poweroff -f`), `ih2-sandboxd` detects `VMState::Stopped`
    //    and reboots sandbox A in place within seconds.
    let _ = exec(a.clone(), "echo crash-marker > /root/crash.txt && sync").await;
    let _ = client
        .post(format!("{base}/sandboxes/{a}/exec"))
        .json(&json!({ "cmd": "poweroff -f", "timeout_secs": 5 }))
        .send()
        .await;
    let recover_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let m = client
            .get(format!("{base}/metrics"))
            .send()
            .await
            .expect("metrics after crash")
            .text()
            .await
            .unwrap_or_default();
        if prom_value(&m, "ih2_node_transitions_total{kind=\"reboot\"} ").unwrap_or(0.0) >= 2.0 {
            break;
        }
        assert!(
            Instant::now() < recover_deadline,
            "sandbox A was not automatically rebooted after guest exit:\n{m}\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        exec(
            a.clone(),
            "[ -e /root/crash.txt ] && echo stale || echo recovered; \
             cat /data/reboot.txt; echo $PERSIST_ENV"
        )
        .await,
        "recovered\nbefore-reboot\nkept-on-reboot"
    );

    let _ = client.delete(format!("{base}/sandboxes/{a}")).send().await;
    let _ = child.kill();
    let _ = child.wait();
}

/// Find an owned non-loopback host IPv4 address for local upstream fixtures
/// reachable through the egress gateway via `--tenant-reserved-cidr`.
fn owned_host_ipv4() -> Option<std::net::Ipv4Addr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("198.51.100.1:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// Signed ML-DSA-87 gateway + in-guest seccomp user-notify syscall shields on
/// `--backend wasm` under `--require-wasm-confinement`:
/// - Loads a signed shield scoped to a running wasm sandbox with both a
///   network CIDR rule and a guest `unshare` syscall rule.
/// - Verifies `GET /shields` reports `syscallGuests[id].status == "applied"`.
/// - Monitor mode: both `unshare -u true` and HTTP egress succeed while
///   `GET /shields/hits` records monitored (`enforced: false`) hits.
/// - Enforce mode (signed directive): both `unshare -u true` and HTTP egress
///   are refused live with zero sandbox restart (`enforced: true` in hits),
///   while regular `/exec` keeps working.
/// - Remove (signed directive): both `unshare -u true` and HTTP egress succeed
///   again.
#[tokio::test]
async fn wasm_gateway_and_guest_syscall_shields_monitor_enforce_and_remove() {
    use ih2_shield::sign::{Action, Directive, KeyringEntry, SignedDirective, SignedShield};
    use ih2_shield::{now_secs, to_hex, KeyringFile, SigningKey};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let Some(host_ip) = owned_host_ipv4() else {
        eprintln!("skipping wasm shield test: no owned non-loopback host IPv4");
        return;
    };

    // Plain HTTP fixture listening on the owned host IPv4.
    let http_listener = tokio::net::TcpListener::bind((host_ip, 0))
        .await
        .expect("bind http fixture");
    let http_port = http_listener.local_addr().unwrap().port();
    let http_server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = http_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nshield-ok")
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let scratch = Scratch::new("shields");
    let shield_dir = scratch.base.join("shields");
    std::fs::create_dir_all(&shield_dir).expect("shield_dir");
    std::fs::set_permissions(&shield_dir, std::fs::Permissions::from_mode(0o700))
        .expect("chmod shield_dir");

    let operator = SigningKey::generate().expect("generate ML-DSA-87 key");
    let keyring = KeyringFile {
        keys: vec![KeyringEntry {
            public_key: operator.public_key().to_hex(),
            label: "wasm-test-operator".to_string(),
        }],
        ..Default::default()
    };
    ih2_shield::dir::write_private(
        &shield_dir.join(ih2_shield::dir::KEYRING),
        serde_json::to_string(&keyring).unwrap().as_bytes(),
    )
    .expect("write keyring");

    let cidr = format!("{host_ip}/32");
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &[
            "--network",
            "--memory-mb",
            "256",
            "--require-wasm-confinement",
            "--tenant-reserved-cidr",
            &cidr,
            "--shield-dir",
            shield_dir.to_str().expect("shield_dir"),
            "--shield-guests",
        ],
    );
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(exited) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({exited}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let exec_raw = |id: &str, cmd: &str| {
        let req = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
        async move {
            let resp = req.send().await.expect("exec");
            assert_eq!(resp.status().as_u16(), 200);
            resp.json::<Value>().await.expect("exec json")
        }
    };

    // Create a wasm sandbox allowed to reach the local HTTP fixture.
    let created: Value = client
        .post(format!("{base}/sandboxes"))
        .json(&json!({
            "templateID": "base",
            "timeout": 180,
            "network": { "allowOut": [cidr] },
        }))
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

    // Baseline before shield: both `unshare` and HTTP egress work.
    let base_unshare = exec_raw(&id, "unshare -u true").await;
    assert_eq!(
        base_unshare["exit_code"].as_i64(),
        Some(0),
        "{base_unshare}"
    );
    let fetch_cmd = format!("wget -T 5 -qO- http://{host_ip}:{http_port}/");
    let base_http = exec_raw(&id, &fetch_cmd).await;
    assert_eq!(base_http["exit_code"].as_i64(), Some(0), "{base_http}");
    assert_eq!(base_http["stdout"].as_str(), Some("shield-ok"));

    // Load a signed shield (starts in monitor mode) covering both the HTTP
    // fixture CIDR and guest `unshare`.
    let spec_json = serde_json::to_string(&json!({
        "name": "wasm-shield-check",
        "description": "monitor and enforce network + guest syscall on wasm",
        "scope": { "kind": "sandboxes", "ids": [&id] },
        "network": [{ "cidr": format!("{host_ip}/32") }],
        "syscalls": [{ "syscall": "unshare", "action": { "kind": "errno", "errno": 1 } }],
        "expiresAt": now_secs() + 3600,
    }))
    .expect("spec json");
    let signed_shield = SignedShield::sign(&spec_json, &operator).expect("sign shield");
    let digest = to_hex(&signed_shield.digest());
    let load_resp = client
        .post(format!("{base}/shields"))
        .json(&signed_shield)
        .send()
        .await
        .expect("load shield");
    let load_status = load_resp.status().as_u16();
    let load_body = load_resp.text().await.unwrap_or_default();
    assert!(
        load_status == 200 || load_status == 201,
        "load shield ({load_status}): {load_body}\n{}",
        log()
    );

    // Wait for `guest_shields` sweep to apply the syscall rule inside `unkernel.wasm`.
    let apply_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let shields: Value = client
            .get(format!("{base}/shields"))
            .send()
            .await
            .expect("GET /shields")
            .json()
            .await
            .expect("shields json");
        if shields["syscallGuests"][&id]["status"].as_str() == Some("applied") {
            break;
        }
        assert!(
            Instant::now() < apply_deadline,
            "guest syscall shield was not applied inside wasm guest:\n{shields}\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Monitor mode: both succeed, and hits are recorded with enforced=false.
    let mon_unshare = exec_raw(&id, "unshare -u true").await;
    assert_eq!(mon_unshare["exit_code"].as_i64(), Some(0), "{mon_unshare}");
    let mon_http = exec_raw(&id, &fetch_cmd).await;
    assert_eq!(mon_http["exit_code"].as_i64(), Some(0), "{mon_http}");
    assert_eq!(mon_http["stdout"].as_str(), Some("shield-ok"));

    let hit_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let hits: Value = client
            .get(format!("{base}/shields/hits"))
            .send()
            .await
            .expect("GET /shields/hits")
            .json()
            .await
            .expect("hits json");
        let list = hits["hits"].as_array().cloned().unwrap_or_default();
        let saw_net = list.iter().any(|h| {
            h["shield"] == "wasm-shield-check"
                && h["enforced"] == false
                && h["what"].as_str().is_some_and(|w| w.starts_with("tcp "))
        });
        let saw_sys = list.iter().any(|h| {
            h["shield"] == "wasm-shield-check"
                && h["enforced"] == false
                && h["what"]
                    .as_str()
                    .is_some_and(|w| w.starts_with("unshare("))
        });
        if saw_net && saw_sys {
            break;
        }
        assert!(
            Instant::now() < hit_deadline,
            "expected monitored network + syscall hits:\n{hits}\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    // Enforce via signed directive.
    let enforce_dir = SignedDirective::sign(
        &Directive {
            action: Action::Enforce,
            shield: digest.clone(),
            issued_at: now_secs(),
        },
        &operator,
    )
    .expect("sign enforce");
    let enf_resp = client
        .post(format!("{base}/shields/directives"))
        .json(&enforce_dir)
        .send()
        .await
        .expect("enforce directive");
    assert!(
        enf_resp.status().is_success(),
        "enforce failed ({}): {}",
        enf_resp.status(),
        enf_resp.text().await.unwrap_or_default()
    );

    // Wait briefly for the enforced syscall rule to reach the guest agent.
    let enf_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let out = exec_raw(&id, "unshare -u true").await;
        if out["exit_code"].as_i64() != Some(0) {
            break;
        }
        assert!(
            Instant::now() < enf_deadline,
            "enforced guest syscall shield never refused unshare:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Regular commands still work cleanly while enforced.
    let alive = exec_raw(&id, "echo still-alive").await;
    assert_eq!(alive["exit_code"].as_i64(), Some(0));
    assert_eq!(alive["stdout"].as_str().map(str::trim), Some("still-alive"));
    // Enforced network rule refuses HTTP egress live without restarting.
    let blocked_http = exec_raw(&id, &fetch_cmd).await;
    assert_ne!(
        blocked_http["exit_code"].as_i64(),
        Some(0),
        "enforced network shield must refuse HTTP egress: {blocked_http}"
    );

    let enf_hit_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let hits: Value = client
            .get(format!("{base}/shields/hits"))
            .send()
            .await
            .expect("GET /shields/hits enforced")
            .json()
            .await
            .expect("hits json");
        let list = hits["hits"].as_array().cloned().unwrap_or_default();
        let saw_net = list.iter().any(|h| {
            h["shield"] == "wasm-shield-check"
                && h["enforced"] == true
                && h["what"].as_str().is_some_and(|w| w.starts_with("tcp "))
        });
        let saw_sys = list.iter().any(|h| {
            h["shield"] == "wasm-shield-check"
                && h["enforced"] == true
                && h["what"]
                    .as_str()
                    .is_some_and(|w| w.starts_with("unshare("))
        });
        if saw_net && saw_sys {
            break;
        }
        assert!(
            Instant::now() < enf_hit_deadline,
            "expected enforced network + syscall hits:\n{hits}\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    // Remove via signed directive: both unshare and HTTP egress work again.
    let remove_dir = SignedDirective::sign(
        &Directive {
            action: Action::Remove,
            shield: digest,
            issued_at: now_secs(),
        },
        &operator,
    )
    .expect("sign remove");
    let rem_resp = client
        .post(format!("{base}/shields/directives"))
        .json(&remove_dir)
        .send()
        .await
        .expect("remove directive");
    assert!(
        rem_resp.status().is_success(),
        "remove failed ({}): {}",
        rem_resp.status(),
        rem_resp.text().await.unwrap_or_default()
    );

    let unblocked_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let out = exec_raw(&id, "unshare -u true").await;
        if out["exit_code"].as_i64() == Some(0) {
            break;
        }
        assert!(
            Instant::now() < unblocked_deadline,
            "removed shield never unblocked unshare:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let after_http = exec_raw(&id, &fetch_cmd).await;
    assert_eq!(after_http["exit_code"].as_i64(), Some(0), "{after_http}");
    assert_eq!(after_http["stdout"].as_str(), Some("shield-ok"));

    http_server.abort();
    let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    let _ = child.kill();
    let _ = child.wait();
}

/// Real `--backend wasm` subprocess test for operator-held egress secret CLI
/// flags (`--egress-secrets-file`, `--egress-upstream-ca`) and live `SIGHUP`
/// reload under `--require-wasm-confinement`:
/// - Daemon validates 0o600/0o700 private policy + upstream CA files and
///   installs the gateway intercepting CA inside the wasm guest.
/// - Unscoped guest reaches owned HTTPS upstream with raw placeholders.
/// - `SIGHUP` reloads valid policy (`secret policy reload completed`),
///   retains active scopes on malformed JSON (`secret policy reload refused;
///   active scopes retained`), and enforces the gateway's DNS-resolution
///   binding check when a bound host does not resolve to the destination IP.
/// - `SIGHUP` revocation (`sandboxes: []`) restores unscoped pass-through.
/// (Full MITM header/query substitution, rotation, cert SAN mismatch, pause +
/// resume, and fork exclusion are tested in `main.rs::wasm_egress_secrets_tests`
/// with an in-process deterministic DNS resolver.)
#[tokio::test]
async fn wasm_egress_secret_cli_and_sighup_lifecycle() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let Some(host_ip) = owned_host_ipv4() else {
        eprintln!("skipping wasm egress secrets test: no owned non-loopback host IPv4");
        return;
    };
    let openssl = Path::new("/usr/bin/openssl");
    if !openssl.is_file() {
        eprintln!("skipping wasm egress secrets test: /usr/bin/openssl unavailable");
        return;
    }

    let scratch = Scratch::new("egress-secrets");
    std::fs::set_permissions(&scratch.base, std::fs::Permissions::from_mode(0o700))
        .expect("chmod scratch.base");
    let tls_dir = scratch.base.join("tls");
    std::fs::create_dir_all(&tls_dir).expect("tls_dir");
    std::fs::set_permissions(&tls_dir, std::fs::Permissions::from_mode(0o700))
        .expect("chmod tls_dir");

    // Generate upstream CA and TLS server certificate covering both hosts.
    let ca_key = tls_dir.join("root.key");
    let ca_pem = tls_dir.join("root.pem");
    let srv_key = tls_dir.join("server.key");
    let srv_csr = tls_dir.join("server.csr");
    let srv_pem = tls_dir.join("server.pem");
    let srv_ext = tls_dir.join("server.ext");
    std::fs::write(
        &srv_ext,
        "basicConstraints=CA:FALSE\n\
         keyUsage=critical,digitalSignature\n\
         extendedKeyUsage=serverAuth\n\
         subjectAltName=DNS:localhost,DNS:other.secret.example.test\n",
    )
    .expect("srv_ext");
    let run_openssl = |args: &[&str]| {
        let out = Command::new(openssl)
            .args(args)
            .output()
            .expect("run openssl");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-keyout",
        ca_key.to_str().unwrap(),
        "-out",
        ca_pem.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        "/CN=Wasm Upstream Fixture Root",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    run_openssl(&[
        "req",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-keyout",
        srv_key.to_str().unwrap(),
        "-out",
        srv_csr.to_str().unwrap(),
        "-subj",
        "/CN=api.secret.example.test",
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        srv_csr.to_str().unwrap(),
        "-CA",
        ca_pem.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-out",
        srv_pem.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        srv_ext.to_str().unwrap(),
    ]);
    std::fs::set_permissions(&ca_pem, std::fs::Permissions::from_mode(0o600)).expect("chmod ca");

    // Start in-process Rust HTTPS upstream server recording request line + headers.
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&srv_pem)
        .expect("read server cert")
        .collect::<Result<_, _>>()
        .expect("parse server cert");
    let key = PrivateKeyDer::from_pem_file(&srv_key).expect("read server key");
    let server_cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(ih2_tls::provider())
        .with_protocol_versions(ih2_tls::PROTOCOL_VERSIONS)
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("tls server cfg");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
    let tls_listener = tokio::net::TcpListener::bind((host_ip, 0))
        .await
        .expect("bind https upstream");
    let https_port = tls_listener.local_addr().unwrap().port();
    let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_srv = Arc::clone(&recorded);
    let https_server = tokio::spawn(async move {
        while let Ok((tcp, _)) = tls_listener.accept().await {
            let acceptor = acceptor.clone();
            let recorded = Arc::clone(&recorded_srv);
            tokio::spawn(async move {
                // Split coalesced TLS 1.2 handshake records so BusyBox 1.37
                // `wget`/`ssl_client` in unkernel.wasm can handshake directly
                // when the gateway passes unscoped TLS through unintercepted.
                struct SplitTls12 {
                    inner: tokio::net::TcpStream,
                    plaintext_handshake: bool,
                    pending: Vec<u8>,
                    off: usize,
                }
                impl SplitTls12 {
                    fn poll_drain(
                        &mut self,
                        cx: &mut std::task::Context<'_>,
                    ) -> std::task::Poll<std::io::Result<()>> {
                        use tokio::io::AsyncWrite;
                        while self.off < self.pending.len() {
                            let n = std::task::ready!(std::pin::Pin::new(&mut self.inner)
                                .poll_write(cx, &self.pending[self.off..]))?;
                            if n == 0 {
                                return std::task::Poll::Ready(Err(std::io::Error::new(
                                    std::io::ErrorKind::WriteZero,
                                    "write zero",
                                )));
                            }
                            self.off += n;
                        }
                        self.pending.clear();
                        self.off = 0;
                        std::task::Poll::Ready(Ok(()))
                    }
                }
                impl tokio::io::AsyncRead for SplitTls12 {
                    fn poll_read(
                        mut self: std::pin::Pin<&mut Self>,
                        cx: &mut std::task::Context<'_>,
                        buf: &mut tokio::io::ReadBuf<'_>,
                    ) -> std::task::Poll<std::io::Result<()>> {
                        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
                    }
                }
                impl tokio::io::AsyncWrite for SplitTls12 {
                    fn poll_write(
                        mut self: std::pin::Pin<&mut Self>,
                        cx: &mut std::task::Context<'_>,
                        buf: &[u8],
                    ) -> std::task::Poll<std::io::Result<usize>> {
                        if self.off < self.pending.len() {
                            std::task::ready!(self.poll_drain(cx))?;
                        }
                        if self.plaintext_handshake && buf.len() >= 5 && buf[0] == 0x16 {
                            let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
                            if buf[1] == 0x03 && buf[2] == 0x03 && 5 + rec_len == buf.len() {
                                let body = &buf[5..];
                                let mut parts = Vec::new();
                                let mut pos = 0;
                                while pos + 4 <= body.len() {
                                    let mlen = ((body[pos + 1] as usize) << 16)
                                        | ((body[pos + 2] as usize) << 8)
                                        | (body[pos + 3] as usize);
                                    if pos + 4 + mlen > body.len() {
                                        break;
                                    }
                                    parts.push(&body[pos..pos + 4 + mlen]);
                                    pos += 4 + mlen;
                                }
                                if pos == body.len() && parts.len() >= 2 {
                                    self.pending.clear();
                                    self.off = 0;
                                    for part in parts {
                                        self.pending.extend_from_slice(&[0x16, 0x03, 0x03]);
                                        self.pending
                                            .extend_from_slice(&(part.len() as u16).to_be_bytes());
                                        self.pending.extend_from_slice(part);
                                    }
                                    if let std::task::Poll::Ready(Err(e)) = self.poll_drain(cx) {
                                        return std::task::Poll::Ready(Err(e));
                                    }
                                    return std::task::Poll::Ready(Ok(buf.len()));
                                }
                            }
                        } else if !buf.is_empty() && buf[0] != 0x16 {
                            self.plaintext_handshake = false;
                        }
                        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
                    }
                    fn poll_flush(
                        mut self: std::pin::Pin<&mut Self>,
                        cx: &mut std::task::Context<'_>,
                    ) -> std::task::Poll<std::io::Result<()>> {
                        std::task::ready!(self.poll_drain(cx))?;
                        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
                    }
                    fn poll_shutdown(
                        mut self: std::pin::Pin<&mut Self>,
                        cx: &mut std::task::Context<'_>,
                    ) -> std::task::Poll<std::io::Result<()>> {
                        std::task::ready!(self.poll_drain(cx))?;
                        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
                    }
                }
                let Ok(mut tls) = acceptor
                    .accept(SplitTls12 {
                        inner: tcp,
                        plaintext_handshake: true,
                        pending: Vec::new(),
                        off: 0,
                    })
                    .await
                else {
                    return;
                };
                let mut req_buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = tls.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&chunk[..n]);
                    if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.len() >= 16384 {
                        break;
                    }
                }
                recorded
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req_buf).into_owned());
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    )
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });

    // Initial empty secret policy file (owner-only 0o600).
    let policy_path = scratch.base.join("egress-secrets.json");
    std::fs::write(&policy_path, r#"{"version":1,"sandboxes":[]}"#).expect("write policy");
    std::fs::set_permissions(&policy_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod policy");

    let cidr = format!("{host_ip}/32");
    let (mut child, api_port, log_path) = daemon(
        &scratch,
        &iu,
        &kernel,
        &agent,
        &[
            "--network",
            "--memory-mb",
            "256",
            "--require-wasm-confinement",
            "--tenant-reserved-cidr",
            &cidr,
            "--egress-secrets-file",
            policy_path.to_str().expect("policy_path"),
            "--egress-upstream-ca",
            ca_pem.to_str().expect("ca_pem"),
        ],
    );
    let daemon_pid = child.id() as libc::pid_t;
    let base = format!("http://127.0.0.1:{api_port}");
    let client = ih2_tls::http_client_new();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(exited) = child.try_wait().expect("try_wait") {
            panic!("ih2-sandboxd exited early ({exited}):\n{}", log());
        }
        let ready = client
            .get(format!("{base}/sandboxes"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ih2-sandboxd did not become ready:\n{}",
            log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let exec = |id: &str, cmd: &str| {
        let cmd_owned = cmd.to_string();
        let req = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
        async move {
            let resp = req.send().await.expect("exec");
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.expect("exec json");
            assert_eq!(status, 200, "exec `{cmd_owned}` ({status}): {v}");
            assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd_owned}`: {v}");
            v["stdout"].as_str().unwrap_or_default().trim().to_string()
        }
    };

    let created: Value = client
        .post(format!("{base}/sandboxes"))
        .json(&json!({
            "templateID": "base",
            "timeout": 180,
            "network": { "allowOut": [cidr] },
        }))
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

    // Verify gateway intercepting CA was installed in the wasm guest, and map
    // `localhost` + `other.secret.example.test` in guest `/etc/hosts` to the
    // host upstream IP (on the host `localhost` resolves instantly to 127.0.0.1
    // from `/etc/hosts`, which != `host_ip`, triggering instant DNS-binding refusal).
    let ca_installed = exec(
        &id,
        &format!(
            "grep -c 'BEGIN CERTIFICATE' /etc/ssl/certs/ca-certificates.crt && \
             printf '{host_ip} localhost other.secret.example.test\\n' > /etc/hosts"
        ),
    )
    .await;
    let ca_count: usize = ca_installed.parse().expect("ca cert count");
    assert!(
        ca_count >= 1,
        "expected gateway CA installed in guest: {ca_installed}"
    );

    let placeholder = format!("hms_{}", "a".repeat(64));
    let send_https = |host: &str| {
        let cmd = format!(
            "wget --no-check-certificate -T 10 -O- --header='X-Fixture: {placeholder}' \
             'https://{host}:{https_port}/fixture?key={placeholder}'"
        );
        let req = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
        let recorded = Arc::clone(&recorded);
        let log_path_clone = log_path.clone();
        async move {
            let before = recorded.lock().unwrap().len();
            let resp = req.send().await.expect("exec");
            let v: Value = resp.json().await.expect("exec json");
            assert_eq!(
                v["exit_code"].as_i64(),
                Some(0),
                "exec `{cmd}` failed: {v}\ndaemon log:\n{}",
                std::fs::read_to_string(&log_path_clone).unwrap_or_default()
            );
            let body = v["stdout"].as_str().unwrap_or_default().trim().to_string();
            assert_eq!(body, "OK");
            let all = recorded.lock().unwrap();
            assert_eq!(all.len(), before + 1, "expected exactly 1 upstream request");
            all.last().unwrap().clone()
        }
    };

    let reload_policy = |content: &str, expect_marker: &str| {
        let before = log().matches(expect_marker).count();
        std::fs::write(&policy_path, content).expect("write policy");
        // SAFETY: sending SIGHUP to our own spawned ih2-sandboxd child process.
        assert_eq!(unsafe { libc::kill(daemon_pid, libc::SIGHUP) }, 0, "SIGHUP");
        let wait_deadline = Instant::now() + Duration::from_secs(10);
        while log().matches(expect_marker).count() <= before {
            assert!(
                Instant::now() < wait_deadline,
                "timed out waiting for `{expect_marker}`:\n{}",
                log()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };

    // 1. Unscoped guest: upstream receives raw placeholder over HTTPS.
    let req0 = send_https("localhost").await;
    assert!(req0.contains(&format!("key={placeholder}")), "{req0}");
    assert!(
        req0.contains(&format!("X-Fixture: {placeholder}")),
        "{req0}"
    );

    // 2. Bind placeholder via SIGHUP: real daemon reloads and attaches scope.
    let policy_v1 = serde_json::to_string(&json!({
        "version": 1,
        "sandboxes": [{
            "sandbox_id": &id,
            "bindings": [{
                "placeholder": &placeholder,
                "value": "wasm-secret-v1",
                "hosts": ["localhost"],
            }],
        }],
    }))
    .unwrap();
    reload_policy(&policy_v1, "secret policy reload completed");

    // 3. Malformed SIGHUP reload is refused and retains active scopes.
    reload_policy(
        "{not-json",
        "secret policy reload refused; active scopes retained",
    );

    // 4. On the host, `localhost` resolves to 127.0.0.1 (not `host_ip`), so
    //    the gateway refuses secret injection immediately before upstream sees
    //    any payload (proving the DNS-binding invariant on the live binary).
    let before_refused = recorded.lock().unwrap().len();
    let refused_cmd = format!(
        "wget --no-check-certificate -T 10 -O- --header='X-Fixture: {placeholder}' \
         'https://localhost:{https_port}/fixture?key={placeholder}'"
    );
    let refused_v: Value = client
        .post(format!("{base}/sandboxes/{id}/exec"))
        .json(&json!({ "cmd": refused_cmd, "timeout_secs": 20 }))
        .send()
        .await
        .expect("exec refused")
        .json()
        .await
        .expect("exec refused json");
    assert_ne!(
        refused_v["exit_code"].as_i64(),
        Some(0),
        "mismatched-IP bound host must be refused: {refused_v}"
    );
    assert_eq!(
        recorded.lock().unwrap().len(),
        before_refused,
        "refused connection must not reach upstream"
    );
    let decisions: Value = client
        .get(format!("{base}/sandboxes/{id}/network/decisions"))
        .send()
        .await
        .expect("decisions")
        .json()
        .await
        .expect("decisions json");
    assert!(
        decisions["decisions"]
            .as_array()
            .expect("decisions array")
            .iter()
            .any(|row| {
                row["verdict"].as_str() == Some("deny")
                    && row["name"].as_str() == Some("localhost")
                    && row["reason"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("not where it resolves")
            }),
        "expected resolves-here refusal in decisions: {decisions}"
    );

    // 5. Different unbound host (`other.secret.example.test`) still passes through.
    let req_other = send_https("other.secret.example.test").await;
    assert!(
        req_other.contains(&format!("key={placeholder}")),
        "{req_other}"
    );
    assert!(
        !req_other.contains("wasm-secret-v1"),
        "secret leaked to unbound host: {req_other}"
    );

    // 6. Revoke (`sandboxes: []`) via SIGHUP: `localhost` reverts to
    //    unintercepted pass-through carrying the raw placeholder.
    reload_policy(
        r#"{"version":1,"sandboxes":[]}"#,
        "secret policy reload completed",
    );
    let req_revoked = send_https("localhost").await;
    assert!(
        req_revoked.contains(&format!("X-Fixture: {placeholder}")),
        "{req_revoked}"
    );
    assert!(!req_revoked.contains("wasm-secret-v1"), "{req_revoked}");

    https_server.abort();
    let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
    let _ = child.kill();
    let _ = child.wait();
}

/// Real two-node `--backend wasm` shared `--snapshot-store` portability test
/// under `--require-wasm-confinement`:
/// 1. Two independent wasm daemons sharing `--snapshot-store` load the exact
///    same gateway MITM CA (`egress-ca/ca.pem`).
/// 2. Live cross-node pause on Node A → transparent proxy `autoResume` on
///    Node B preserves live listening servers, guest memory/files, and command
///    history (`GET /sandboxes/{id}/commands`); stale resume on Node A fails 404.
/// 3. Mixed-cluster safety: a VM paused record (`wasm: false` / omitted) in
///    `<store>/paused/` is refused by a wasm node with 409 Conflict and its
///    claim is released intact.
/// 4. Cross-node shared named snapshots (`POST /sandboxes/{id}/snapshots`):
///    saved under `<store>/wasm-snapshots/` (leaving VM `<store>/snapshots/`
///    empty), immediately bootable on the peer node, synced via `follow_store`,
///    and dropped on peer after `DELETE /templates/{name}`.
/// 5. Graceful `SIGTERM` shutdown drain pauses running wasm sandboxes into
///    `<store>/paused/` so the surviving peer resumes them cleanly; deleting a
///    paused portable sandbox cleans up both `.iusnap` and `.json`.
#[tokio::test]
async fn wasm_shared_snapshot_store_cross_node_resume_drain_and_named_snapshots() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("portable-store");
    let shared_store = scratch.base.join("shared-store");
    let store_arg = shared_store.to_str().expect("utf-8 store");

    let spawn_node = |label: &str| {
        let api_port = free_port();
        let proxy_port = free_port();
        let proc_dir = scratch.base.join(format!("wasm-{label}"));
        let log_path = scratch.base.join(format!("daemon-{label}.log"));
        let log_file = std::fs::File::create(&log_path).expect("log file");
        let log_err = log_file.try_clone().expect("clone log");
        let child = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"))
            .env_remove("IH2_KERNEL")
            .env_remove("IH2_INITRD")
            .env_remove("IH2_CLUSTER_TOKEN")
            .env_remove("IH2_IU")
            .env_remove("IH2_WASM_KERNEL")
            .env_remove("IH2_WASM_AGENTD")
            .arg("--backend")
            .arg("wasm")
            .arg("--wasm-iu")
            .arg(&iu)
            .arg("--wasm-kernel")
            .arg(&kernel)
            .arg("--guest-agent")
            .arg(&agent)
            .arg("--process-dir")
            .arg(&proc_dir)
            .args([
                "--port",
                &api_port.to_string(),
                "--proxy-port",
                &proxy_port.to_string(),
                "--network",
                "--memory-mb",
                "256",
                "--require-wasm-confinement",
                "--snapshot-store",
                store_arg,
            ])
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .expect("spawn ih2-sandboxd");
        (child, api_port, proxy_port, log_path)
    };

    let (mut node_a, port_a, _proxy_a, log_a) = spawn_node("a");
    let (mut node_b, port_b, proxy_b, log_b) = spawn_node("b");
    let base_a = format!("http://127.0.0.1:{port_a}");
    let base_b = format!("http://127.0.0.1:{port_b}");
    let client = ih2_tls::http_client_new();
    let read_log = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();

    for (child, base, log_p, name) in [
        (&mut node_a, &base_a, &log_a, "node-a"),
        (&mut node_b, &base_b, &log_b, "node-b"),
    ] {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                panic!("{name} exited early ({status}):\n{}", read_log(log_p));
            }
            if client
                .get(format!("{base}/sandboxes"))
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{name} did not become ready:\n{}",
                read_log(log_p)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    let exec = |base: &str, id: &str, cmd: &str| {
        let req = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
        let cmd_owned = cmd.to_string();
        async move {
            let resp = req.send().await.expect("exec");
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.expect("exec json");
            assert_eq!(status, 200, "exec `{cmd_owned}` ({status}): {v}");
            assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd_owned}`: {v}");
            v["stdout"].as_str().unwrap_or_default().trim().to_string()
        }
    };

    // 1. Both nodes share the gateway MITM CA in `--snapshot-store`.
    let shared_ca = std::fs::read_to_string(shared_store.join("egress-ca").join("ca.pem"))
        .expect("shared egress-ca/ca.pem in store");
    assert!(shared_ca.contains("BEGIN CERTIFICATE"));

    // 2. Create `sbx1` on Node A with autoResume, start an HTTP server on 8080,
    //    write guest state, and pause on Node A.
    let created: Value = client
        .post(format!("{base_a}/sandboxes"))
        .json(&json!({
            "templateID": "base",
            "timeout": 180,
            "autoResume": { "enabled": true },
        }))
        .send()
        .await
        .expect("create on node-a")
        .json()
        .await
        .expect("create json");
    let sbx1 = created["sandboxID"]
        .as_str()
        .expect("sandboxID")
        .to_string();
    let token1 = created["envdAccessToken"]
        .as_str()
        .expect("envdAccessToken")
        .to_string();

    let ca_check = exec(
        &base_a,
        &sbx1,
        "echo from-node-a > /tmp/state.txt && \
         setsid sh -c 'while :; do printf \"HTTP/1.1 200 OK\\r\\nContent-Length: 21\\r\\nConnection: close\\r\\n\\r\\nalive-after-migration\" | nc -l -p 8080; done' </dev/null >/dev/null 2>&1 & \
         grep -c 'BEGIN CERTIFICATE' /etc/ssl/certs/ca-certificates.crt",
    )
    .await;
    assert!(
        ca_check.parse::<usize>().unwrap_or(0) >= 1,
        "CA check: {ca_check}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;

    let pause_a = client
        .post(format!("{base_a}/sandboxes/{sbx1}/pause"))
        .send()
        .await
        .expect("pause on node-a");
    assert_eq!(pause_a.status().as_u16(), 204, "{}", read_log(&log_a));
    let paused_img = shared_store.join("paused").join(format!("{sbx1}.iusnap"));
    let paused_meta = shared_store.join("paused").join(format!("{sbx1}.json"));
    assert!(paused_img.is_file(), "expected {}", paused_img.display());
    assert!(paused_meta.is_file(), "expected {}", paused_meta.display());

    // Transparently wake `sbx1` on Node B via Node B's sandbox proxy (`8080-{id}.local`).
    let mut proxy_conn = tokio::net::TcpStream::connect(("127.0.0.1", proxy_b))
        .await
        .expect("connect node-b proxy");
    let http_req = format!(
        "GET / HTTP/1.1\r\nHost: 8080-{sbx1}.local\r\nX-Access-Token: {token1}\r\nConnection: close\r\n\r\n"
    );
    proxy_conn
        .write_all(http_req.as_bytes())
        .await
        .expect("write proxy req");
    let mut http_resp = Vec::new();
    proxy_conn
        .read_to_end(&mut http_resp)
        .await
        .expect("read proxy resp");
    let resp_text = String::from_utf8_lossy(&http_resp);
    assert!(
        resp_text.contains("alive-after-migration"),
        "expected transparent proxy auto-resume on node-b: {resp_text}\nlog-b:\n{}",
        read_log(&log_b)
    );
    assert!(
        !paused_img.exists(),
        "claimed .iusnap must be removed after resume"
    );
    assert!(
        !paused_meta.exists(),
        "claimed .json must be removed after resume"
    );

    // Verify guest state + command history migrated cleanly from Node A to Node B.
    assert_eq!(
        exec(&base_b, &sbx1, "cat /tmp/state.txt").await,
        "from-node-a"
    );
    let cmds_b: Value = client
        .get(format!("{base_b}/sandboxes/{sbx1}/commands"))
        .send()
        .await
        .expect("commands on node-b")
        .json()
        .await
        .expect("commands json");
    let cmd_list = cmds_b["commands"]
        .as_array()
        .or_else(|| cmds_b.as_array())
        .expect("commands list");
    assert!(
        cmd_list
            .iter()
            .any(|c| c.to_string().contains("from-node-a")),
        "expected Node A command history on Node B: {cmds_b}"
    );

    // Stale resume on Node A must return 404 (single-winner atomic claim).
    let stale_a = client
        .post(format!("{base_a}/sandboxes/{sbx1}/resume"))
        .send()
        .await
        .expect("stale resume on node-a");
    assert_eq!(stale_a.status().as_u16(), 404);

    // 3. Mixed-cluster safety: a VM paused record (no `"wasm": true`) is refused
    //    with 409 Conflict by a wasm node and its claim is released intact.
    let vm_id = "sbx-vm000000000001";
    let vm_meta_path = shared_store.join("paused").join(format!("{vm_id}.json"));
    let vm_meta = json!({
        "descriptor": {
            "templateID": "base",
            "sandboxID": vm_id,
            "clientID": vm_id,
            "envdVersion": "0.1.0",
            "processPort": 49983,
            "envdHost": format!("49983-{vm_id}"),
            "proxyPort": 8080,
            "envdAccessToken": "tok-vm"
        },
        "record": {
            "sandbox_id": vm_id,
            "node_id": "vm-node",
            "template_id": "base",
            "started_at_ms": 1,
            "end_at_ms": 9999999999999u64,
            "cpu_count": 1,
            "memory_mb": 256,
            "metadata": {},
            "envd_version": "0.1.0",
            "descriptor": {},
            "paused": true,
            "portable": true
        },
        "lifecycle": {
            "lifetime_secs": 300,
            "pause_on_timeout": false,
            "auto_resume": false,
            "idle_pause_secs": 0,
            "auto_checkpoint_secs": 0
        },
        "network": null
    });
    std::fs::write(&vm_meta_path, serde_json::to_vec(&vm_meta).unwrap()).expect("write vm meta");
    let mismatch = client
        .post(format!("{base_b}/sandboxes/{vm_id}/resume"))
        .send()
        .await
        .expect("resume vm meta on wasm");
    assert_eq!(mismatch.status().as_u16(), 409);
    let mismatch_body = mismatch.text().await.unwrap_or_default();
    assert!(
        mismatch_body.contains("--backend vm") && mismatch_body.contains("--backend wasm"),
        "unexpected mismatch error: {mismatch_body}"
    );
    assert!(
        vm_meta_path.is_file(),
        "released claim must leave VM paused metadata intact"
    );
    let _ = std::fs::remove_file(&vm_meta_path);

    // 4. Cross-node shared named snapshot (`POST /sandboxes/{id}/snapshots`):
    //    taken on Node B, immediately bootable on Node A, synced via `follow_store`,
    //    and removed on Node A after Node B deletes it.
    assert_eq!(
        exec(
            &base_b,
            &sbx1,
            "echo from-node-b-snap > /tmp/snap-data.txt && echo ok"
        )
        .await,
        "ok"
    );
    let snap_resp = client
        .post(format!("{base_b}/sandboxes/{sbx1}/snapshots"))
        .json(&json!({ "name": "cross-node-wasm-snap" }))
        .send()
        .await
        .expect("create snapshot on node-b");
    assert_eq!(snap_resp.status().as_u16(), 201, "{}", read_log(&log_b));
    assert!(
        shared_store
            .join("wasm-snapshots")
            .join("cross-node-wasm-snap.json")
            .is_file(),
        "expected shared wasm snapshot record"
    );
    assert!(
        walk(&shared_store.join("snapshots")).is_empty(),
        "VM snapshots/ directory must remain untouched by wasm snapshots"
    );

    // Boot `sbx2` on Node A directly from Node B's shared named snapshot.
    let sbx2_resp: Value = client
        .post(format!("{base_a}/sandboxes"))
        .json(&json!({
            "templateID": "cross-node-wasm-snap",
            "timeout": 180,
        }))
        .send()
        .await
        .expect("create from shared snap on node-a")
        .json()
        .await
        .expect("sbx2 json");
    let sbx2 = sbx2_resp["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("sbx2: {sbx2_resp}\n{}", read_log(&log_a)))
        .to_string();
    assert_eq!(
        exec(&base_a, &sbx2, "cat /tmp/snap-data.txt").await,
        "from-node-b-snap"
    );

    // Wait for `follow_store` on Node A to reflect deletion when Node B deletes it.
    let del_snap = client
        .delete(format!("{base_b}/templates/cross-node-wasm-snap"))
        .send()
        .await
        .expect("delete snap on node-b");
    assert_eq!(del_snap.status().as_u16(), 204);
    let follow_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let listed: Value = client
            .get(format!("{base_a}/snapshots"))
            .send()
            .await
            .expect("list snapshots on node-a")
            .json()
            .await
            .expect("list json");
        let still_there = listed.as_array().is_some_and(|all| {
            all.iter()
                .any(|s| s["snapshotID"] == "cross-node-wasm-snap:default")
        });
        if !still_there {
            break;
        }
        assert!(
            Instant::now() < follow_deadline,
            "node-a follow_store did not drop deleted snapshot: {listed}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // 5. Graceful SIGTERM shutdown drain on Node A pauses running `sbx2` into
    //    `--snapshot-store`, and Node B resumes it with state intact.
    assert_eq!(
        exec(
            &base_a,
            &sbx2,
            "echo survived-sigterm > /tmp/drained.txt && echo ok"
        )
        .await,
        "ok"
    );
    let pid_a = node_a.id() as libc::pid_t;
    // SAFETY: sending SIGTERM to our own spawned ih2-sandboxd child process.
    assert_eq!(unsafe { libc::kill(pid_a, libc::SIGTERM) }, 0, "SIGTERM");
    let drain_deadline = Instant::now() + Duration::from_secs(20);
    let status_a = loop {
        if let Some(status) = node_a.try_wait().expect("try_wait node-a") {
            break status;
        }
        assert!(
            Instant::now() < drain_deadline,
            "node-a did not drain cleanly on SIGTERM:\n{}",
            read_log(&log_a)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        status_a.success(),
        "node-a SIGTERM exit ({status_a}):\n{}",
        read_log(&log_a)
    );
    assert!(
        shared_store
            .join("paused")
            .join(format!("{sbx2}.iusnap"))
            .is_file(),
        "SIGTERM drain must write {sbx2}.iusnap into shared store:\n{}",
        read_log(&log_a)
    );

    let resumed_b = client
        .post(format!("{base_b}/sandboxes/{sbx2}/resume"))
        .send()
        .await
        .expect("resume drained sbx2 on node-b");
    assert_eq!(resumed_b.status().as_u16(), 201, "{}", read_log(&log_b));
    assert_eq!(
        exec(&base_b, &sbx2, "cat /tmp/drained.txt").await,
        "survived-sigterm"
    );

    // Pause `sbx2` on Node B and delete it while paused: verifies `.iusnap` and `.json` cleanup.
    let pause_b = client
        .post(format!("{base_b}/sandboxes/{sbx2}/pause"))
        .send()
        .await
        .expect("pause sbx2 on node-b");
    assert_eq!(pause_b.status().as_u16(), 204);
    let sbx2_img = shared_store.join("paused").join(format!("{sbx2}.iusnap"));
    let sbx2_meta = shared_store.join("paused").join(format!("{sbx2}.json"));
    assert!(sbx2_img.is_file());
    assert!(sbx2_meta.is_file());
    let del_paused = client
        .delete(format!("{base_b}/sandboxes/{sbx2}"))
        .send()
        .await
        .expect("delete paused sbx2");
    assert_eq!(del_paused.status().as_u16(), 204);
    assert!(
        !sbx2_img.exists(),
        "deleting paused wasm sandbox must remove .iusnap"
    );
    assert!(
        !sbx2_meta.exists(),
        "deleting paused wasm sandbox must remove .json"
    );

    let _ = client
        .delete(format!("{base_b}/sandboxes/{sbx1}"))
        .send()
        .await;
    let _ = node_b.kill();
    let _ = node_b.wait();
}

/// Real two-node `--backend wasm` E2E test covering:
/// 1. Cross-node OCI-built template adoption via `--snapshot-store`
///    (`<store>/wasm-images/` + `<store>/wasm-built/`, leaving VM `built/`
///    untouched), including immediate on-demand create AND cross-node pause +
///    resume of an OCI-template sandbox.
/// 2. Forward TCP port tunnel (`GET /sandboxes/{id}/ports/{port}/tcp`,
///    `Upgrade: ih2-tcp/1`) and reverse TCP tunnel (`.../reverse`,
///    `Upgrade: ih2-reverse/1`).
/// 3. Sandbox process inspection (`GET /sandboxes/{id}/processes`) and command
///    history (`GET /sandboxes/{id}/commands` & `/commands/{n}`).
/// 4. Daytona v0 API lifecycle (`/api/sandbox` create/get/list/stop/start/delete)
///    and toolbox (`/api/toolbox/{id}/process/execute`, `/files/download`).
#[tokio::test]
async fn wasm_shared_oci_templates_tunnels_processes_and_daytona_api() {
    use axum::extract::{Path as AxumPath, State as AxumState};
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("shared-oci-tunnels");
    let shared_store = scratch.base.join("shared-store");
    let store_arg = shared_store.to_str().expect("utf-8 store");

    let spawn_node = |label: &str| {
        let api_port = free_port();
        let proxy_port = free_port();
        let proc_dir = scratch.base.join(format!("wasm-{label}"));
        let log_path = scratch.base.join(format!("daemon-{label}.log"));
        let log_file = std::fs::File::create(&log_path).expect("log file");
        let log_err = log_file.try_clone().expect("clone log");
        let child = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"))
            .env_remove("IH2_KERNEL")
            .env_remove("IH2_INITRD")
            .env_remove("IH2_CLUSTER_TOKEN")
            .env_remove("IH2_IU")
            .env_remove("IH2_WASM_KERNEL")
            .env_remove("IH2_WASM_AGENTD")
            .arg("--backend")
            .arg("wasm")
            .arg("--wasm-iu")
            .arg(&iu)
            .arg("--wasm-kernel")
            .arg(&kernel)
            .arg("--guest-agent")
            .arg(&agent)
            .arg("--process-dir")
            .arg(&proc_dir)
            .args([
                "--port",
                &api_port.to_string(),
                "--proxy-port",
                &proxy_port.to_string(),
                "--network",
                "--memory-mb",
                "256",
                "--require-wasm-confinement",
                "--allow-private-registries",
                "--snapshot-store",
                store_arg,
            ])
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .expect("spawn ih2-sandboxd");
        (child, api_port, log_path)
    };

    let (mut node_a, port_a, log_a) = spawn_node("a");
    let (mut node_b, port_b, log_b) = spawn_node("b");
    let base_a = format!("http://127.0.0.1:{port_a}");
    let base_b = format!("http://127.0.0.1:{port_b}");
    let client = ih2_tls::http_client_new();
    let read_log = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();

    for (child, base, log_p, name) in [
        (&mut node_a, &base_a, &log_a, "node-a"),
        (&mut node_b, &base_b, &log_b, "node-b"),
    ] {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                panic!("{name} exited early ({status}):\n{}", read_log(log_p));
            }
            if client
                .get(format!("{base}/sandboxes"))
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{name} did not become ready:\n{}",
                read_log(log_p)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    let exec = |base: &str, id: &str, cmd: &str| {
        let req = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
        let cmd_owned = cmd.to_string();
        async move {
            let resp = req.send().await.expect("exec");
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.expect("exec json");
            assert_eq!(status, 200, "exec `{cmd_owned}` ({status}): {v}");
            assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd_owned}`: {v}");
            v["stdout"].as_str().unwrap_or_default().trim().to_string()
        }
    };

    // 1. Daytona v0 lifecycle + toolbox API on Node A (also extracts guest busybox
    //    for building our arm64 OCI image!).
    let dt_created: Value = client
        .post(format!("{base_a}/api/sandbox"))
        .json(&json!({ "snapshot": "base" }))
        .send()
        .await
        .expect("daytona create")
        .json()
        .await
        .expect("daytona create json");
    let dt_id = dt_created["id"]
        .as_str()
        .unwrap_or_else(|| panic!("daytona create: {dt_created}\n{}", read_log(&log_a)))
        .to_string();

    let dt_exec: Value = client
        .post(format!("{base_a}/api/toolbox/{dt_id}/process/execute"))
        .json(&json!({ "command": "echo daytona-wasm-ok > /tmp/dt.txt && cat /tmp/dt.txt" }))
        .send()
        .await
        .expect("daytona exec")
        .json()
        .await
        .expect("daytona exec json");
    assert_eq!(dt_exec["exitCode"].as_i64(), Some(0), "{dt_exec}");
    assert_eq!(
        dt_exec["result"].as_str().unwrap_or_default().trim(),
        "daytona-wasm-ok"
    );

    let dt_dl = client
        .get(format!(
            "{base_a}/api/toolbox/{dt_id}/files/download?path=/tmp/dt.txt"
        ))
        .send()
        .await
        .expect("daytona download")
        .text()
        .await
        .expect("daytona download text");
    assert_eq!(dt_dl.trim(), "daytona-wasm-ok");

    let busybox = client
        .get(format!(
            "{base_a}/api/toolbox/{dt_id}/files/download?path=/bin/busybox"
        ))
        .send()
        .await
        .expect("download busybox")
        .bytes()
        .await
        .expect("busybox bytes")
        .to_vec();
    assert!(busybox.starts_with(b"\x7fELF"), "expected ELF busybox");

    // Daytona stop (pause) -> get (stopped) -> start (resume) -> verify state preserved.
    let dt_stop = client
        .post(format!("{base_a}/api/sandbox/{dt_id}/stop"))
        .send()
        .await
        .expect("daytona stop");
    assert!(
        dt_stop.status().is_success(),
        "daytona stop: {}",
        dt_stop.status()
    );
    let dt_info: Value = client
        .get(format!("{base_a}/api/sandbox/{dt_id}"))
        .send()
        .await
        .expect("daytona get")
        .json()
        .await
        .expect("daytona get json");
    assert_eq!(dt_info["state"].as_str(), Some("stopped"), "{dt_info}");
    let dt_start = client
        .post(format!("{base_a}/api/sandbox/{dt_id}/start"))
        .send()
        .await
        .expect("daytona start");
    assert!(
        dt_start.status().is_success(),
        "daytona start: {}",
        dt_start.status()
    );
    let dt_after = client
        .get(format!(
            "{base_a}/api/toolbox/{dt_id}/files/download?path=/tmp/dt.txt"
        ))
        .send()
        .await
        .expect("daytona download after start")
        .text()
        .await
        .expect("text");
    assert_eq!(dt_after.trim(), "daytona-wasm-ok");

    // 2. Sandbox process listing + command history (`/processes`, `/commands`, `/commands/{n}`)
    //    plus forward TCP (`ih2-tcp/1`) and reverse TCP (`ih2-reverse/1`) tunnels on `dt_id`.
    let procs: Value = client
        .get(format!("{base_a}/sandboxes/{dt_id}/processes"))
        .send()
        .await
        .expect("processes")
        .json()
        .await
        .expect("processes json");
    let proc_list = procs["processes"]
        .as_array()
        .or_else(|| procs.as_array())
        .expect("processes array");
    assert!(
        proc_list
            .iter()
            .any(|p| p.to_string().contains("agentd") || p.to_string().contains("init")),
        "expected live guest processes: {procs}"
    );

    assert_eq!(
        exec(&base_a, &dt_id, "echo cmd-history-probe").await,
        "cmd-history-probe"
    );
    let cmds: Value = client
        .get(format!("{base_a}/sandboxes/{dt_id}/commands"))
        .send()
        .await
        .expect("commands")
        .json()
        .await
        .expect("commands json");
    let cmd_arr = cmds["commands"]
        .as_array()
        .or_else(|| cmds.as_array())
        .expect("commands array");
    assert!(!cmd_arr.is_empty(), "expected command history: {cmds}");
    let cmd1: Value = client
        .get(format!("{base_a}/sandboxes/{dt_id}/commands/1"))
        .send()
        .await
        .expect("command 1")
        .json()
        .await
        .expect("command 1 json");
    assert_eq!(
        cmd1["exit_code"]
            .as_i64()
            .or_else(|| cmd1["exitCode"].as_i64()),
        Some(0),
        "{cmd1}"
    );

    // Forward TCP tunnel (`ih2-tcp/1`): guest listens on 127.0.0.1:9100.
    assert_eq!(
        exec(
            &base_a,
            &dt_id,
            "setsid sh -c 'echo hello-via-tcp-tunnel | nc -l -p 9100' </dev/null >/dev/null 2>&1 & echo ok"
        )
        .await,
        "ok"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut fwd = tokio::net::TcpStream::connect(("127.0.0.1", port_a))
        .await
        .expect("connect tcp tunnel");
    let fwd_req = format!(
        "GET /sandboxes/{dt_id}/ports/9100/tcp HTTP/1.1\r\n\
         Host: 127.0.0.1:{port_a}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: ih2-tcp/1\r\n\r\n"
    );
    fwd.write_all(fwd_req.as_bytes()).await.expect("write fwd");
    let mut fwd_buf = Vec::new();
    fwd.read_to_end(&mut fwd_buf).await.expect("read fwd");
    let fwd_text = String::from_utf8_lossy(&fwd_buf);
    assert!(
        fwd_text.starts_with("HTTP/1.1 101") && fwd_text.contains("hello-via-tcp-tunnel"),
        "unexpected forward TCP tunnel output: {fwd_text}"
    );

    // Reverse TCP tunnel (`ih2-reverse/1`): host opens tunnel for guest port 9200,
    // guest connects to its own 127.0.0.1:9200, sends ping, receives host pong.
    let mut rev = tokio::net::TcpStream::connect(("127.0.0.1", port_a))
        .await
        .expect("connect reverse tunnel");
    let rev_req = format!(
        "GET /sandboxes/{dt_id}/ports/9200/reverse HTTP/1.1\r\n\
         Host: 127.0.0.1:{port_a}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: ih2-reverse/1\r\n\r\n"
    );
    rev.write_all(rev_req.as_bytes()).await.expect("write rev");
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = rev.read(&mut b).await.expect("read rev header");
        assert!(n > 0, "EOF before 101 headers");
        head.push(b[0]);
    }
    let head_str = String::from_utf8_lossy(&head);
    assert!(head_str.starts_with("HTTP/1.1 101"), "{head_str}");

    let guest_task = tokio::spawn({
        let client = client.clone();
        let base_a = base_a.clone();
        let dt_id = dt_id.clone();
        async move {
            client
                .post(format!("{base_a}/sandboxes/{dt_id}/exec"))
                .json(&json!({
                    "cmd": "printf 'guest-ping\\n' | nc -w 5 127.0.0.1 9200",
                    "timeout_secs": 15,
                }))
                .send()
                .await
                .expect("guest reverse exec")
                .json::<Value>()
                .await
                .expect("json")
        }
    });
    // First byte after 101 is `REVERSE_ACCEPTED` (`b'+'`), followed by guest bytes.
    let mut accepted = [0u8; 1];
    if let Err(err) = rev.read_exact(&mut accepted).await {
        let guest_out = guest_task.await.expect("guest task");
        panic!(
            "reverse tunnel accepted byte failed: {err}; guest={guest_out}; log_a:\n{}",
            read_log(&log_a)
        );
    }
    assert_eq!(accepted[0], ih2_guest_agent::REVERSE_ACCEPTED);
    let mut ping = vec![0u8; b"guest-ping\n".len()];
    rev.read_exact(&mut ping).await.expect("guest ping");
    assert_eq!(ping, b"guest-ping\n");
    rev.write_all(b"host-pong\n").await.expect("write pong");
    rev.shutdown().await.expect("shutdown rev");
    let guest_out = guest_task.await.expect("guest task");
    assert_eq!(
        guest_out["stdout"].as_str().unwrap_or_default().trim(),
        "host-pong",
        "guest reverse exec: {guest_out}"
    );

    let dt_del = client
        .delete(format!("{base_a}/api/sandbox/{dt_id}"))
        .send()
        .await
        .expect("daytona delete");
    assert!(dt_del.status().is_success());

    // 3. Cross-node shared OCI template (`<store>/wasm-images/` + `<store>/wasm-built/`):
    //    Node A builds `shared-oci` from an in-process OCI registry; Node B adopts
    //    it on demand (create AND cross-node pause/resume of a `shared-oci` sandbox!).
    let sha = |bytes: &[u8]| -> String {
        let h: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{h}")
    };
    let gz = GzEncoder::new(Vec::new(), Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for dir in ["bin", "etc", "app"] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_cksum();
        tar.append_data(&mut h, dir, std::io::empty()).unwrap();
    }
    let mut add_file = |path: &str, mode: u32, data: &[u8]| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(mode);
        h.set_size(data.len() as u64);
        h.set_cksum();
        tar.append_data(&mut h, path, data).unwrap();
    };
    add_file("bin/busybox", 0o755, &busybox);
    add_file("app/banner.txt", 0o644, b"shared-oci-across-nodes\n");
    for applet in ["sh", "echo", "cat", "env"] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        h.set_cksum();
        tar.append_link(&mut h, format!("bin/{applet}"), "busybox")
            .unwrap();
    }
    let layer = tar.into_inner().unwrap().finish().unwrap();
    let layer_digest = sha(&layer);
    let cfg = serde_json::to_vec(&json!({
        "architecture": "arm64",
        "os": "linux",
        "config": {
            "Env": ["APP_MODE=shared-oci-arm64", "PATH=/bin:/usr/bin"],
            "WorkingDir": "/app",
        }
    }))
    .unwrap();
    let cfg_digest = sha(&cfg);
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": { "digest": cfg_digest, "size": cfg.len() },
        "layers": [{ "digest": layer_digest, "size": layer.len() }],
    }))
    .unwrap();
    let mut blobs = HashMap::new();
    blobs.insert(layer_digest, layer);
    blobs.insert(cfg_digest, cfg);
    #[derive(Clone)]
    struct Reg {
        manifest: Vec<u8>,
        blobs: Arc<HashMap<String, Vec<u8>>>,
    }
    let reg = Reg {
        manifest,
        blobs: Arc::new(blobs),
    };
    let reg_app = axum::Router::new()
        .route(
            "/v2/{org}/{repo}/manifests/{reference}",
            get(|AxumState(r): AxumState<Reg>| async move {
                (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        "application/vnd.oci.image.manifest.v1+json",
                    )],
                    r.manifest,
                )
            }),
        )
        .route(
            "/v2/{org}/{repo}/blobs/{digest}",
            get(
                |AxumState(r): AxumState<Reg>,
                 AxumPath((_, _, digest)): AxumPath<(String, String, String)>| async move {
                    match r.blobs.get(&digest) {
                        Some(b) => (StatusCode::OK, b.clone()).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .with_state(reg);
    let reg_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind registry");
    let reg_addr = reg_listener.local_addr().unwrap();
    let reg_task = tokio::spawn(async move {
        let _ = axum::serve(reg_listener, reg_app).await;
    });

    // Build `shared-oci` on Node A.
    let build_resp = client
        .post(format!("{base_a}/templates"))
        .json(&json!({
            "templateID": "shared-oci",
            "image": format!("{reg_addr}/org/shared:v1"),
        }))
        .send()
        .await
        .expect("build template on node-a");
    assert_eq!(
        build_resp.status().as_u16(),
        202,
        "build template: {} {}\n{}",
        build_resp.status(),
        build_resp.text().await.unwrap_or_default(),
        read_log(&log_a)
    );
    let build_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list: Value = client
            .get(format!("{base_a}/templates"))
            .send()
            .await
            .expect("list templates on node-a")
            .json()
            .await
            .expect("templates json");
        if let Some(entry) = list.as_array().and_then(|arr| {
            arr.iter()
                .find(|t| t["templateID"].as_str() == Some("shared-oci"))
        }) {
            let st = entry["buildStatus"].as_str().unwrap_or_default();
            if st == "ready" {
                break;
            }
            assert_ne!(
                st,
                "error",
                "shared-oci build failed: {entry}\n{}",
                read_log(&log_a)
            );
        }
        assert!(
            Instant::now() < build_deadline,
            "shared-oci build timed out: {list}\n{}",
            read_log(&log_a)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        shared_store
            .join("wasm-built")
            .join("shared-oci.json")
            .is_file(),
        "expected shared-oci.json in wasm-built/"
    );
    assert!(
        walk(&shared_store.join("built")).is_empty(),
        "VM built/ directory must remain untouched"
    );

    // Node B immediately creates a sandbox from `shared-oci` (on-demand adoption!).
    let sbx_b: Value = client
        .post(format!("{base_b}/sandboxes"))
        .json(&json!({ "templateID": "shared-oci", "timeout": 180 }))
        .send()
        .await
        .expect("create shared-oci on node-b")
        .json()
        .await
        .expect("sbx_b json");
    let sbx_b_id = sbx_b["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("sbx_b: {sbx_b}\n{}", read_log(&log_b)))
        .to_string();
    assert_eq!(
        exec(&base_b, &sbx_b_id, "cat /app/banner.txt && echo $APP_MODE").await,
        "shared-oci-across-nodes\nshared-oci-arm64"
    );

    // Create a `shared-oci` sandbox on Node A, pause into shared store, resume on Node B!
    let sbx_a: Value = client
        .post(format!("{base_a}/sandboxes"))
        .json(&json!({ "templateID": "shared-oci", "timeout": 180 }))
        .send()
        .await
        .expect("create shared-oci on node-a")
        .json()
        .await
        .expect("sbx_a json");
    let sbx_a_id = sbx_a["sandboxID"].as_str().expect("sbx_a_id").to_string();
    assert_eq!(
        exec(
            &base_a,
            &sbx_a_id,
            "echo migrated-oci > /tmp/oci.txt && echo ok"
        )
        .await,
        "ok"
    );
    let pause_oci = client
        .post(format!("{base_a}/sandboxes/{sbx_a_id}/pause"))
        .send()
        .await
        .expect("pause shared-oci on node-a");
    assert_eq!(pause_oci.status().as_u16(), 204, "{}", read_log(&log_a));
    let resume_oci = client
        .post(format!("{base_b}/sandboxes/{sbx_a_id}/resume"))
        .send()
        .await
        .expect("resume shared-oci on node-b");
    assert_eq!(resume_oci.status().as_u16(), 201, "{}", read_log(&log_b));
    assert_eq!(
        exec(
            &base_b,
            &sbx_a_id,
            "cat /tmp/oci.txt && cat /app/banner.txt"
        )
        .await,
        "migrated-oci\nshared-oci-across-nodes"
    );

    let _ = client
        .delete(format!("{base_b}/sandboxes/{sbx_b_id}"))
        .send()
        .await;
    let _ = client
        .delete(format!("{base_b}/sandboxes/{sbx_a_id}"))
        .send()
        .await;
    reg_task.abort();
    let _ = node_a.kill();
    let _ = node_a.wait();
    let _ = node_b.kill();
    let _ = node_b.wait();
}

/// Shared `--snapshot-store` offline backup + path relocation (`tools/backup-snapshot-store.py`),
/// shared step-build `COPY` uploads (`<store>/uploads/`), and lifecycle webhooks
/// (`POST /events/webhooks`) on `--backend wasm` under `--require-wasm-confinement`:
/// 1. Registers a webhook for `sandbox.lifecycle.{created,paused,resumed,killed}` and verifies
///    real deliveries across create and pause.
/// 2. Builds an OCI template (`reloc-oci` -> `<store>/wasm-built/reloc-oci.json` +
///    `<store>/wasm-images/`) AND a step-built template with a `COPY` upload (`step-reloc` ->
///    upload stored in `<store>/uploads/`, snapshot in `<store>/wasm-snapshots/`).
/// 3. Pauses a live sandbox into `<store>/paused/<id>.iusnap`, verifies `backup-snapshot-store.py`
///    refuses offline backup while the daemon holds `.backup.lock`, then stops the daemon cleanly
///    with `SIGTERM`.
/// 4. Runs `tools/backup-snapshot-store.py`'s `offline_lock` + `make_bundle` + `extract_bundle` +
///    `relocate` + `publish` to relocate `<store_a>` to a brand-new path `<store_b>`, verifies
///    `wasm-built/reloc-oci.json`'s `initramfs` path is rewritten into `<store_b>` (and that a
///    store-escaping `initramfs` is refused), and deletes `<store_a>` completely.
/// 5. Starts a fresh `--backend wasm` node pointing ONLY at `<store_b>`, resumes the paused
///    sandbox with its files intact, and creates working sandboxes from both the relocated OCI
///    template and the relocated step-built template.
#[tokio::test]
async fn wasm_shared_store_backup_relocation_step_build_uploads_and_webhooks() {
    use axum::extract::{Path as AxumPath, State as AxumState};
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex as StdMutex};

    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("backup-reloc");
    let store_a = scratch.base.join("store-a");
    let store_b = scratch.base.join("store-b");
    let work_dir = scratch.base.join("backup-work");
    std::fs::create_dir_all(&work_dir).expect("work dir");

    let spawn_node = |label: &str, store_dir: &Path| {
        let api_port = free_port();
        let proxy_port = free_port();
        let proc_dir = scratch.base.join(format!("wasm-{label}"));
        let log_path = scratch.base.join(format!("daemon-{label}.log"));
        let log_file = std::fs::File::create(&log_path).expect("log file");
        let log_err = log_file.try_clone().expect("clone log");
        let child = Command::new(env!("CARGO_BIN_EXE_ih2-sandboxd"))
            .env_remove("IH2_KERNEL")
            .env_remove("IH2_INITRD")
            .env_remove("IH2_CLUSTER_TOKEN")
            .env_remove("IH2_IU")
            .env_remove("IH2_WASM_KERNEL")
            .env_remove("IH2_WASM_AGENTD")
            .arg("--backend")
            .arg("wasm")
            .arg("--wasm-iu")
            .arg(&iu)
            .arg("--wasm-kernel")
            .arg(&kernel)
            .arg("--guest-agent")
            .arg(&agent)
            .arg("--process-dir")
            .arg(&proc_dir)
            .arg("--snapshot-store")
            .arg(store_dir)
            .args([
                "--port",
                &api_port.to_string(),
                "--proxy-port",
                &proxy_port.to_string(),
                "--network",
                "--memory-mb",
                "256",
                "--require-wasm-confinement",
                "--allow-private-registries",
                "--allow-private-webhooks",
            ])
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .expect("spawn ih2-sandboxd");
        (child, api_port, log_path)
    };

    let client = ih2_tls::http_client_new();
    let read_log = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    async fn wait_ready(client: &reqwest::Client, child: &mut Child, base: &str, log_p: &Path) {
        let read_log = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                panic!("ih2-sandboxd exited early ({status}):\n{}", read_log(log_p));
            }
            if client
                .get(format!("{base}/sandboxes"))
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "ih2-sandboxd did not become ready:\n{}",
                read_log(log_p)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // Webhook collector on loopback.
    let hook_events: Arc<StdMutex<Vec<Value>>> = Arc::new(StdMutex::new(Vec::new()));
    let hook_app = axum::Router::new()
        .route(
            "/hook",
            post(
                |AxumState(ev): AxumState<Arc<StdMutex<Vec<Value>>>>, body: String| async move {
                    if let Ok(v) = serde_json::from_str::<Value>(&body) {
                        ev.lock().unwrap().push(v);
                    }
                    StatusCode::OK
                },
            ),
        )
        .with_state(Arc::clone(&hook_events));
    let hook_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind webhook");
    let hook_addr = hook_listener.local_addr().unwrap();
    let hook_task = tokio::spawn(async move {
        let _ = axum::serve(hook_listener, hook_app).await;
    });

    let (mut node1, port1, log1) = spawn_node("n1", &store_a);
    let base1 = format!("http://127.0.0.1:{port1}");
    wait_ready(&client, &mut node1, &base1, &log1).await;

    let exec = |base: &str, id: &str, cmd: &str| {
        let req = client
            .post(format!("{base}/sandboxes/{id}/exec"))
            .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
        let cmd_owned = cmd.to_string();
        async move {
            let resp = req.send().await.expect("exec");
            let status = resp.status().as_u16();
            let v: Value = resp.json().await.expect("exec json");
            assert_eq!(status, 200, "exec `{cmd_owned}` ({status}): {v}");
            assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd_owned}`: {v}");
            v["stdout"].as_str().unwrap_or_default().trim().to_string()
        }
    };

    // 1. Register lifecycle webhook.
    let hook_resp = client
        .post(format!("{base1}/events/webhooks"))
        .json(&json!({
            "name": "wasm-lifecycle",
            "url": format!("http://{hook_addr}/hook"),
            "events": [
                "sandbox.lifecycle.created",
                "sandbox.lifecycle.paused",
                "sandbox.lifecycle.resumed",
                "sandbox.lifecycle.killed",
            ],
            "signatureSecret": "wasm-webhook-secret-1234",
        }))
        .send()
        .await
        .expect("register webhook");
    assert_eq!(
        hook_resp.status().as_u16(),
        201,
        "register webhook: {}",
        hook_resp.text().await.unwrap_or_default()
    );

    // 2. Create sandbox, extract busybox, write state that must survive backup + relocation.
    let sbx: Value = client
        .post(format!("{base1}/sandboxes"))
        .json(&json!({ "templateID": "base", "timeout": 300 }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let sbx_id = sbx["sandboxID"].as_str().expect("sbx_id").to_string();
    assert_eq!(
        exec(
            &base1,
            &sbx_id,
            "echo survived-backup > /tmp/recovered.txt && echo ok"
        )
        .await,
        "ok"
    );
    let busybox = client
        .get(format!(
            "{base1}/api/toolbox/{sbx_id}/files/download?path=/bin/busybox"
        ))
        .send()
        .await
        .expect("download busybox")
        .bytes()
        .await
        .expect("busybox bytes")
        .to_vec();
    assert!(busybox.starts_with(b"\x7fELF"));

    // 3. Build an OCI template (`reloc-oci`) into `<store_a>/wasm-built/` + `<store_a>/wasm-images/`.
    let sha = |bytes: &[u8]| -> String {
        let h: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{h}")
    };
    let gz = GzEncoder::new(Vec::new(), Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for dir in ["bin", "etc", "app"] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_cksum();
        tar.append_data(&mut h, dir, std::io::empty()).unwrap();
    }
    let mut add_file = |path: &str, mode: u32, data: &[u8]| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(mode);
        h.set_size(data.len() as u64);
        h.set_cksum();
        tar.append_data(&mut h, path, data).unwrap();
    };
    add_file("bin/busybox", 0o755, &busybox);
    add_file("app/banner.txt", 0o644, b"relocated-oci-ok\n");
    for applet in ["sh", "echo", "cat"] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        h.set_cksum();
        tar.append_link(&mut h, format!("bin/{applet}"), "/bin/busybox")
            .unwrap();
    }
    let layer = tar.into_inner().unwrap().finish().unwrap();
    let layer_digest = sha(&layer);
    let cfg = serde_json::to_vec(&json!({
        "architecture": "arm64",
        "os": "linux",
        "config": {
            "Env": ["PATH=/bin:/usr/bin"],
            "WorkingDir": "/app",
            "Cmd": ["/bin/sh"],
        }
    }))
    .unwrap();
    let cfg_digest = sha(&cfg);
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": { "digest": cfg_digest, "size": cfg.len() },
        "layers": [{ "digest": layer_digest, "size": layer.len() }],
    }))
    .unwrap();
    #[derive(Clone)]
    struct MiniReg {
        manifest: Vec<u8>,
        blobs: Arc<HashMap<String, Vec<u8>>>,
    }
    let reg = MiniReg {
        manifest,
        blobs: Arc::new(HashMap::from([(cfg_digest, cfg), (layer_digest, layer)])),
    };
    let reg_app = axum::Router::new()
        .route("/v2/", get(|| async { StatusCode::OK }))
        .route(
            "/v2/{org}/{repo}/manifests/{ref_}",
            get(|AxumState(r): AxumState<MiniReg>| async move {
                (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        "application/vnd.oci.image.manifest.v1+json",
                    )],
                    r.manifest,
                )
            }),
        )
        .route(
            "/v2/{org}/{repo}/blobs/{digest}",
            get(
                |AxumState(r): AxumState<MiniReg>,
                 AxumPath((_o, _r, d)): AxumPath<(String, String, String)>| async move {
                    match r.blobs.get(&d) {
                        Some(b) => (StatusCode::OK, b.clone()).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .with_state(reg);
    let reg_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind reg");
    let reg_addr = reg_listener.local_addr().unwrap();
    let reg_task = tokio::spawn(async move {
        let _ = axum::serve(reg_listener, reg_app).await;
    });

    let build_oci = client
        .post(format!("{base1}/templates"))
        .json(&json!({
            "templateID": "reloc-oci",
            "image": format!("{reg_addr}/org/reloc:v1"),
        }))
        .send()
        .await
        .expect("build reloc-oci");
    assert_eq!(build_oci.status().as_u16(), 202);
    let dl = Instant::now() + Duration::from_secs(30);
    loop {
        let list: Value = client
            .get(format!("{base1}/templates"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(e) = list.as_array().and_then(|a| {
            a.iter()
                .find(|t| t["templateID"].as_str() == Some("reloc-oci"))
        }) {
            if e["buildStatus"].as_str() == Some("ready") {
                break;
            }
            assert_ne!(e["buildStatus"].as_str(), Some("error"), "{e}");
        }
        assert!(
            Instant::now() < dl,
            "reloc-oci timed out:\n{}",
            read_log(&log1)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 4. Step build (`step-reloc`) with COPY upload stored in `<store_a>/uploads/`.
    let copy_gz = GzEncoder::new(Vec::new(), Compression::fast());
    let mut copy_tar = tar::Builder::new(copy_gz);
    let copy_data = b"copied-into-shared-store\n";
    let mut ch = tar::Header::new_gnu();
    ch.set_entry_type(tar::EntryType::Regular);
    ch.set_mode(0o644);
    ch.set_size(copy_data.len() as u64);
    ch.set_cksum();
    copy_tar
        .append_data(&mut ch, "hello.txt", &copy_data[..])
        .unwrap();
    let copy_bytes = copy_tar.into_inner().unwrap().finish().unwrap();
    let files_hash: String = Sha256::digest(&copy_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let req_step: Value = client
        .post(format!("{base1}/v3/templates"))
        .json(&json!({ "name": "step-reloc" }))
        .send()
        .await
        .expect("v3 templates")
        .json()
        .await
        .expect("v3 json");
    let step_build_id = req_step["buildID"].as_str().expect("buildID").to_string();
    let link: Value = client
        .get(format!("{base1}/templates/step-reloc/files/{files_hash}"))
        .send()
        .await
        .expect("file link")
        .json()
        .await
        .expect("link json");
    let upload_url = link["url"].as_str().expect("upload url");
    let put = client
        .put(upload_url)
        .body(copy_bytes)
        .send()
        .await
        .expect("upload copy tar");
    assert_eq!(put.status().as_u16(), 200);
    // Verify the COPY upload landed in `<store_a>/uploads/` (shared across wasm nodes!).
    assert!(
        !walk(&store_a.join("uploads")).is_empty(),
        "expected wasm COPY upload under shared <store>/uploads/"
    );
    let start_step = client
        .post(format!(
            "{base1}/v2/templates/step-reloc/builds/{step_build_id}"
        ))
        .json(&json!({
            "fromTemplate": "base",
            "steps": [
                { "type": "WORKDIR", "args": ["/app"] },
                { "type": "COPY", "args": ["hello.txt", "/app/hello.txt"], "filesHash": files_hash },
                { "type": "RUN", "args": ["echo step-reloc-ok >> /app/hello.txt"] },
            ],
        }))
        .send()
        .await
        .expect("start step build");
    assert_eq!(start_step.status().as_u16(), 202);
    let dl = Instant::now() + Duration::from_secs(45);
    loop {
        let st: Value = client
            .get(format!(
                "{base1}/templates/step-reloc/builds/{step_build_id}/status"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        match st["status"].as_str() {
            Some("ready") => break,
            Some("error") => panic!("step-reloc failed: {st}\n{}", read_log(&log1)),
            _ => {
                assert!(Instant::now() < dl, "step-reloc timed out: {st}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    // 5. Pause sandbox into `<store_a>/paused/<id>.iusnap` and verify webhooks fired.
    let pause = client
        .post(format!("{base1}/sandboxes/{sbx_id}/pause"))
        .send()
        .await
        .expect("pause");
    assert_eq!(pause.status().as_u16(), 204, "{}", read_log(&log1));

    let hook_dl = Instant::now() + Duration::from_secs(10);
    loop {
        let types: Vec<String> = hook_events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e["type"].as_str().map(str::to_string))
            .collect();
        if types.iter().any(|t| t == "sandbox.lifecycle.created")
            && types.iter().any(|t| t == "sandbox.lifecycle.paused")
        {
            break;
        }
        assert!(
            Instant::now() < hook_dl,
            "missing webhook events: {types:?}\n{}",
            read_log(&log1)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 6. Verify `tools/backup-snapshot-store.py` refuses backup while Node 1 is live,
    //    then cleanly stops Node 1 (SIGTERM), bundles + relocates `<store_a>` -> `<store_b>`,
    //    and deletes `<store_a>` completely!
    let backup_tool = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/backup-snapshot-store.py")
        .canonicalize()
        .expect("backup-snapshot-store.py");
    // A raw string: a `\` line continuation would strip Python's indentation.
    let py_check_locked = r#"
import importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location('b', sys.argv[1])
b = importlib.util.module_from_spec(spec); spec.loader.exec_module(b)
try:
    with b.offline_lock(Path(sys.argv[2])):
        sys.exit(2)
except ValueError as e:
    assert 'stop every store node' in str(e), e
    print('locked-ok')
"#;
    let locked_out = Command::new("python3")
        .args(["-c", py_check_locked])
        .arg(&backup_tool)
        .arg(&store_a)
        .output()
        .expect("python3 locked check");
    assert!(
        locked_out.status.success(),
        "expected offline_lock refusal while live: stdout={} stderr={}",
        String::from_utf8_lossy(&locked_out.stdout),
        String::from_utf8_lossy(&locked_out.stderr)
    );

    // Stop Node 1 cleanly with SIGTERM so `.backup.lock` is released.
    let pid1 = i32::try_from(node1.id()).expect("pid1");
    assert_eq!(unsafe { libc::kill(pid1, libc::SIGTERM) }, 0);
    let exit_dl = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(st) = node1.try_wait().expect("try_wait node1") {
            assert!(
                st.success(),
                "node1 SIGTERM exit: {st}\n{}",
                read_log(&log1)
            );
            break;
        }
        assert!(Instant::now() < exit_dl, "node1 did not exit on SIGTERM");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Bundle, extract, relocate, and publish `<store_a>` -> `<store_b>`, plus verify
    // `dependencies()` refuses an escaping `wasm-built` initramfs path.
    let py_relocate = r#"
import importlib.util, json, sys, tempfile
from pathlib import Path
spec = importlib.util.spec_from_file_location('b', sys.argv[1])
b = importlib.util.module_from_spec(spec); spec.loader.exec_module(b)
src, dst, work = Path(sys.argv[2]).resolve(strict=True), Path(sys.argv[3]).resolve(), Path(sys.argv[4]).resolve()
bundle = work / 'store.tar.gz'
staging = work / 'staging'
staging.mkdir(mode=0o700)
with b.offline_lock(src):
    manifest = b.make_bundle(src, bundle, 1 << 32)
assert 'wasm-built/reloc-oci.json' in manifest['files'], manifest['files'].keys()
assert 'wasm-snapshots/step-reloc.json' in manifest['files'], manifest['files'].keys()
extracted = b.extract_bundle(bundle, staging, 1 << 32)
b.relocate(staging, dst, extracted)
b.publish(staging, dst)
reloc_meta = json.loads((dst / 'wasm-built/reloc-oci.json').read_text())
assert reloc_meta['initramfs'].startswith(str(dst / 'wasm-images') + '/'), reloc_meta
assert Path(reloc_meta['initramfs']).is_file(), reloc_meta
# Verify dependencies() rejects an initramfs path escaping the store root.
with tempfile.TemporaryDirectory() as bad:
    bad_root = Path(bad)
    (bad_root / 'wasm-built').mkdir()
    outside = work / 'outside.cpio'
    outside.write_bytes(b'x')
    (bad_root / 'wasm-built/evil.json').write_text(json.dumps({
        'image': 'x', 'digest': 'sha256:0', 'initramfs': str(outside)
    }))
    m = b.scan(bad_root, 1 << 20)
    try:
        b.dependencies(bad_root, m)
        sys.exit(3)
    except ValueError as e:
        assert 'escapes store' in str(e), e
print('relocated-ok')
"#;
    let reloc_out = Command::new("python3")
        .args(["-c", py_relocate])
        .arg(&backup_tool)
        .arg(&store_a)
        .arg(&store_b)
        .arg(&work_dir)
        .output()
        .expect("python3 relocate");
    assert!(
        reloc_out.status.success(),
        "backup relocate failed: stdout={} stderr={}",
        String::from_utf8_lossy(&reloc_out.stdout),
        String::from_utf8_lossy(&reloc_out.stderr)
    );

    // Delete `<store_a>` completely so Node 2 MUST rely exclusively on `<store_b>`.
    std::fs::remove_dir_all(&store_a).expect("remove original store_a");
    assert!(!store_a.exists());

    // 7. Start fresh Node 2 pointing ONLY at relocated `<store_b>`.
    let (mut node2, port2, log2) = spawn_node("n2", &store_b);
    let base2 = format!("http://127.0.0.1:{port2}");
    wait_ready(&client, &mut node2, &base2, &log2).await;

    // Resume the paused sandbox from relocated `<store_b>`.
    let res = client
        .post(format!("{base2}/sandboxes/{sbx_id}/resume"))
        .send()
        .await
        .expect("resume on node2");
    assert_eq!(res.status().as_u16(), 201, "{}", read_log(&log2));
    assert_eq!(
        exec(&base2, &sbx_id, "cat /tmp/recovered.txt").await,
        "survived-backup"
    );

    // Create sandbox from relocated `reloc-oci` OCI template.
    let oci_sbx: Value = client
        .post(format!("{base2}/sandboxes"))
        .json(&json!({ "templateID": "reloc-oci", "timeout": 180 }))
        .send()
        .await
        .expect("create reloc-oci")
        .json()
        .await
        .expect("reloc-oci json");
    let oci_id = oci_sbx["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("reloc-oci create: {oci_sbx}\n{}", read_log(&log2)))
        .to_string();
    assert_eq!(
        exec(&base2, &oci_id, "cat /app/banner.txt").await,
        "relocated-oci-ok"
    );

    // Create sandbox from relocated `step-reloc` step-built template.
    let step_sbx: Value = client
        .post(format!("{base2}/sandboxes"))
        .json(&json!({ "templateID": "step-reloc", "timeout": 180 }))
        .send()
        .await
        .expect("create step-reloc")
        .json()
        .await
        .expect("step-reloc json");
    let step_id = step_sbx["sandboxID"]
        .as_str()
        .unwrap_or_else(|| panic!("step-reloc create: {step_sbx}\n{}", read_log(&log2)))
        .to_string();
    assert_eq!(
        exec(&base2, &step_id, "cat /app/hello.txt").await,
        "copied-into-shared-store\nstep-reloc-ok"
    );

    for id in [&sbx_id, &oci_id, &step_id] {
        let _ = client
            .delete(format!("{base2}/sandboxes/{id}"))
            .send()
            .await;
    }
    reg_task.abort();
    hook_task.abort();
    let _ = node2.kill();
    let _ = node2.wait();
}

/// Every file under `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}
