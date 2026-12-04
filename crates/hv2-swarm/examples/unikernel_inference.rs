//! Agents ask a model, and the model is a fleet of inference unikernels
//! restored from one snapshot.
//!
//! `examples/inference` answers an agent's `infer` tool call in the host. This
//! one keeps everything on the agent's side of that exchange -- the same agent
//! guest, the same `ToolCall` frame, the same capability gate -- and moves the
//! model into guests of its own:
//!
//! 1. The inference unikernel boots once with `serve=1`, loads its model,
//!    starts its vsock device and prints `ready`; it is snapshotted there.
//! 2. `--servers` copies are restored from that snapshot. Each maps the
//!    snapshot's memory copy-on-write, so the model is held once however many
//!    there are, and each is answering within milliseconds of its restore.
//! 3. Three agent unikernels are given a task each. An agent's tool call
//!    reaches the broker (this process), which asks the swarm whether that
//!    agent holds `tool:infer`. If it does, the call is forwarded to an
//!    inference server over vsock as the same `ToolCall` frame, and the
//!    server's `ToolResult` is relayed back under the agent's request id. If
//!    it does not, the agent gets an `Error` and no server hears of it.
//!
//! The agents ask at once, each on its own server where there are enough.
//!
//! # What is asserted
//!
//! - **The answer is inside the asking guest**, on its own console.
//! - **A refused agent reaches no model**: counted at the servers, by the
//!   prompts their consoles show, not at the gate.
//!
//! ```text
//! cargo run --release -p hv2-swarm --example unikernel_inference -- \
//!     <infer-guest.elf> <model.gguf> <snapshot-dir> [--servers N] [--vcpus N] [--mib N]
//! ```
//!
//! `<snapshot-dir>` must not hold a previous run's `template.snap`. Needs
//! `/dev/kvm`, the agent guest (built from `crates/hv2-unikernel`, target
//! `x86_64-unknown-none`), and the inference guest (`--features infer
//! --bin hv2-infer-unikernel`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hv2_agent_proto::{parse, Header, Kind, HEADER_LEN};
use hv2_core::devices::virtio_vsock::{VsockConnectionId, VsockConnectionState, VsockDevice};
use hv2_core::snapshot::machine::ClockOnRestore;
use hv2_core::{BootSource, VMConfig, VM};
use hv2_swarm::{AgentId, Capability, Swarm};

const GUEST_TARGET: &str = "x86_64-unknown-none";
const GUEST_PORT: u32 = 5000;
/// Every inference server has the same CID: each VM's device is its own, and
/// the CID is in the snapshot's memory.
const SERVER_CID: u64 = 3;
const BOUND: Duration = Duration::from_secs(10);
/// An answer is a few seconds on a quiet host and much more on a busy one.
const THINKING: Duration = Duration::from_secs(300);

/// The capability that gates the model.
const TOOL: &str = "infer";

/// Who asks what, what the answer must contain, and whether they may ask.
const AGENTS: [(&str, &str, &str, bool); 3] = [
    (
        "alpha",
        "What is the capital of France? Answer in one word.",
        "Paris",
        true,
    ),
    (
        "beta",
        "What colour is the sky on a clear day? Answer in one word.",
        "lue",
        true,
    ),
    (
        "gamma",
        "What is the capital of Japan? Answer in one word.",
        "Tokyo",
        false,
    ),
];

type Device = Arc<parking_lot::Mutex<VsockDevice>>;

/// The next host port the broker opens a connection to a server from.
static BROKER_PORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(20_000);

/// One end of a vsock conversation: a VM's device and a connection on it.
struct Link {
    device: Device,
    connection: VsockConnectionId,
}

impl Link {
    async fn open(device: Device, host_port: u32, what: &str) -> Result<Self, String> {
        let connection = device
            .lock()
            .connect(host_port, GUEST_PORT)
            .map_err(|e| format!("{what}: connect — {e}"))?;
        wait_for(BOUND, || async {
            device.lock().state(connection) == Some(VsockConnectionState::Established)
        })
        .await
        .ok_or_else(|| format!("{what}: the guest never answered the connection request"))?;
        Ok(Self { device, connection })
    }

    /// All of `payload`, waiting for credit as the guest returns it.
    ///
    /// The device takes only what the guest's receive window allows and says
    /// how much that was; one call carries at most one window (4 KiB for the
    /// guests here) of a larger frame, and the rest of the frame never
    /// arrives unless it is sent again once the guest reports room.
    async fn send(&self, payload: &[u8]) -> Result<(), String> {
        let deadline = Instant::now() + BOUND;
        let mut sent = 0;
        while sent < payload.len() {
            let took = self
                .device
                .lock()
                .send(self.connection, &payload[sent..])
                .map_err(|e| e.to_string())?;
            sent += took;
            if took == 0 {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "the guest granted no credit for the last {} of {} bytes",
                        payload.len() - sent,
                        payload.len()
                    ));
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        Ok(())
    }

    /// The next whole frame, waiting up to `bound` for it.
    async fn frame(&self, buffered: &mut Vec<u8>, bound: Duration) -> Option<(Header, Vec<u8>)> {
        let deadline = Instant::now() + bound;
        loop {
            if let Some((header, body)) = parse(buffered) {
                let body = body.to_vec();
                buffered.drain(..HEADER_LEN + body.len());
                return Some((header, body));
            }
            if Instant::now() >= deadline {
                return None;
            }
            let more = self.device.lock().recv(self.connection).unwrap_or_default();
            if more.is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            buffered.extend_from_slice(&more);
        }
    }
}

fn frame(id: u32, kind: Kind, payload: &[u8]) -> Vec<u8> {
    let mut head = [0u8; HEADER_LEN];
    Header::new(id, kind, payload.len() as u32).encode(&mut head);
    let mut out = head.to_vec();
    out.extend_from_slice(payload);
    out
}

async fn wait_for<F, Fut>(bound: Duration, mut check: F) -> Option<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + bound;
    while Instant::now() < deadline {
        if check().await {
            return Some(());
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    None
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1e3)
}

fn build_agent_guest() -> Result<PathBuf, String> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("hv2-unikernel");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let output = Command::new(cargo)
        .args(["build", "--release"])
        .current_dir(&crate_dir)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .map_err(|e| format!("could not run cargo: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "building the agent guest failed:\n{}\n\nThe target may be missing:  rustup target \
             add {GUEST_TARGET}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(crate_dir
        .join("target")
        .join(GUEST_TARGET)
        .join("release")
        .join("hv2-unikernel"))
}

fn server_config(name: String, guest: &Path, model: &Path, vcpus: u32, mib: u64) -> VMConfig {
    VMConfig {
        name,
        vcpu_count: vcpus,
        memory_size: mib * 1024 * 1024,
        boot: Some(BootSource::Multiboot {
            kernel: guest.to_path_buf(),
            modules: vec![model.to_path_buf()],
            cmdline: format!("serve=1 cpus={vcpus} n=16"),
        }),
        ..Default::default()
    }
}

/// Boot the inference guest to `ready` and snapshot it there.
async fn make_template(
    guest: &Path,
    model: &Path,
    vcpus: u32,
    mib: u64,
    snapshot: &Path,
) -> Result<(), String> {
    let vm = Arc::new(
        VM::new(server_config(
            "infer-template".into(),
            guest,
            model,
            vcpus,
            mib,
        ))
        .map_err(|e| format!("template: no backend — {e}"))?,
    );
    vm.attach_vsock(SERVER_CID)
        .await
        .map_err(|e| format!("template: attach_vsock — {e}"))?;
    vm.launch()
        .await
        .map_err(|e| format!("template: launch — {e}"))?;
    let ready = wait_for(THINKING, || async {
        let console = vm.console_output().await;
        console.contains("\nready\n") || console.contains("FAULT") || console.contains("PANIC")
    })
    .await;
    let console = vm.console_output().await;
    if ready.is_none() || !console.contains("\nready\n") {
        let _ = vm.stop().await;
        return Err(format!("template: never reached `ready`:\n{console}"));
    }
    if !console.contains("vsock    : cid") {
        let _ = vm.stop().await;
        return Err(format!(
            "template: the guest found no vsock device:\n{console}"
        ));
    }
    let written = match vm.pause().await {
        Ok(()) => vm.snapshot_with(snapshot, true).await,
        Err(e) => Err(e),
    };
    let _ = vm.stop().await;
    written.map_err(|e| format!("template: snapshot — {e}"))
}

struct Server {
    vm: Arc<VM>,
    device: Device,
}

async fn restore_server(
    index: usize,
    guest: &Path,
    model: &Path,
    vcpus: u32,
    mib: u64,
    snapshot: &Path,
) -> Result<(Server, Duration), String> {
    let t0 = Instant::now();
    let name = format!("infer-{index}");
    let vm = Arc::new(
        VM::new(server_config(name.clone(), guest, model, vcpus, mib))
            .map_err(|e| format!("{name}: no backend — {e}"))?,
    );
    // Attached before the restore, as the template had it: the driver's
    // rings are in the memory the restore brings back.
    let device = vm
        .attach_vsock(SERVER_CID)
        .await
        .map_err(|e| format!("{name}: attach_vsock — {e}"))?;
    vm.launch_from_snapshot(snapshot, ClockOnRestore::Continue)
        .await
        .map_err(|e| format!("{name}: restore — {e}"))?;
    Ok((Server { vm, device }, t0.elapsed()))
}

async fn start_agent(name: &str, elf: &Path, cid: u64) -> Result<(Arc<VM>, Link), String> {
    let config = VMConfig {
        name: name.to_string(),
        vcpu_count: 1,
        memory_size: 64 * 1024 * 1024,
        boot: Some(BootSource::multiboot(elf)),
        ..Default::default()
    };
    let vm = Arc::new(VM::new(config).map_err(|e| format!("{name}: no backend — {e}"))?);
    vm.provision()
        .await
        .map_err(|e| format!("{name}: provision — {e}"))?;
    let device = vm
        .attach_vsock(cid)
        .await
        .map_err(|e| format!("{name}: attach_vsock — {e}"))?;
    vm.launch()
        .await
        .map_err(|e| format!("{name}: launch — {e}"))?;
    wait_for(BOUND, || async {
        vm.console_output().await.contains("vsock cid")
    })
    .await
    .ok_or_else(|| format!("{name}: the guest never reported a vsock device"))?;
    let link = Link::open(device, 1024, name).await?;
    Ok((vm, link))
}

/// What happened to one agent's request.
struct Outcome {
    name: &'static str,
    server: Option<usize>,
    answer: Result<String, String>,
    took: Duration,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!(
            "usage: unikernel_inference <infer-guest.elf> <model.gguf> <snapshot-dir> \
             [--servers N] [--vcpus N] [--mib N]"
        );
        return std::process::ExitCode::from(2);
    }
    let guest = PathBuf::from(&args[0]);
    let model = PathBuf::from(&args[1]);
    let dir = PathBuf::from(&args[2]);
    let (mut servers, mut vcpus, mut mib) = (2usize, 1u32, 2048u64);
    let mut rest = &args[3..];
    while let [flag, value, tail @ ..] = rest {
        match flag.as_str() {
            "--servers" => servers = value.parse().unwrap_or(servers).max(1),
            "--vcpus" => vcpus = value.parse().unwrap_or(vcpus).max(1),
            "--mib" => mib = value.parse().unwrap_or(mib),
            other => {
                eprintln!("unknown option {other}");
                return std::process::ExitCode::from(2);
            }
        }
        rest = tail;
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("creating {}: {e}", dir.display());
        return std::process::ExitCode::FAILURE;
    }
    let snapshot = dir.join("template.snap");

    // ── the model: booted once, snapshotted at `ready` ───────────────────
    let started = Instant::now();
    if let Err(e) = make_template(&guest, &model, vcpus, mib, &snapshot).await {
        eprintln!("template      : FAILED — {e}");
        return std::process::ExitCode::FAILURE;
    }
    println!(
        "template      : booted to `ready` and snapshotted in {}",
        ms(started.elapsed())
    );

    // ── the servers: restored from it, all at once ──────────────────────
    let mut restoring = Vec::new();
    for index in 0..servers {
        let (guest, model, snapshot) = (guest.clone(), model.clone(), snapshot.clone());
        restoring.push(tokio::spawn(async move {
            restore_server(index, &guest, &model, vcpus, mib, &snapshot).await
        }));
    }
    let mut fleet = Vec::new();
    for (index, task) in restoring.into_iter().enumerate() {
        match task.await {
            Ok(Ok((server, took))) => {
                println!("infer-{index}       : restored in {}", ms(took));
                fleet.push(server);
            }
            Ok(Err(e)) => {
                eprintln!("server        : FAILED — {e}");
                return std::process::ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("server        : FAILED — {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }

    // ── the agents, and the graph that says who may ask ─────────────────
    let elf = match build_agent_guest() {
        Ok(elf) => elf,
        Err(e) => {
            eprintln!("agent guest   : FAILED — {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let mut swarm = Swarm::new(hv2_swarm::LocalTransport::new());
    swarm.add_root("root").expect("root");
    for (name, _, _, granted) in AGENTS {
        swarm.add_agent(name, "root").expect("an agent");
        if granted {
            swarm.grant_capability(&AgentId::new(name), format!("tool:{TOOL}"));
        }
    }
    let swarm = Arc::new(swarm);
    let fleet = Arc::new(fleet);

    let mut agents = Vec::new();
    for (index, (name, _, _, _)) in AGENTS.iter().enumerate() {
        match start_agent(name, &elf, 10 + index as u64).await {
            Ok(agent) => agents.push(agent),
            Err(e) => {
                eprintln!("agent         : FAILED — {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    println!(
        "agents        : {} agent unikernels, {} holding tool:{TOOL}; {} inference server(s)",
        AGENTS.len(),
        AGENTS.iter().filter(|a| a.3).count(),
        fleet.len()
    );
    println!();

    // ── every agent asks at once; the broker gates and forwards ─────────
    let mut asking = Vec::new();
    let mut granted_seen = 0usize;
    for (index, (name, question, _, granted)) in AGENTS.iter().enumerate() {
        let (_, agent) = &agents[index];
        let agent = Link {
            device: agent.device.clone(),
            connection: agent.connection,
        };
        let swarm = swarm.clone();
        let fleet = fleet.clone();
        // Granted agents are spread over the servers; the one that will be
        // refused is given none, and must not need one.
        let server = granted.then(|| {
            granted_seen += 1;
            (granted_seen - 1) % fleet.len()
        });
        let (name, question) = (*name, *question);
        asking.push(tokio::spawn(async move {
            let t0 = Instant::now();
            let mut outcome = Outcome {
                name,
                server: None,
                answer: Err(String::new()),
                took: Duration::ZERO,
            };
            // The agent guest answers a task it does not recognise as a
            // `send` with a tool call carrying the same bytes.
            if let Err(e) = agent
                .send(&frame(
                    1,
                    Kind::Task,
                    format!("{TOOL}: {question}").as_bytes(),
                ))
                .await
            {
                outcome.answer = Err(format!("task: {e}"));
                return outcome;
            }
            let mut from_agent = Vec::new();
            let Some((call, asked)) = agent.frame(&mut from_agent, BOUND).await else {
                outcome.answer = Err("the agent never asked".into());
                return outcome;
            };
            if call.kind != Kind::ToolCall {
                outcome.answer = Err(format!("the agent sent {:?}, not a tool call", call.kind));
                return outcome;
            }
            let asked = String::from_utf8_lossy(&asked).into_owned();
            let prompt = asked
                .split_once(':')
                .map_or("", |(_, rest)| rest)
                .trim()
                .to_string();

            // The gate, at the moment of asking.
            let id = AgentId::new(name);
            if !swarm.holds(&id, &Capability::new(format!("tool:{TOOL}"))) {
                let _ = agent
                    .send(&frame(call.id, Kind::Error, b"refused: no tool:infer"))
                    .await;
                outcome.answer = Err("refused".into());
                outcome.took = t0.elapsed();
                return outcome;
            }
            let Some(index) = server else {
                outcome.answer = Err("granted, but given no server".into());
                return outcome;
            };
            outcome.server = Some(index);

            // Forwarded as the same frame, on the broker's own connection to
            // that server, under the agent's request id.
            // A host port of the broker's own for every forwarded call: each
            // agent numbers its calls from 1, so the call id alone would put
            // two agents on one server at the same port.
            let port = BROKER_PORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let link = match Link::open(fleet[index].device.clone(), port, name).await {
                Ok(link) => link,
                Err(e) => {
                    outcome.answer = Err(e);
                    return outcome;
                }
            };
            if let Err(e) = link
                .send(&frame(call.id, Kind::ToolCall, prompt.as_bytes()))
                .await
            {
                outcome.answer = Err(format!("forward: {e}"));
                return outcome;
            }
            let mut from_server = Vec::new();
            let reply = link.frame(&mut from_server, THINKING).await;
            outcome.took = t0.elapsed();
            match reply {
                Some((header, body)) if header.kind == Kind::ToolResult && header.id == call.id => {
                    let answer = String::from_utf8_lossy(&body).trim().to_string();
                    let _ = agent
                        .send(&frame(call.id, Kind::ToolResult, answer.as_bytes()))
                        .await;
                    outcome.answer = Ok(answer);
                }
                Some((header, body)) => {
                    let _ = agent
                        .send(&frame(call.id, Kind::Error, b"the model failed"))
                        .await;
                    outcome.answer = Err(format!(
                        "the server sent {:?} for {}: {}",
                        header.kind,
                        header.id,
                        String::from_utf8_lossy(&body)
                    ));
                }
                None => {
                    let _ = agent
                        .send(&frame(call.id, Kind::Error, b"the model did not answer"))
                        .await;
                    outcome.answer = Err("the server did not answer".into());
                }
            }
            outcome
        }));
    }
    let mut outcomes = Vec::new();
    for task in asking {
        match task.await {
            Ok(outcome) => outcomes.push(outcome),
            Err(e) => {
                eprintln!("broker        : FAILED — {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }

    let mut ok = true;
    for outcome in &outcomes {
        match (&outcome.answer, outcome.server) {
            (Ok(answer), Some(server)) => println!(
                "{:<6}        : infer-{server} answered {answer:?} in {}",
                outcome.name,
                ms(outcome.took)
            ),
            (Err(e), _) if e == "refused" => println!(
                "{:<6}        : asked, refused at the gate in {}",
                outcome.name,
                ms(outcome.took)
            ),
            (Err(e), _) => {
                ok = false;
                println!("{:<6}        : FAILED — {e}", outcome.name);
            }
            (Ok(_), None) => unreachable!("an answer comes from a server"),
        }
    }

    // ── the assertions: at each agent's console, and at the servers ─────
    println!();
    for (index, (name, _, expected, granted)) in AGENTS.iter().enumerate() {
        let vm = &agents[index].0;
        let want = if *granted { *expected } else { "agent denied" };
        let arrived = wait_for(BOUND, || async { vm.console_output().await.contains(want) }).await;
        match (arrived, granted) {
            (Some(()), true) => println!("{name:<6} guest  : the answer reached it — {want:?}"),
            (Some(()), false) => println!("{name:<6} guest  : refused, and told which request"),
            (None, _) => {
                ok = false;
                println!("{name:<6} guest  : FAILED — {want:?} never reached its console");
            }
        }
    }
    let mut prompts = 0usize;
    for (index, server) in fleet.iter().enumerate() {
        let console = server.vm.console_output().await;
        let asked: Vec<&str> = console
            .lines()
            .filter_map(|l| l.strip_prefix("prompt   : "))
            .collect();
        prompts += asked.len();
        println!("infer-{index} model  : {} prompt(s) {asked:?}", asked.len());
        for line in console
            .lines()
            .filter(|l| l.starts_with("prefill  :") || l.starts_with("decode   :"))
        {
            println!("infer-{index} model  : {line}");
        }
    }
    let allowed = AGENTS.iter().filter(|a| a.3).count();
    if prompts != allowed {
        ok = false;
        println!(
            "servers       : FAILED — {prompts} prompt(s) reached a model, and {allowed} agent(s) \
             were allowed to ask"
        );
    } else {
        println!(
            "servers       : {prompts} prompt(s) reached a model, one per allowed agent; the \
             refused agent reached none"
        );
    }

    for (vm, _) in &agents {
        let _ = vm.stop().await;
    }
    for server in fleet.iter() {
        let _ = server.vm.stop().await;
    }
    println!();
    if ok {
        println!(
            "result        : agents in hardware-isolated sandboxes asked a model that runs in \
             sandboxes of its own, restored from one snapshot, through the capability graph"
        );
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}
