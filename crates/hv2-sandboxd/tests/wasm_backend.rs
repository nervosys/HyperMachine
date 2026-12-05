//! End-to-end tests for `hv2-sandboxd --backend wasm`: the E2B API and envd
//! driving sandboxes that are wasm machines (unkernel's Linux compiled to
//! WebAssembly, run by IronUnkernel's `iu`), with no VM, no KVM, no root and
//! no namespaces.
//!
//! The sandbox test needs three files, named by the environment: `HV2_IU`
//! (IronUnkernel's `iu`), `HV2_WASM_KERNEL` (`unkernel.wasm`) and
//! `HV2_WASM_AGENTD` (`hv2-guest-agentd` built for aarch64 Linux). Without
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
        let base = std::env::temp_dir().join(format!("hv2-sd-wasm-{name}-{}", std::process::id()));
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

fn daemon(scratch: &Scratch, iu: &Path, kernel: &Path, agent: &Path) -> (Child, u16, PathBuf) {
    let api_port = free_port();
    let log_path = scratch.base.join("daemon.log");
    let log_file = std::fs::File::create(&log_path).expect("log file");
    let log_err = log_file.try_clone().expect("clone log file");
    let child = Command::new(env!("CARGO_BIN_EXE_hv2-sandboxd"))
        .env_remove("HV2_KERNEL")
        .env_remove("HV2_INITRD")
        .env_remove("HV2_CLUSTER_TOKEN")
        .env_remove("HV2_IU")
        .env_remove("HV2_WASM_KERNEL")
        .env_remove("HV2_WASM_AGENTD")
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
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()
        .expect("spawn hv2-sandboxd");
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
    let (mut child, _, log_path) = daemon(&scratch, Path::new("/bin/true"), &kernel, &host_elf);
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
    let output = Command::new(env!("CARGO_BIN_EXE_hv2-sandboxd"))
        .env_remove("HV2_IU")
        .env_remove("HV2_WASM_KERNEL")
        .env_remove("HV2_WASM_AGENTD")
        .args(["--backend", "wasm"])
        .output()
        .expect("run hv2-sandboxd");
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("--wasm-iu"), "{err}");
}

fn files() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let mut found = Vec::new();
    for name in ["HV2_IU", "HV2_WASM_KERNEL", "HV2_WASM_AGENTD"] {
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
async fn e2b_and_envd_drive_a_wasm_machine_and_pausing_is_refused() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let scratch = Scratch::new("e2b");
    let (mut child, api_port, log_path) = daemon(&scratch, &iu, &kernel, &agent);
    let base = format!("http://127.0.0.1:{api_port}");
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            panic!("hv2-sandboxd exited early ({status}):\n{log}");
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
            "hv2-sandboxd did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // autoPause would stop the machine and lose its files: refused at create.
    let refused = client
        .post(format!("{base}/sandboxes"))
        .json(&json!({ "templateID": "base", "timeout": 60, "autoPause": true }))
        .send()
        .await
        .expect("create with autoPause");
    assert_eq!(refused.status(), 400);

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

    let pause = client
        .post(format!("{base}/sandboxes/{id}/pause"))
        .send()
        .await
        .expect("pause");
    assert_eq!(
        pause.status(),
        501,
        "pausing would lose the machine's files"
    );
    let still: Value = client
        .post(format!("{base}/sandboxes/{id}/exec"))
        .json(&json!({ "cmd": "cat /root/envd.txt" }))
        .send()
        .await
        .expect("exec after refused pause")
        .json()
        .await
        .expect("exec json");
    assert_eq!(
        still["stdout"], "via-envd\n",
        "the refused pause left it running"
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
