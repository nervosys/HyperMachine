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
//!     [--clones N] [--timeout S] [--vsock] [--prefault] [--twice] [--layered] [--idle S] \
//!     [n=<tokens>]
//! ```
//!
//! With `--idle S`, every clone is restored and then left alone for S
//! seconds before it is asked anything, and the host CPU this process used
//! meanwhile is reported: what an idle fleet costs. Latencies are then from
//! the moment each clone is asked.
//!
//! With `--prefault`, every clone is restored with the snapshot's working set
//! already in its page tables (`VM::launch_from_snapshot_prefaulted`), so its
//! first answer takes no fault for those pages. The working set is the guest
//! pages a scout touched (`VM::touched_ranges`), restored and asked the first
//! question. It is saved beside the snapshot
//! (`hv2_core::snapshot::working_set`), so only the first launch from a
//! snapshot pays for the scout.
//!
//! With `--reuse`, an existing `template.snap` in `<snapshot-dir>` is restored
//! instead of booting and snapshotting a new template: a template is built
//! once and launched from many times. It must have been taken with the same
//! `--vcpus`, `--mib` and `--vsock` as this run, because those shape the
//! VM it is restored into. `--twice` asks every clone its question a second time
//! (over vsock, on a second connection opened after the first conversation,
//! which is what an agent arriving at a busy server does): the second answer runs on memory the first already faulted in,
//! so the difference between the two prefill times is what faulting cost.
//!
//! With `--layered` (COM1 only), every clone that answered is parked and woken:
//! paused, written as a layered snapshot -- only the pages it wrote since its
//! restore, over the template's image and the model file the template names --
//! stopped, restored from that snapshot into a new VM, and asked again. What an
//! idle agent among thousands costs on disk, and how fast it comes back.
//!
//! With `--prompt TEXT`, every clone is asked TEXT instead. With
//! `--expect-refusal`, the run passes only if every clone refuses its
//! question -- an `Error` frame over vsock, a `refused` line over COM1 -- as
//! a server must a prompt longer than its context; the time to the refusal is
//! reported.
//!
//! With `--vsock`, every VM gets a vsock device (the same guest CID: each
//! VM's device is its own) and each clone is asked over it, the way an agent
//! would ask: an `hv2_agent_proto` `ToolCall` frame carrying the question,
//! answered by a `ToolResult` frame carrying the answer. Without it, over
//! COM1.
//!
//! Without `--reuse`, `<snapshot-dir>` must not hold a previous run's
//! `template.snap`; the snapshot refuses to overwrite. Clone `i` is asked question `i` of a fixed
//! list, round-robin, and the run fails unless every clone answers and clone
//! 0 (asked for the capital of France) names Paris.

use hv2_agent_proto::{parse, Header, Kind, HEADER_LEN};
use hv2_core::devices::virtio_vsock::VsockConnectionState;
use hv2_core::snapshot::machine::ClockOnRestore;
use hv2_core::{BootSource, VMConfig, VM};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The guest's context ID. Every VM has its own device, so they can share it.
const GUEST_CID: u64 = 3;
/// The port the guest is asked on; it answers on any.
const GUEST_PORT: u32 = 5000;

/// All of `data` on `conn`, waiting for credit as the guest returns it.
///
/// The device takes only what the guest's receive window allows (4 KiB here)
/// and says how much that was, so a frame larger than the window goes in
/// several calls; one call alone delivers the start of the frame and the
/// guest waits for the rest for ever.
async fn send_all(
    device: &std::sync::Arc<parking_lot::Mutex<hv2_core::devices::virtio_vsock::VsockDevice>>,
    conn: hv2_core::devices::virtio_vsock::VsockConnectionId,
    data: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    let mut sent = 0;
    while sent < data.len() {
        let took = device
            .lock()
            .send(conn, &data[sent..])
            .map_err(|e| e.to_string())?;
        sent += took;
        if took == 0 {
            if Instant::now() >= deadline {
                return Err(format!(
                    "the guest granted no credit for the last {} of {} bytes",
                    data.len() - sent,
                    data.len()
                ));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    Ok(())
}

/// One frame: header, then payload.
fn frame(id: u32, kind: Kind, payload: &[u8]) -> Vec<u8> {
    let mut head = [0u8; HEADER_LEN];
    Header::new(id, kind, payload.len() as u32).encode(&mut head);
    let mut out = head.to_vec();
    out.extend_from_slice(payload);
    out
}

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

/// CPU time this process has used, user and system, from `/proc/self/stat`
/// (in the kernel's fixed 100 Hz ticks).
fn cpu_seconds() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the command name, which is parenthesised and may hold
    // spaces: utime and stime are the 14th and 15th, so 12th and 13th here.
    let after = &stat[stat.rfind(')')? + 2..];
    let mut fields = after.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    Some((user + system) as f64 / 100.0)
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
/// Pause `vm`, write it to `layer` as a layered snapshot, restore that into a
/// new VM made from `cfg`, and ask it `question` over COM1. Returns a line
/// saying what each step took and what the woken guest answered, and the new
/// VM; `vm` is left paused for the caller to stop.
async fn park_and_wake(
    vm: &VM,
    cfg: VMConfig,
    layer: &Path,
    question: &str,
    deadline: Instant,
) -> Result<(String, Arc<VM>), String> {
    let t = Instant::now();
    vm.pause().await.map_err(|e| format!("pause: {e}"))?;
    vm.snapshot_layered(layer)
        .await
        .map_err(|e| format!("layered snapshot: {e}"))?;
    let parked = t.elapsed();
    let size = std::fs::metadata(layer).map(|m| m.len()).unwrap_or(0);
    let woken = Arc::new(VM::new(cfg).map_err(|e| format!("VM::new: {e}"))?);
    let t = Instant::now();
    woken
        .launch_from_snapshot(layer, ClockOnRestore::Continue)
        .await
        .map_err(|e| format!("restore from the layer: {e}"))?;
    let restored = t.elapsed();
    let before = woken.console_output().await.matches("\ndone\n").count();
    let t = Instant::now();
    woken
        .send_serial(format!("{question}\n").as_bytes())
        .await
        .map_err(|e| format!("asking the woken guest: {e}"))?;
    let console = wait_for(&woken, "\ndone\n", before + 1, deadline)
        .await
        .ok_or("the woken guest did not answer before the timeout")?;
    let answered = t.elapsed();
    let answer = console
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("answer   : "))
        .unwrap_or("")
        .trim()
        .to_string();
    Ok((
        format!(
            "parked in {} ({:.1} MiB on disk), woken in {}, answered in {} → {answer}",
            ms(parked),
            size as f64 / (1024.0 * 1024.0),
            ms(restored),
            ms(answered)
        ),
        woken,
    ))
}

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
    /// When the vsock connection was established (`--vsock` only).
    connected: Option<Duration>,
    first_token: Option<Duration>,
    answered: Option<Duration>,
    answer: String,
    /// The guest's own `prefill` and `decode` lines: its clock, its count.
    guest_times: String,
    /// The guest's reason, when it refused the question.
    refused: Option<String>,
    /// `--layered`: what parking and waking the clone took, and its answer.
    layered: Option<String>,
    error: Option<String>,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!(
            "usage: infer_fleet <guest.elf> <model.gguf> <snapshot-dir> [--vcpus N] [--mib N] \
             [--clones N] [--timeout S] [--vsock] [--prefault] [--reuse] [--twice] [--layered] \
             [--idle S] [--prompt TEXT] [--expect-refusal] [guest cmdline...]"
        );
        return std::process::ExitCode::from(2);
    }
    let guest = PathBuf::from(&args[0]);
    let model = PathBuf::from(&args[1]);
    let dir = PathBuf::from(&args[2]);
    let (mut vcpus, mut mib_ram, mut clones, mut timeout) = (1u32, 2048u64, 4usize, 300u64);
    let (mut use_vsock, mut prefault, mut twice) = (false, false, false);
    let mut layered = false;
    let mut reuse = false;
    let mut prompt: Option<String> = None;
    let mut expect_refusal = false;
    let mut idle = 0u64;
    let mut rest = &args[3..];
    loop {
        match rest {
            [flag, tail @ ..] if flag == "--prefault" => {
                prefault = true;
                rest = tail;
            }
            [flag, value, tail @ ..] if flag == "--prompt" => {
                prompt = Some(value.clone());
                rest = tail;
            }
            [flag, tail @ ..] if flag == "--expect-refusal" => {
                expect_refusal = true;
                rest = tail;
            }
            [flag, tail @ ..] if flag == "--reuse" => {
                reuse = true;
                rest = tail;
            }
            [flag, tail @ ..] if flag == "--twice" => {
                twice = true;
                rest = tail;
            }
            [flag, tail @ ..] if flag == "--layered" => {
                layered = true;
                rest = tail;
            }
            [flag, value, tail @ ..] if flag == "--idle" => {
                idle = value.parse().unwrap_or(idle);
                rest = tail;
            }
            [flag, tail @ ..] if flag == "--vsock" => {
                use_vsock = true;
                rest = tail;
            }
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
    if layered && use_vsock {
        eprintln!("--layered is COM1 only: a vsock connection does not survive a snapshot");
        return std::process::ExitCode::FAILURE;
    }
    let cmdline = format!("serve=1 cpus={vcpus} {}", rest.join(" "));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("creating {}: {e}", dir.display());
        return std::process::ExitCode::FAILURE;
    }
    let snapshot = dir.join("template.snap");

    if reuse && snapshot.exists() {
        println!("--- template ---");
        println!("snapshot      : reusing {}", snapshot.display());
    } else {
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
        if use_vsock {
            if let Err(e) = template.attach_vsock(GUEST_CID).await {
                eprintln!("attaching vsock to the template failed — {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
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
    }

    // ── The scout: what a restored guest touches answering a question ────
    let mut working_set = Vec::new();
    let mut saved = false;
    if prefault {
        let read = Instant::now();
        match hv2_core::snapshot::working_set::load(&snapshot) {
            Ok(Some(ranges)) => {
                working_set = ranges;
                saved = true;
                let bytes: u64 = working_set.iter().map(|(_, len)| len).sum();
                println!(
                    "working set   : {:.1} MiB in {} range(s), saved with the snapshot (read in {})",
                    mib(bytes),
                    working_set.len(),
                    ms(read.elapsed())
                );
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("the saved working set is unusable — {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    if prefault && !saved {
        let scouted = Instant::now();
        let scout = match VM::new(config(
            "infer-scout".into(),
            &guest,
            &model,
            vcpus,
            mib_ram,
            &cmdline,
        )) {
            Ok(vm) => Arc::new(vm),
            Err(e) => {
                eprintln!("scout: VM::new failed — {e}");
                return std::process::ExitCode::FAILURE;
            }
        };
        if use_vsock {
            if let Err(e) = scout.attach_vsock(GUEST_CID).await {
                eprintln!("scout: attaching vsock failed — {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
        let launched = scout
            .launch_from_snapshot(&snapshot, ClockOnRestore::Continue)
            .await;
        let asked = match launched {
            Ok(()) => {
                scout
                    .send_serial(format!("{}\n", QUESTIONS[0]).as_bytes())
                    .await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = asked {
            eprintln!("scout: {e}");
            let _ = scout.stop().await;
            return std::process::ExitCode::FAILURE;
        }
        let deadline = Instant::now() + Duration::from_secs(timeout);
        if wait_for(&scout, "\ndone\n", 1, deadline).await.is_none() {
            eprintln!("scout: no answer:\n{}", scout.console_output().await);
            let _ = scout.stop().await;
            return std::process::ExitCode::FAILURE;
        }
        let _ = scout.pause().await;
        working_set = match scout.touched_ranges() {
            Ok(ranges) => ranges,
            Err(e) => {
                eprintln!("scout: touched_ranges — {e}");
                let _ = scout.stop().await;
                return std::process::ExitCode::FAILURE;
            }
        };
        let _ = scout.stop().await;
        let bytes: u64 = working_set.iter().map(|(_, len)| len).sum();
        println!(
            "working set   : {:.1} MiB in {} range(s), found by a scout in {}",
            mib(bytes),
            working_set.len(),
            ms(scouted.elapsed())
        );
        // Not fatal: this run has its working set either way; the next
        // launch from this snapshot would scout again.
        match hv2_core::snapshot::working_set::save(&snapshot, &working_set) {
            Ok(()) => println!(
                "                saved to {}",
                hv2_core::snapshot::working_set::path_for(&snapshot).display()
            ),
            Err(e) => eprintln!("saving the working set failed — {e}"),
        }
    }
    let working_set = Arc::new(working_set);

    // ── The fleet: restore copies at once, each asked its own question ───
    let before = anonymous_bytes().unwrap_or(0);
    let fleet_started = Instant::now();
    let mut tasks = Vec::new();
    let restored_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (go, go_wait) = tokio::sync::watch::channel(idle == 0);
    for i in 0..clones {
        let restored_count = restored_count.clone();
        let mut go_wait = go_wait.clone();
        let cfg = config(
            format!("infer-clone-{i}"),
            &guest,
            &model,
            vcpus,
            mib_ram,
            &cmdline,
        );
        let snapshot = snapshot.clone();
        let question = prompt
            .clone()
            .unwrap_or_else(|| QUESTIONS[i % QUESTIONS.len()].to_string());
        let working_set = working_set.clone();
        let woken_cfg = config(
            format!("infer-woken-{i}"),
            &guest,
            &model,
            vcpus,
            mib_ram,
            &cmdline,
        );
        let layer = dir.join(format!("clone-{i}.layer"));
        tasks.push(tokio::spawn(async move {
            let mut clone = Clone::default();
            let mut t0 = Instant::now();
            let vm = match VM::new(cfg) {
                Ok(vm) => Arc::new(vm),
                Err(e) => {
                    clone.error = Some(format!("VM::new: {e}"));
                    return (clone, None);
                }
            };
            // The device is attached before the restore, as the template
            // had it: its rings are in the memory the restore brings back.
            let device = if use_vsock {
                match vm.attach_vsock(GUEST_CID).await {
                    Ok(device) => Some(device),
                    Err(e) => {
                        clone.error = Some(format!("attach vsock: {e}"));
                        return (clone, None);
                    }
                }
            } else {
                None
            };
            // An empty working set is the plain restore.
            if let Err(e) = vm
                .launch_from_snapshot_prefaulted(&snapshot, ClockOnRestore::Continue, &working_set)
                .await
            {
                clone.error = Some(format!("restore: {e}"));
                return (clone, None);
            }
            clone.restored = t0.elapsed();
            restored_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if go_wait.wait_for(|go| *go).await.is_err() {
                clone.error = Some("the fleet was abandoned".into());
                return (clone, Some(vm));
            }
            if idle > 0 {
                t0 = Instant::now();
            }
            let deadline = Instant::now() + Duration::from_secs(timeout);
            let id = i as u32 + 1;
            let mut channel = None;
            if let Some(device) = device {
                // The guard is never held across an await: the device is
                // also locked from the delivery thread.
                let opened = device.lock().connect(10_000 + i as u32, GUEST_PORT);
                let conn = match opened {
                    Ok(conn) => conn,
                    Err(e) => {
                        clone.error = Some(format!("connect: {e}"));
                        return (clone, Some(vm));
                    }
                };
                loop {
                    let state = device.lock().state(conn);
                    if state == Some(VsockConnectionState::Established) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        clone.error = Some(format!("the guest never accepted ({state:?})"));
                        return (clone, Some(vm));
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                clone.connected = Some(t0.elapsed());
                let sent = send_all(
                    &device,
                    conn,
                    &frame(id, Kind::ToolCall, question.as_bytes()),
                    deadline,
                )
                .await;
                if let Err(e) = sent {
                    clone.error = Some(format!("send: {e}"));
                    return (clone, Some(vm));
                }
                channel = Some((device, conn));
            } else if let Err(e) = vm.send_serial(format!("{question}\n").as_bytes()).await {
                clone.error = Some(format!("send: {e}"));
                return (clone, Some(vm));
            }
            while Instant::now() < deadline {
                let console = vm.console_output().await;
                if clone.first_token.is_none() {
                    if let Some(at) = console.find("answer   : ") {
                        if console.len() > at + "answer   : ".len() {
                            clone.first_token = Some(t0.elapsed());
                        }
                    }
                }
                let reply = channel.as_ref().and_then(|(device, conn)| {
                    let got = device.lock().peek(*conn).unwrap_or_default();
                    parse(&got).map(|(header, body)| (header, body.to_vec()))
                });
                let finished = match &channel {
                    Some(_) => reply.is_some(),
                    None => console.contains("\ndone\n"),
                };
                if finished {
                    clone.answered = Some(t0.elapsed());
                    clone.answer = match reply {
                        Some((header, body))
                            if header.kind == Kind::ToolResult && header.id == id =>
                        {
                            String::from_utf8_lossy(&body).into_owned()
                        }
                        Some((header, body))
                            if header.kind == Kind::Error
                                && header.id == id
                                && body.starts_with(b"refused") =>
                        {
                            clone.refused = Some(String::from_utf8_lossy(&body).into_owned());
                            String::new()
                        }
                        Some((header, body)) => {
                            clone.error = Some(format!(
                                "expected a ToolResult for {id}, got {:?} for {}: {}",
                                header.kind,
                                header.id,
                                String::from_utf8_lossy(&body)
                            ));
                            String::new()
                        }
                        None => {
                            clone.refused = console
                                .lines()
                                .find_map(|l| l.strip_prefix("refused  : "))
                                .map(str::to_string);
                            console
                                .lines()
                                .find_map(|l| l.strip_prefix("answer   : "))
                                .unwrap_or("")
                                .to_string()
                        }
                    };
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
                // The guest's last lines, so a hang says where it is.
                let console = vm.console_output().await;
                let tail: Vec<&str> = console.lines().rev().take(3).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                clone.error = Some(format!(
                    "no answer before the timeout; the guest's console ends: {:?}",
                    tail.iter()
                        .map(|l| l.chars().take(100).collect::<String>())
                        .collect::<Vec<_>>()
                ));
            }
            if layered && clone.error.is_none() && clone.refused.is_none() {
                match park_and_wake(&vm, woken_cfg, &layer, &question, deadline).await {
                    Ok((report, woken)) => {
                        clone.layered = Some(report);
                        let _ = vm.stop().await;
                        return (clone, Some(woken));
                    }
                    Err(e) => {
                        clone.error = Some(e);
                        return (clone, Some(vm));
                    }
                }
            }
            if twice && clone.error.is_none() {
                if let Some((device, _)) = &channel {
                    // Over vsock the second ask is a second connection, made
                    // after the first has carried a whole conversation: what
                    // an agent arriving at a busy server does.
                    let device = device.clone();
                    let again_id = id + 1000;
                    let opened = device.lock().connect(30_000 + i as u32, GUEST_PORT);
                    let outcome = match opened {
                        Err(e) => Err(format!("second connect: {e}")),
                        Ok(conn) => {
                            let mut result = Err("no second answer before the timeout".to_string());
                            let mut sent = false;
                            while Instant::now() < deadline {
                                if !sent {
                                    if device.lock().state(conn)
                                        == Some(VsockConnectionState::Established)
                                    {
                                        if let Err(e) = send_all(
                                            &device,
                                            conn,
                                            &frame(again_id, Kind::ToolCall, question.as_bytes()),
                                            deadline,
                                        )
                                        .await
                                        {
                                            result = Err(format!("second send: {e}"));
                                            break;
                                        }
                                        sent = true;
                                    }
                                } else {
                                    let got = device.lock().peek(conn).unwrap_or_default();
                                    if let Some((header, body)) = parse(&got) {
                                        let refused = header.kind == Kind::Error
                                            && body.starts_with(b"refused");
                                        result = if header.id == again_id
                                            && (header.kind == Kind::ToolResult
                                                || (refused && clone.refused.is_some()))
                                        {
                                            Ok(())
                                        } else {
                                            Err(format!(
                                                "second ask: {:?} for {}: {}",
                                                header.kind,
                                                header.id,
                                                String::from_utf8_lossy(body)
                                            ))
                                        };
                                        break;
                                    }
                                }
                                tokio::time::sleep(Duration::from_millis(2)).await;
                            }
                            result
                        }
                    };
                    match outcome {
                        Ok(()) => {
                            let console = vm.console_output().await;
                            clone.guest_times = console
                                .lines()
                                .filter_map(|l| l.strip_prefix("prefill  : "))
                                .map(|t| format!("prefill {t}"))
                                .collect::<Vec<_>>()
                                .join(" | then, on a new connection | ");
                        }
                        Err(e) => clone.error = Some(e),
                    }
                    return (clone, Some(vm));
                }
                // The same question on memory the first answer faulted in.
                let again = vm.send_serial(format!("{question}\n").as_bytes()).await;
                match again {
                    Ok(()) => match wait_for(&vm, "\ndone\n", 2, deadline).await {
                        Some(console) => {
                            clone.guest_times = console
                                .lines()
                                .filter_map(|l| l.strip_prefix("prefill  : "))
                                .map(|t| format!("prefill {t}"))
                                .collect::<Vec<_>>()
                                .join(" | then | ");
                        }
                        None => clone.error = Some("no second answer before the timeout".into()),
                    },
                    Err(e) => clone.error = Some(format!("second send: {e}")),
                }
            }
            (clone, Some(vm))
        }));
    }
    if idle > 0 {
        // Every clone restored (or the timeout), then a quiet interval.
        let until = Instant::now() + Duration::from_secs(timeout);
        while restored_count.load(std::sync::atomic::Ordering::SeqCst) < clones
            && Instant::now() < until
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let up = restored_count.load(std::sync::atomic::Ordering::SeqCst);
        let before_cpu = cpu_seconds().unwrap_or(0.0);
        tokio::time::sleep(Duration::from_secs(idle)).await;
        let used = cpu_seconds().unwrap_or(0.0) - before_cpu;
        println!(
            "idle          : {up} restored clone(s) left alone for {idle} s used {used:.2} s of \
             host CPU: {:.3} cores, {:.1} ms per clone per second",
            used / idle as f64,
            used * 1000.0 / (idle as f64 * up.max(1) as f64)
        );
        let _ = go.send(true);
    }
    let mut results = Vec::new();
    for task in tasks {
        results.push(task.await.unwrap_or_default());
    }
    let fleet = fleet_started.elapsed();
    let after = anonymous_bytes().unwrap_or(0);
    let mut vms = Vec::new();
    println!(
        "--- fleet: {clones} clone(s) of {vcpus} vCPU(s), {mib_ram} MiB each, asked over {}{} ---",
        if use_vsock { "vsock" } else { "COM1" },
        if prefault { ", prefaulted" } else { "" }
    );
    let mut failed = false;
    for (i, (clone, vm)) in results.into_iter().enumerate() {
        if let Some(vm) = vm {
            vms.push(vm);
        }
        let asked = prompt
            .clone()
            .unwrap_or_else(|| QUESTIONS[i % QUESTIONS.len()].to_string());
        let asked: String = if asked.chars().count() > 48 {
            format!(
                "{}… ({} bytes)",
                asked.chars().take(40).collect::<String>(),
                asked.len()
            )
        } else {
            asked
        };
        if clone.error.is_none() && clone.refused.is_some() != expect_refusal {
            failed = true;
            println!(
                "clone {i:3}: {}",
                if expect_refusal {
                    "expected a refusal and got an answer"
                } else {
                    "refused a question it should have answered"
                }
            );
        }
        match (&clone.error, &clone.refused) {
            (Some(e), _) => {
                failed = true;
                println!("clone {i:3}: FAILED — {e}");
            }
            (None, Some(why)) => println!(
                "clone {i:3}: restored {}, refused in {} — {asked:?} → {why}",
                ms(clone.restored),
                clone.answered.map_or("—".into(), ms),
            ),
            (None, None) => println!(
                "clone {i:3}: restored {},{} first token {}, answered {} — {:?} → {}",
                ms(clone.restored),
                clone
                    .connected
                    .map_or(String::new(), |c| format!(" connected {},", ms(c))),
                clone.first_token.map_or("—".into(), ms),
                clone.answered.map_or("—".into(), ms),
                asked,
                clone.answer.trim()
            ),
        }
        if clone.error.is_none() && clone.refused.is_none() {
            println!("           guest: {}", clone.guest_times);
        }
        if let Some(report) = &clone.layered {
            println!("           layered: {report}");
        }
        if i == 0
            && prompt.is_none()
            && !expect_refusal
            && clone.error.is_none()
            && !clone.answer.contains("Paris")
        {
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
