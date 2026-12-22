//! Verify that keys sent with `VM::send_agent_keys` reach a Linux guest as
//! input events from its own keyboard, apart from the i8042.
//!
//! Set IH2_KERNEL and IH2_INITRD (a kernel with CONFIG_VIRTIO_INPUT and
//! CONFIG_INPUT_EVDEV, and the guest-agent initrd). This is a functional gate,
//! not a benchmark.
use ih2_agent::{AgentVM, Capability, CapabilitySet};
use std::{path::Path, time::Duration};

const NAME: &str = "IronHypervisor agent keyboard";
const KEY_A: u16 = 30;
const EV_KEY: u16 = 1;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("AGENT_KEYBOARD_PROBE_FAILED: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn sh(vm: &AgentVM, script: &str) -> Result<String, String> {
    let output = vm
        .exec_in_guest(
            "/bin/sh",
            &["-c".into(), script.into()],
            Duration::from_secs(15),
        )
        .await
        .map_err(|e| e.to_string())?;
    if output.exit_code != Some(0) || output.timed_out {
        return Err(format!(
            "`{script}` failed: {:?} {}",
            output.exit_code, output.stderr
        ));
    }
    Ok(output.stdout)
}

/// The guest's entry for the agent keyboard in /proc/bus/input/devices.
fn device_entry(devices: &str) -> Option<&str> {
    devices
        .split("\n\n")
        .find(|entry| entry.contains(&format!("N: Name=\"{NAME}\"")))
}

/// `(type, code, value)` of each 24-byte `struct input_event` in `od` output.
fn events(od: &str) -> Vec<(u16, u16, i32)> {
    let bytes: Vec<u8> = od
        .split_whitespace()
        .filter_map(|b| u8::from_str_radix(b, 16).ok())
        .collect();
    let (whole, _) = bytes.as_chunks::<24>();
    whole
        .iter()
        .map(|e| {
            (
                u16::from_le_bytes([e[16], e[17]]),
                u16::from_le_bytes([e[18], e[19]]),
                i32::from_le_bytes([e[20], e[21], e[22], e[23]]),
            )
        })
        .collect()
}

async fn build(kernel: &str, initrd: &str, name: &str) -> Result<AgentVM, String> {
    let mut capabilities = CapabilitySet::default();
    capabilities.add(Capability::GuestExec);
    let vm = AgentVM::builder()
        .name(name)
        .cpu_cores(1)
        .memory_gb(1)
        .capabilities(capabilities)
        .boot_linux(
            kernel,
            Some(initrd),
            "console=ttyS0,115200 nokaslr rdinit=/init quiet loglevel=0",
        )
        .build()
        .await
        .map_err(|e| e.to_string())?;
    let hv = vm.vm();
    hv.attach_vsock_pci(3).await.map_err(|e| e.to_string())?;
    hv.attach_agent_keyboard_pci()
        .await
        .map_err(|e| e.to_string())?;
    if hv.attach_agent_keyboard_pci().await.is_ok() {
        return Err("a second agent keyboard was attached".into());
    }
    Ok(vm)
}

/// Press and release A and check the guest reads exactly that from `event`:
/// four events of 24 bytes, A down, SYN, A up, SYN.
async fn press_a(vm: &AgentVM, event: &str, label: &str) -> Result<(), String> {
    sh(
        vm,
        &format!(
            "rm -f /tmp/ev; setsid sh -c 'dd if=/dev/input/{event} of=/tmp/ev bs=24 count=4'              </dev/null >/dev/null 2>&1 & sleep 0.5; echo reading"
        ),
    )
    .await?;
    let hv = vm.vm();
    let started = std::time::Instant::now();
    hv.send_agent_keys(&[(KEY_A, true)])
        .await
        .map_err(|e| format!("{label} press: {e}"))?;
    hv.send_agent_keys(&[(KEY_A, false)])
        .await
        .map_err(|e| format!("{label} release: {e}"))?;

    let mut got = Vec::new();
    for _ in 0..50 {
        got = events(&sh(vm, "od -An -tx1 -v /tmp/ev 2>/dev/null || true").await?);
        if got.len() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let want = vec![(EV_KEY, KEY_A, 1), (0, 0, 0), (EV_KEY, KEY_A, 0), (0, 0, 0)];
    if got != want {
        return Err(format!("{label}: the guest read {got:?}, not {want:?}"));
    }
    println!(
        "{label}: the guest read A down and up in {} ms",
        started.elapsed().as_millis()
    );
    Ok(())
}

async fn template_checks(vm: &AgentVM, snapshot: &Path) -> Result<String, String> {
    vm.launch().await.map_err(|e| e.to_string())?;
    vm.ping_guest(Duration::from_secs(30))
        .await
        .map_err(|e| e.to_string())?;

    let devices = sh(vm, "cat /proc/bus/input/devices").await?;
    let entry = device_entry(&devices).ok_or_else(|| {
        format!(
            "no agent keyboard among the guest's devices:
{devices}"
        )
    })?;
    for want in ["Bus=0006 Vendor=1af4", "U: Uniq=agent", "EV=100003"] {
        if !entry.contains(want) {
            return Err(format!(
                "the agent keyboard's entry lacks {want:?}:
{entry}"
            ));
        }
    }
    let event = entry
        .split_whitespace()
        .find(|w| w.starts_with("event"))
        .ok_or_else(|| {
            format!(
                "no event handler for the agent keyboard:
{entry}"
            )
        })?
        .to_string();
    println!("agent keyboard is /dev/input/{event}");

    // Refused before anything is sent: a button, and one key too many.
    let hv = vm.vm();
    if hv.send_agent_keys(&[(0x110, true)]).await.is_ok() {
        return Err("BTN_LEFT was sent on the agent keyboard".into());
    }
    if hv.send_agent_keys(&[(KEY_A, true); 64]).await.is_ok() {
        return Err("64 keys were sent in one call".into());
    }
    press_a(vm, &event, "booted").await?;

    // Many keys in one call, across the guest's buffers being recycled.
    for round in 0..20 {
        let keys: Vec<(u16, bool)> = (0..30)
            .flat_map(|k| [(16 + k % 10, true), (16 + k % 10, false)])
            .take(62)
            .collect();
        hv.send_agent_keys(&keys)
            .await
            .map_err(|e| format!("round {round}: {e}"))?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("20 rounds of 62 keys sent");

    vm.snapshot_to(snapshot).await.map_err(|e| e.to_string())?;
    // The template carries on: its keyboard still works after the capture.
    press_a(vm, &event, "after the snapshot").await?;
    Ok(event)
}

async fn with_console<T>(vm: &AgentVM, result: Result<T, String>) -> Result<T, String> {
    if result.is_err() {
        let console = vm.vm().console_output().await;
        eprintln!(
            "AGENT_KEYBOARD_CONSOLE_BEGIN
{console}
AGENT_KEYBOARD_CONSOLE_END"
        );
    }
    let stopped = vm.stop().await.map_err(|e| e.to_string());
    let value = result?;
    stopped?;
    Ok(value)
}

async fn run() -> Result<(), String> {
    let kernel = std::env::var("IH2_KERNEL").map_err(|e| e.to_string())?;
    let initrd = std::env::var("IH2_INITRD").map_err(|e| e.to_string())?;
    let snapshot =
        std::env::temp_dir().join(format!("ih-agent-keyboard-{}.snap", std::process::id()));
    let image = snapshot.with_file_name(format!(
        "{}.mem",
        snapshot.file_name().unwrap_or_default().to_string_lossy()
    ));

    let template = build(&kernel, &initrd, "agent-keyboard-probe").await?;
    let checked = template_checks(&template, &snapshot).await;
    let result = match with_console(&template, checked).await {
        Err(e) => Err(e),
        // A machine restored from the snapshot picks the keyboard up where
        // the template left it: same device, same place in the guest's rings.
        Ok(event) => match build(&kernel, &initrd, "agent-keyboard-restored").await {
            Err(e) => Err(e),
            Ok(restored) => {
                let checked = async {
                    restored
                        .launch_from_snapshot(&snapshot)
                        .await
                        .map_err(|e| e.to_string())?;
                    restored
                        .ping_guest(Duration::from_secs(30))
                        .await
                        .map_err(|e| e.to_string())?;
                    press_a(&restored, &event, "restored").await
                }
                .await;
                with_console(&restored, checked).await
            }
        },
    };
    for file in [&snapshot, &image] {
        if file.exists() {
            let _ = std::fs::remove_file(file);
        }
    }
    result?;
    println!("{{\"agent_keyboard_probe\":true,\"restored\":true}}");
    Ok(())
}
