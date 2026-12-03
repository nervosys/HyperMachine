//! Boot the inference unikernel once, snapshot it with the model loaded, and
//! restore a fleet of copies from that snapshot, each asked its own question.
//!
//! A guest booted with `serve=1` loads its model, starts its processors and
//! prints `ready`, then answers each line it reads from COM1. Snapshotted at
//! `ready`, it is a template: a VM restored from it skips the boot, the model
//! load and the processor bring-up, and its memory is the template's image
//! mapped copy-on-write -- the model and everything the guest built from it
//! are shared by every copy, and each pays only for what it writes (its
//! key/value cache and activations). That is what makes thousands of agents
//! on one host a question of what they write, not of what they hold.
//!
//! ```text
//! cargo run --release -p hv2-core --example infer_fleet -- \
//!     <guest.elf> <model.gguf> <snapshot-dir> [--vcpus N] [--mib N] \
//!     [--clones N] [--timeout S] [n=<tokens>]
//! ```
//!
//! `<snapshot-dir>` must not hold a previous run's `template.snap`; the
//! snapshot refuses to overwrite. Clone `i` is asked question `i` of a fixed
//! list, round-robin, and the run fails unless every clone answers and clone
//! 0 (asked for the capital of France) names Paris.

use hv2_core::snapshot::machine::ClockOnRestore;
use hv2_core::{BootSource, VMConfig, VM};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const QUESTIONS: &[&str] = &[
    "What is the capital of France?",
    "What is two plus two?",
    "Name one primary colour.",
    "What is the largest planet in the solar system?",
];

/// This process's anonymous memory (what no file backs: what the guests
/// wrote, plus the host's own heap), from `/proc/self/smaps_rollup`.
fn anonymous_bytes() -> Option<u64> {
    let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    let line = rollup.lines().find(|l| l.starts_with("Anonymous:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1e3)
}

fn config(
    name: String,
    guest: &Path,
    model: &Path,
    vcpus: u32,
    mib: u64,
    cmdline: &str,
) -> VMConfig {
    VMConfig {
        name,
        vcpu_count: vcpus,
        memory_size: mib * 1024 * 1024,
        boot: Some(BootSource::Multiboot {
            kernel: guest.to_path_buf(),
            modules: vec![model.to_path_buf()],
            cmdline: cmdline.to_string(),
        }),
        ..Default::default()
    }
}

/// Wait until the console holds `marker` `count` times, or `deadline`.
async fn wait_for(vm: &VM, marker: &str, count: usize, deadline: Instant) -> Option<String> {
    while Instant::now() < deadline {
        let console = vm.console_output().await;
        if console.matches(marker).count() >= count {
            return Some(console);
        }
        if console.contains("FAULT") || console.contains("PANIC") {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    None
}

#[derive(Default)]
struct Clone {
    restored: Duration,
    first_token: Option<Duration>,
    answered: Option<Duration>,
    answer: String,
    /// The guest's own `prefill` and `decode` lines: its clock, its count.
    guest_times: String,
    error: Option<String>,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!(
            "usage: infer_fleet <guest.elf> <model.gguf> <snapshot-dir> [--vcpus N] [--mib N] \
             [--clones N] [--timeout S] [guest cmdline...]"
        );
        return std::process::ExitCode::from(2);
    }
    let guest = PathBuf::from(&args[0]);
    let model = PathBuf::from(&args[1]);
    let dir = PathBuf::from(&args[2]);
    let (mut vcpus, mut mib_ram, mut clones, mut timeout) = (1u32, 2048u64, 4usize, 300u64);
    let mut rest = &args[3..];
    loop {
        match rest {
            [flag, value, tail @ ..] if flag == "--vcpus" => {
                vcpus = value.parse().unwrap_or(vcpus);
                rest = tail;
            }
            [flag, value, tail @ ..] if flag == "--mib" => {
                mib_ram = value.parse().unwrap_or(mib_ram);
                rest = tail;
            }
            [flag, value, tail @ ..] if flag == "--clones" => {
                clones = value.parse().unwrap_or(clones).max(1);
                rest = tail;
            }
            [flag, value, tail @ ..] if flag == "--timeout" => {
                timeout = value.parse().unwrap_or(timeout);
                rest = tail;
            }
            _ => break,
        }
    }
    let cmdline = format!("serve=1 cpus={vcpus} {}", rest.join(" "));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("creating {}: {e}", dir.display());
        return std::process::ExitCode::FAILURE;
    }
    let snapshot = dir.join("template.snap");

    // ── The template: boot once, to `ready`, and snapshot there ──────────
    let started = Instant::now();
    let template = match VM::new(config(
        "infer-template".into(),
        &guest,
        &model,
        vcpus,
        mib_ram,
        &cmdline,
    )) {
        Ok(vm) => Arc::new(vm),
        Err(e) => {
            eprintln!("VM::new failed — {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Err(e) = template.launch().await {
        eprintln!("launching the template failed — {e}");
        return std::process::ExitCode::FAILURE;
    }
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let Some(console) = wait_for(&template, "\nready\n", 1, deadline).await else {
        eprintln!(
            "the template never reached `ready`:\n{}",
            template.console_output().await
        );
        let _ = template.stop().await;
        return std::process::ExitCode::FAILURE;
    };
    let booted = started.elapsed();
    print!("{console}");
    let snap_started = Instant::now();
    let written = match template.pause().await {
        Ok(()) => template.snapshot_with(&snapshot, true).await,
        Err(e) => Err(e),
    };
    let _ = template.stop().await;
    if let Err(e) = written {
        eprintln!("snapshotting the template failed — {e}");
        return std::process::ExitCode::FAILURE;
    }
    let snapped = snap_started.elapsed();
    drop(template);
    println!("--- template ---");
    println!(
        "boot to ready : {} (host view, launch to `ready`)",
        ms(booted)
    );
    println!("snapshot      : {} to {}", ms(snapped), snapshot.display());

    // ── The fleet: restore copies at once, each asked its own question ───
    let before = anonymous_bytes().unwrap_or(0);
    let fleet_started = Instant::now();
    let mut tasks = Vec::new();
    for i in 0..clones {
        let cfg = config(
            format!("infer-clone-{i}"),
            &guest,
            &model,
            vcpus,
            mib_ram,
            &cmdline,
        );
        let snapshot = snapshot.clone();
        let question = QUESTIONS[i % QUESTIONS.len()];
        tasks.push(tokio::spawn(async move {
            let mut clone = Clone::default();
            let t0 = Instant::now();
            let vm = match VM::new(cfg) {
                Ok(vm) => Arc::new(vm),
                Err(e) => {
                    clone.error = Some(format!("VM::new: {e}"));
                    return (clone, None);
                }
            };
            if let Err(e) = vm
                .launch_from_snapshot(&snapshot, ClockOnRestore::Continue)
                .await
            {
                clone.error = Some(format!("restore: {e}"));
                return (clone, None);
            }
            clone.restored = t0.elapsed();
            if let Err(e) = vm.send_serial(format!("{question}\n").as_bytes()).await {
                clone.error = Some(format!("send: {e}"));
                return (clone, Some(vm));
            }
            let deadline = Instant::now() + Duration::from_secs(timeout);
            while Instant::now() < deadline {
                let console = vm.console_output().await;
                if clone.first_token.is_none() {
                    if let Some(at) = console.find("answer   : ") {
                        if console.len() > at + "answer   : ".len() {
                            clone.first_token = Some(t0.elapsed());
                        }
                    }
                }
                if console.contains("\ndone\n") {
                    clone.answered = Some(t0.elapsed());
                    clone.answer = console
                        .lines()
                        .find_map(|l| l.strip_prefix("answer   : "))
                        .unwrap_or("")
                        .to_string();
                    clone.guest_times = console
                        .lines()
                        .filter_map(|l| {
                            l.strip_prefix("prefill  : ")
                                .map(|t| format!("prefill {t}"))
                                .or_else(|| {
                                    l.strip_prefix("decode   : ").map(|t| format!("decode {t}"))
                                })
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    break;
                }
                if console.contains("FAULT") || console.contains("PANIC") {
                    clone.error = Some(format!("the guest failed:\n{console}"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            if clone.answered.is_none() && clone.error.is_none() {
                clone.error = Some("no answer before the timeout".into());
            }
            (clone, Some(vm))
        }));
    }
    let mut results = Vec::new();
    for task in tasks {
        results.push(task.await.unwrap_or_default());
    }
    let fleet = fleet_started.elapsed();
    let after = anonymous_bytes().unwrap_or(0);
    let mut vms = Vec::new();
    println!("--- fleet: {clones} clone(s) of {vcpus} vCPU(s), {mib_ram} MiB each ---");
    let mut failed = false;
    for (i, (clone, vm)) in results.into_iter().enumerate() {
        if let Some(vm) = vm {
            vms.push(vm);
        }
        match &clone.error {
            Some(e) => {
                failed = true;
                println!("clone {i:3}: FAILED — {e}");
            }
            None => println!(
                "clone {i:3}: restored {}, first token {}, answered {} — {:?} → {}",
                ms(clone.restored),
                clone.first_token.map_or("—".into(), ms),
                clone.answered.map_or("—".into(), ms),
                QUESTIONS[i % QUESTIONS.len()],
                clone.answer.trim()
            ),
        }
        if clone.error.is_none() {
            println!("           guest: {}", clone.guest_times);
        }
        if i == 0 && clone.error.is_none() && !clone.answer.contains("Paris") {
            failed = true;
            println!("clone   0: expected an answer naming Paris");
        }
    }
    let written = after.saturating_sub(before);
    println!(
        "all answered  : {} after the first restore began",
        ms(fleet)
    );
    println!(
        "memory        : {:.1} MiB anonymous for {clones} clone(s), {:.1} MiB each — what they \
         wrote; the model and the template's state are the shared image",
        mib(written),
        mib(written) / clones as f64
    );
    for vm in vms {
        let _ = vm.stop().await;
    }
    if failed {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}
