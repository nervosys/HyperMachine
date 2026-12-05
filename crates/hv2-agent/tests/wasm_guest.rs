//! The guest agent in a wasm machine: unkernel's Linux run by IronUnkernel's
//! `iu`, started, driven through [`AgentVM`] over vsock, and stopped.
//!
//! Needs three files, named by the environment:
//! - `HV2_IU`: IronUnkernel's `iu`;
//! - `HV2_WASM_KERNEL`: `unkernel.wasm`;
//! - `HV2_WASM_AGENTD`: `hv2-guest-agentd` built static for aarch64 Linux.
//!
//! Without them this prints `skipping:` and passes: `iu` runs only on x86-64
//! Linux and macOS, and comes from another repository.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hv2_agent::wasm_guest::{WasmGuest, WasmGuestConfig};
use hv2_agent::{AgentVM, CapabilitySet};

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

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_in_a_wasm_machine_runs_commands_and_stops_with_it() {
    let Some((iu, kernel, agent)) = files() else {
        return;
    };
    let run = std::env::temp_dir().join(format!("hv2-wasm-{}", std::process::id()));
    let config = WasmGuestConfig::new(iu, kernel, agent, &run);

    let started = Instant::now();
    let guest = WasmGuest::start(&config).expect("iu starts");
    let version = guest
        .wait_ready(Duration::from_secs(90))
        .expect("the agent answers");
    eprintln!("agent {version} ready in {:.2?}", started.elapsed());
    let socket = guest.socket().to_path_buf();

    let vm = AgentVM::from_wasm(guest, CapabilitySet::all(), 256 << 20);
    assert!(vm.is_process(), "run by a host process, not a VM");
    assert!(vm.try_vm().is_none());

    let timeout = Duration::from_secs(30);
    let uname = vm
        .exec_in_guest("/bin/uname", &["-m".to_string()], timeout)
        .await
        .expect("uname runs");
    assert_eq!(
        uname.stdout, "aarch64\n",
        "the guest's architecture, not the host's"
    );

    let shell = vm
        .exec_in_guest(
            "/bin/sh",
            &[
                "-c".to_string(),
                "echo $((6*7)); echo oops >&2; exit 3".to_string(),
            ],
            timeout,
        )
        .await
        .expect("a shell runs");
    assert_eq!(
        (
            shell.stdout.as_str(),
            shell.stderr.as_str(),
            shell.exit_code
        ),
        ("42\n", "oops\n", Some(3))
    );

    let slow = vm
        .exec_in_guest(
            "/bin/sleep",
            &["30".to_string()],
            Duration::from_millis(500),
        )
        .await;
    match slow {
        Ok(exec) => assert!(exec.timed_out, "{exec:?}"),
        Err(e) => assert!(e.to_string().to_lowercase().contains("time"), "{e}"),
    }

    let console = vm.console_output().await.unwrap_or_default();
    assert!(
        console.contains("listening on vsock port 1024"),
        "the agent said so on the console: {console}"
    );

    vm.stop().await.expect("stops");
    assert!(!socket.exists(), "the socket goes with the machine");
    let _ = std::fs::remove_dir_all(&run);
}
