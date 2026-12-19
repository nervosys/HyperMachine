//! `hm sandbox run`: run a host program under [`hv2_sandbox::ProcessSandbox`],
//! with its output streamed live and its exit code passed back.
//!
//! Before the program starts, a report on stderr says, for every control the
//! run asked for, whether this host enforces it or why not. By default a
//! control this host cannot enforce is dropped and reported (best effort);
//! `--strict` refuses the run instead.
//!
//! `hm sandbox exec` is the same run as one JSON document in and one out
//! ([`hv2_sandbox::request`]), for a caller that is a program.
//!
//! Exit codes follow `timeout(1)` and the shells: the program's own code;
//! 124 when the wall-clock deadline killed it; 128+N for a signal; 125 when
//! the run was refused or could not be confined; 127 when the program could
//! not be started; 130 when interrupted.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use clap::{Args, ValueEnum};
use serde_json::json;

use hv2_sandbox::{
    Control, FilesystemPolicy, GcpuTransportConfig, GpuCubinLaunch, GpuSandbox, GpuSpec,
    NetworkPolicy, OutputStream, ProcessSandbox, RunIo, Sandbox, SandboxCommand, SandboxError,
    SandboxSpec,
};

/// How the enforcement report is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Report {
    /// Human-readable, on stderr.
    Text,
    /// One JSON object, on stderr.
    Json,
    /// No report.
    None,
}

/// What the program may reach on the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Net {
    /// No network (loopback only, where the host can isolate it).
    Deny,
    /// The host's network.
    Host,
    /// One port on the host's loopback, where a proxy listens, and nothing
    /// else.
    Proxy(u16),
}

impl std::str::FromStr for Net {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "deny" => Ok(Self::Deny),
            "host" => Ok(Self::Host),
            other => match other.strip_prefix("proxy:").map(str::parse::<u16>) {
                Some(Ok(port)) if port != 0 => Ok(Self::Proxy(port)),
                _ => Err(format!(
                    "`deny`, `host`, or `proxy:PORT` with a port from 1 to 65535, not {other:?}"
                )),
            },
        }
    }
}

/// `hm sandbox run` arguments.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// Memory ceiling, e.g. 512M, 4G.
    #[arg(long, value_parser = parse_size)]
    pub memory: Option<u64>,
    /// CPU-time ceiling, in seconds.
    #[arg(long)]
    pub cpu_time: Option<u64>,
    /// CPU rate ceiling, in CPUs: `0.5` is half of one core, `2` two cores.
    #[arg(long, value_parser = parse_cpus)]
    pub cpus: Option<u32>,
    /// Wall-clock deadline, in seconds; the whole process tree is killed at it.
    #[arg(long)]
    pub wall_clock: Option<u64>,
    /// Ceiling on processes and threads.
    #[arg(long)]
    pub max_processes: Option<u32>,
    /// Network access: `deny`, `host`, or `proxy:PORT` for nothing but that
    /// port on this machine's loopback, where a proxy of yours listens. Point
    /// the program at it yourself, with `--env HTTPS_PROXY=...` or its like.
    #[arg(long, default_value = "deny")]
    pub net: Net,
    /// A host the program may reach, and with any given, the only ones:
    /// `example.com`, `*.example.com`, an address or a range. Repeatable.
    /// `hm` listens as a proxy for the run, points the program at it with
    /// `HTTPS_PROXY` and its like, and refuses what is not listed. A program
    /// that ignores those variables reaches nothing. Not with `--net`.
    #[arg(long = "allow-host", value_name = "HOST")]
    pub allow_host: Vec<String>,
    /// Filesystem view: `host`, or `isolated:ROOT` to make ROOT the program's `/`.
    #[arg(long, default_value = "host")]
    pub fs: String,
    /// A host path the program may read: mounted read-only at the same path
    /// inside `--fs isolated:ROOT`, and opened to it where its containment
    /// would otherwise hide it (a Windows program run with no network).
    #[arg(long = "ro", value_name = "PATH")]
    pub read_only: Vec<PathBuf>,
    /// A host path the program may read and write, where its containment
    /// would otherwise hide it. Inside `--fs isolated:ROOT`, Linux only.
    #[arg(long = "rw", value_name = "PATH")]
    pub read_write: Vec<PathBuf>,
    /// A host path closed to the program, with everything under it, even
    /// under a `--ro` or `--rw` path.
    #[arg(long = "deny", value_name = "PATH")]
    pub denied: Vec<PathBuf>,
    /// Let the program reach only the `--ro` and `--rw` paths, and nothing
    /// else of yours.
    #[arg(long)]
    pub confine_paths: bool,
    /// Working directory.
    #[arg(long)]
    pub workdir: Option<PathBuf>,
    /// Set a variable: K=V. Repeatable.
    #[arg(long = "env", value_name = "K=V")]
    pub env: Vec<String>,
    /// Pass a host variable through by name. Repeatable.
    #[arg(long = "pass-env", value_name = "NAME")]
    pub pass_env: Vec<String>,
    /// Start from an empty environment instead of PATH, HOME, TEMP and the
    /// rest a program needs to run.
    #[arg(long)]
    pub clean_env: bool,
    /// Hide the host's processes from the program.
    #[arg(long)]
    pub isolate_processes: bool,
    /// Bar the program from gaining privileges.
    #[arg(long)]
    pub no_new_privileges: bool,
    /// Keep the program from the desktop: the clipboard, other programs'
    /// windows, system and display settings, logging off.
    #[arg(long)]
    pub isolate_ui: bool,
    /// Refuse to run if any asked-for control cannot be enforced here.
    #[arg(long)]
    pub strict: bool,
    /// How to report what is enforced.
    #[arg(long, value_enum, default_value = "text")]
    pub report: Report,
    /// The program and its arguments, after `--`.
    #[arg(last = true, required = true, value_name = "CMD")]
    pub command: Vec<String>,
}

/// `0.5`, `1`, `2.25`: CPUs as thousandths of one (`1.5` is 1500), with at
/// most three decimals and at least `0.01`, the least the kernel can cap.
pub fn parse_cpus(text: &str) -> Result<u32, String> {
    let bad = || format!("{text:?} is not a number of CPUs like 0.5 or 2");
    let t = text.trim();
    let (whole, frac) = t.split_once('.').unwrap_or((t, ""));
    if (whole.is_empty() && frac.is_empty())
        || frac.len() > 3
        || !whole
            .chars()
            .chain(frac.chars())
            .all(|c| c.is_ascii_digit())
    {
        return Err(bad());
    }
    let whole: u32 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| bad())?
    };
    let frac: u32 = format!("{frac:0<3}").parse().map_err(|_| bad())?;
    let millicores = whole
        .checked_mul(1000)
        .and_then(|w| w.checked_add(frac))
        .ok_or_else(bad)?;
    if millicores < 10 {
        return Err(format!(
            "{text:?} is below 0.01 CPU, the least that can be capped"
        ));
    }
    Ok(millicores)
}

/// `512`, `64K`, `512M`, `4G` (binary units; a trailing `B` or `iB` is fine).
pub fn parse_size(text: &str) -> Result<u64, String> {
    let t = text.trim();
    let lower = t.to_ascii_lowercase();
    let t = if lower.ends_with("ib") {
        &t[..t.len() - 2]
    } else if lower.ends_with('b') {
        &t[..t.len() - 1]
    } else {
        t
    };
    let (digits, shift) = match t.chars().last() {
        Some('K' | 'k') => (&t[..t.len() - 1], 10),
        Some('M' | 'm') => (&t[..t.len() - 1], 20),
        Some('G' | 'g') => (&t[..t.len() - 1], 30),
        Some('T' | 't') => (&t[..t.len() - 1], 40),
        _ => (t, 0),
    };
    let n: u64 = digits
        .trim()
        .parse()
        .map_err(|_| format!("{text:?} is not a size like 512M or 4G"))?;
    n.checked_shl(shift)
        .filter(|v| v >> shift == n)
        .ok_or_else(|| format!("{text:?} is too large"))
}

/// The spec `args` asks for.
pub fn spec_of(args: &RunArgs) -> Result<SandboxSpec> {
    let filesystem = match args.fs.as_str() {
        // `--ro` here is a grant: a path opened where containment hides it.
        "host" => FilesystemPolicy::Host,
        other => match other.strip_prefix("isolated:") {
            Some(root) if !root.is_empty() => FilesystemPolicy::Isolated {
                root: PathBuf::from(root),
                read_only: args.read_only.clone(),
            },
            _ => bail!("--fs is `host` or `isolated:ROOT`, not {other:?}"),
        },
    };
    Ok(SandboxSpec {
        memory_bytes: args.memory,
        max_processes: args.max_processes,
        cpu_time: args.cpu_time.map(Duration::from_secs),
        cpu_millicores: args.cpus,
        wall_clock: args.wall_clock.map(Duration::from_secs),
        network: match args.net {
            Net::Deny => NetworkPolicy::Denied,
            Net::Host => NetworkPolicy::Host,
            Net::Proxy(port) => NetworkPolicy::Proxy { port },
        },
        // Inside an isolated root `--ro` is already one of its mounts.
        grants: hv2_sandbox::PathGrants {
            read_only: if matches!(filesystem, FilesystemPolicy::Host) {
                args.read_only.clone()
            } else {
                Vec::new()
            },
            read_write: args.read_write.clone(),
            denied: args.denied.clone(),
        },
        confine_paths: args.confine_paths,
        filesystem,
        isolate_processes: args.isolate_processes,
        no_new_privileges: args.no_new_privileges,
        isolate_ui: args.isolate_ui,
        best_effort: !args.strict,
        syscall_shield: None,
        denied_syscalls: Vec::new(),
        run_as: None,
        id_range: None,
        cgroup_watch: None,
        gpu: None,
    })
}

/// The environment `args` gives the program.
pub fn env_of(
    args: &RunArgs,
    host: impl Fn(&str) -> Option<String>,
) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    if !args.clean_env {
        for name in hv2_sandbox::HOST_BASE_ENV {
            if let Some(v) = host(name) {
                env.insert((*name).to_string(), v);
            }
        }
    }
    for name in &args.pass_env {
        match host(name) {
            Some(v) => {
                env.insert(name.clone(), v);
            }
            None => bail!("--pass-env {name}: not set here"),
        }
    }
    for pair in &args.env {
        let (k, v) = pair
            .split_once('=')
            .filter(|(k, _)| !k.is_empty())
            .ok_or_else(|| anyhow!("--env {pair:?}: expected K=V"))?;
        env.insert(k.to_string(), v.to_string());
    }
    Ok(env)
}

/// What the run asked for against what this host enforces, as a report.
pub fn report_of(sandbox: &dyn Sandbox, spec: &SandboxSpec) -> serde_json::Value {
    let controls = sandbox.controls();
    let rows: Vec<serde_json::Value> = spec
        .required()
        .into_iter()
        .map(|c: Control| {
            if controls.enforces(c) {
                json!({ "control": c.to_string(), "enforced": true })
            } else {
                json!({
                    "control": c.to_string(),
                    "enforced": false,
                    "reason": controls.reason(c).unwrap_or("not available on this host"),
                })
            }
        })
        .collect();
    json!({
        "backend": sandbox.name(),
        "os": std::env::consts::OS,
        "mode": if spec.best_effort { "best-effort" } else { "strict" },
        "controls": rows,
    })
}

fn print_report(report: &serde_json::Value, how: Report) {
    let mut err = std::io::stderr().lock();
    match how {
        Report::None => {}
        Report::Json => {
            let _ = writeln!(err, "{report}");
        }
        Report::Text => {
            let _ = writeln!(
                err,
                "hm sandbox: {} backend on {}, {}",
                report["backend"].as_str().unwrap_or("?"),
                report["os"].as_str().unwrap_or("?"),
                report["mode"].as_str().unwrap_or("?")
            );
            for row in report["controls"].as_array().into_iter().flatten() {
                let name = row["control"].as_str().unwrap_or("?");
                if row["enforced"].as_bool() == Some(true) {
                    let _ = writeln!(err, "  enforced     {name}");
                } else {
                    let _ = writeln!(
                        err,
                        "  NOT ENFORCED {name}: {}",
                        row["reason"].as_str().unwrap_or("")
                    );
                }
            }
        }
    }
}

/// The variables a program reads to find its proxy. Both cases, because
/// programs differ on which they read: curl takes only the lower-case
/// `http_proxy`.
const PROXY_ENV: [&str; 4] = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"];

/// Make `hosts` the run's whole network.
///
/// Starts a proxy on this machine's loopback that lets `hosts` through and
/// refuses the rest, keeps the run to that proxy's port, and points the
/// program at it wherever `env` does not already say otherwise. The proxy
/// stops when what is returned is dropped, so it is held for the run.
///
/// # Errors
///
/// [`SandboxError::InvalidSpec`] for an entry that is neither a name nor an
/// address, and [`SandboxError::Runtime`] when nothing can listen.
pub async fn allow_only(
    hosts: &[String],
    spec: &mut SandboxSpec,
    env: &mut BTreeMap<String, String>,
    observer: Option<hv2_net::forward_proxy::Observer>,
) -> Result<hv2_net::forward_proxy::ForwardProxy, SandboxError> {
    use hv2_net::network_policy::{NetworkPolicy as Egress, Verdict};
    // No internet but what is listed: the list is the whole of it.
    let policy = Egress::from_e2b(Some(false), hosts, &[], &[], Verdict::Deny)
        .map_err(|e| SandboxError::InvalidSpec(format!("allowed host: {e}")))?;
    let proxy = hv2_net::forward_proxy::ForwardProxy::start(policy, observer)
        .await
        .map_err(|e| SandboxError::Runtime(format!("the proxy could not listen: {e}")))?;
    spec.network = NetworkPolicy::Proxy { port: proxy.port() };
    let address = format!("http://127.0.0.1:{}", proxy.port());
    for name in PROXY_ENV {
        env.entry(name.to_string())
            .or_insert_with(|| address.clone());
    }
    Ok(proxy)
}

/// Execution backend selected by `hm sandbox exec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ExecBackend {
    /// OS process confinement via [`ProcessSandbox`] (default).
    #[default]
    Process,
    /// GCPU bare-metal Linux CUDA + MPS + enclave confinement via [`GpuSandbox`].
    Gpu,
}

/// `hm sandbox exec` arguments.
#[derive(Debug, Args)]
pub struct ExecArgs {
    /// Execution backend (`process` default, or `gpu` for GCPU GPU sandboxing).
    #[arg(long, value_enum, default_value_t = ExecBackend::Process)]
    pub backend: ExecBackend,

    /// Path to a pre-compiled CUDA `.cubin` kernel (`--backend gpu`, e.g. from `ptx-nvidia-tile`).
    #[arg(long, value_name = "PATH")]
    pub cubin: Option<PathBuf>,

    /// Kernel entry symbol name when executing `--cubin`.
    #[arg(long = "cubin-entry", value_name = "SYMBOL")]
    pub cubin_entry: Option<String>,

    /// Target CUDA SM architecture (e.g. `sm_80`, `sm_90`) when executing `--cubin`.
    #[arg(long = "cubin-arch", value_name = "SM")]
    pub cubin_arch: Option<String>,

    /// CUDA launch grid dimensions `GX,GY,GZ` or single 1D count (defaults to `1,1,1`).
    #[arg(long = "cubin-grid", value_name = "GX,GY,GZ")]
    pub cubin_grid: Option<String>,

    /// CUDA launch thread block dimensions `BX,BY,BZ` or single 1D count (defaults to `1,1,1`).
    #[arg(long = "cubin-block", value_name = "BX,BY,BZ")]
    pub cubin_block: Option<String>,

    /// Dynamic shared memory bytes per block when executing `--cubin`.
    #[arg(long = "cubin-shared-mem", default_value_t = 0)]
    pub cubin_shared_mem: u32,

    /// Optional JSON-encoded kernel arguments / buffer bindings for `--cubin`.
    #[arg(long = "cubin-params", value_name = "JSON")]
    pub cubin_params: Option<String>,

    /// GCPU VRAM arena ceiling in bytes (`--backend gpu`).
    #[arg(long = "vram-arena", value_name = "BYTES")]
    pub vram_arena: Option<u64>,

    /// GPU wall-clock deadline in milliseconds (`--backend gpu`).
    #[arg(long = "timeout-ms", value_name = "MS")]
    pub timeout_ms: Option<u64>,

    /// Authenticated tenant principal (`X-Tenant-Id`) owning the GPU trust domain.
    #[arg(long = "tenant-id", value_name = "TENANT")]
    pub tenant_id: Option<String>,

    /// Existing GCPU CoW sandbox identifier to run inside.
    #[arg(long = "sandbox-id", value_name = "ID")]
    pub sandbox_id: Option<String>,

    /// Require GCPU `--cc-explicit` HBM-only encrypted enclave (`--backend gpu`).
    #[arg(long)]
    pub enclave: bool,

    /// Opt into best-effort control relaxation (reported in `unenforced`; never bypasses unsupported OS/MPS checks).
    #[arg(long = "best-effort")]
    pub best_effort: bool,

    /// Explicit GCPU worker endpoint (`unix://...`, `http://127.0.0.1:PORT`, or `https://...`).
    #[arg(long = "gcpu-endpoint", value_name = "URL")]
    pub gcpu_endpoint: Option<String>,

    /// Bearer token for an authenticated remote/loopback GCPU worker.
    /// Prefer the `GCPU_AUTH_TOKEN` environment variable, read when this is
    /// absent: a command line is visible to every user on the host.
    #[arg(long = "gcpu-token", value_name = "TOKEN")]
    pub gcpu_token: Option<String>,

    /// A file holding the JSON request; standard input when absent or `-` (optional with `--backend gpu --cubin`).
    #[arg(value_name = "REQUEST")]
    pub request: Option<PathBuf>,
}

/// The exit code of `hm sandbox exec` when the request did not run: it was
/// not a request, asked for something this host cannot enforce, or its
/// program could not be started. The response says which.
pub const EXEC_REFUSED: i32 = 2;

/// Bytes as a response carries them: as text, and when they are not UTF-8,
/// as base64 beside a lossy copy, so nothing is lost and text stays readable.
fn stream_of(response: &mut serde_json::Value, name: &str, bytes: Vec<u8>) {
    match String::from_utf8(bytes) {
        Ok(text) => response[name] = json!(text),
        Err(e) => {
            use base64::Engine;
            let bytes = e.into_bytes();
            response[name] = json!(String::from_utf8_lossy(&bytes));
            response[format!("{name}Base64")] =
                json!(base64::engine::general_purpose::STANDARD.encode(&bytes));
        }
    }
}

/// The response to a request, and the exit code to leave with.
///
/// `report` is what the host enforces of what was asked ([`report_of`]). A
/// run that happened answers with the workload's exit, output and anything
/// dropped, and exit code zero whatever the workload's own was: the response
/// is where a caller reads that. A run that did not happen answers with an
/// error and [`EXEC_REFUSED`].
pub fn response_of(
    report: Option<serde_json::Value>,
    result: Result<hv2_sandbox::SandboxOutput, SandboxError>,
) -> (serde_json::Value, i32) {
    let mut response = json!({ "version": hv2_sandbox::request::VERSION });
    if let Some(report) = report {
        for key in ["backend", "os", "controls"] {
            response[key] = report[key].clone();
        }
    }
    match result {
        Ok(output) => {
            response["exitCode"] = json!(output.exit_code);
            response["signal"] = json!(output.signal);
            response["killedBy"] = json!(output.killed_by.map(|c| c.to_string()));
            response["unenforced"] = json!(output
                .unenforced
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>());
            stream_of(&mut response, "stdout", output.stdout);
            stream_of(&mut response, "stderr", output.stderr);
            (response, 0)
        }
        Err(error) => {
            let kind = match &error {
                SandboxError::InvalidSpec(_) => "invalid",
                SandboxError::Unsupported { .. } => "unsupported",
                SandboxError::Spawn { .. } => "spawn",
                SandboxError::ConfinementFailed { .. } => "confinement",
                _ => "runtime",
            };
            response["error"] = json!({ "kind": kind, "message": error.to_string() });
            (response, EXEC_REFUSED)
        }
    }
}

fn parse_cubin_dim3(raw: &str, flag: &str) -> Result<[u32; 3], SandboxError> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    let dims = match parts.as_slice() {
        [x] => {
            let v = x.parse::<u32>().map_err(|_| {
                SandboxError::InvalidSpec(format!("{flag} invalid dimension {raw:?}"))
            })?;
            [v, 1, 1]
        }
        [x, y, z] => {
            let vx = x.parse::<u32>().map_err(|_| {
                SandboxError::InvalidSpec(format!("{flag} invalid x dimension in {raw:?}"))
            })?;
            let vy = y.parse::<u32>().map_err(|_| {
                SandboxError::InvalidSpec(format!("{flag} invalid y dimension in {raw:?}"))
            })?;
            let vz = z.parse::<u32>().map_err(|_| {
                SandboxError::InvalidSpec(format!("{flag} invalid z dimension in {raw:?}"))
            })?;
            [vx, vy, vz]
        }
        _ => {
            return Err(SandboxError::InvalidSpec(format!(
                "{flag} expects N or GX,GY,GZ; got {raw:?}"
            )))
        }
    };
    if dims.contains(&0) {
        return Err(SandboxError::InvalidSpec(format!(
            "{flag} dimensions must all be >= 1"
        )));
    }
    Ok(dims)
}

fn read_request_source(
    request_path: Option<&std::path::Path>,
    optional_for_cli_cubin: bool,
) -> Result<Option<String>> {
    match request_path {
        Some(path) if path != std::path::Path::new("-") => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| anyhow!("reading {}: {e}", path.display()))?;
            Ok(Some(text))
        }
        _ => {
            if optional_for_cli_cubin && std::io::stdin().is_terminal() {
                return Ok(None);
            }
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut text)?;
            if optional_for_cli_cubin && text.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(text))
            }
        }
    }
}

fn build_gpu_exec_inputs(
    args: &ExecArgs,
    request_text: Option<&str>,
) -> Result<(SandboxCommand, SandboxSpec), SandboxError> {
    if let Some(ref params_raw) = args.cubin_params {
        serde_json::from_str::<serde_json::Value>(params_raw).map_err(|e| {
            SandboxError::InvalidSpec(format!("--cubin-params must be valid JSON: {e}"))
        })?;
    }
    let cli_grid = args
        .cubin_grid
        .as_deref()
        .map(|s| parse_cubin_dim3(s, "--cubin-grid"))
        .transpose()?;
    let cli_block = args
        .cubin_block
        .as_deref()
        .map(|s| parse_cubin_dim3(s, "--cubin-block"))
        .transpose()?;

    let (command, mut spec) = if let Some(text) = request_text {
        hv2_sandbox::request::GpuRequest::from_json(text)?.into_parts()?
    } else if args.cubin.is_some() {
        let default_vram = args.vram_arena.unwrap_or(512 * 1024 * 1024);
        let default_timeout = Duration::from_millis(args.timeout_ms.unwrap_or(30_000));
        (
            SandboxCommand::new(""),
            SandboxSpec::gpu_isolated(default_vram, default_timeout),
        )
    } else {
        return Err(SandboxError::InvalidSpec(
            "expected a JSON request or --cubin kernel path".to_string(),
        ));
    };

    let mut gpu = spec.gpu.unwrap_or(GpuSpec {
        no_host_network: true,
        trust_domain_isolated: true,
        ..Default::default()
    });

    if let Some(vram) = args.vram_arena {
        gpu.vram_arena_bytes = Some(vram);
    }
    if let Some(ms) = args.timeout_ms {
        gpu.wall_clock = Some(Duration::from_millis(ms));
    }
    if let Some(ref tenant) = args.tenant_id {
        gpu.tenant_id = Some(tenant.clone());
    }
    if let Some(ref sbx_id) = args.sandbox_id {
        gpu.sandbox_id = Some(sbx_id.clone());
    }
    if args.enclave {
        gpu.encrypted_enclave = true;
    }

    if let Some(ref cubin_path) = args.cubin {
        let mut launch = gpu.cubin.unwrap_or_else(|| GpuCubinLaunch {
            path: cubin_path.clone(),
            ..Default::default()
        });
        launch.path = cubin_path.clone();
        apply_cubin_cli_overrides(&mut launch, args, cli_grid, cli_block);
        gpu.cubin = Some(launch);
    } else if cli_grid.is_some()
        || cli_block.is_some()
        || args.cubin_entry.is_some()
        || args.cubin_arch.is_some()
        || args.cubin_shared_mem > 0
        || args.cubin_params.is_some()
    {
        if let Some(ref mut launch) = gpu.cubin {
            apply_cubin_cli_overrides(launch, args, cli_grid, cli_block);
        } else {
            return Err(SandboxError::InvalidSpec(
                "--cubin-* launch options require --cubin or gpu.cubin in the request".to_string(),
            ));
        }
    }

    if args.best_effort {
        spec.best_effort = true;
    }
    spec.gpu = Some(gpu);
    Ok((command, spec))
}

fn apply_cubin_cli_overrides(
    launch: &mut GpuCubinLaunch,
    args: &ExecArgs,
    cli_grid: Option<[u32; 3]>,
    cli_block: Option<[u32; 3]>,
) {
    if let Some(ref entry) = args.cubin_entry {
        launch.entry = Some(entry.clone());
    }
    if let Some(ref arch) = args.cubin_arch {
        launch.arch = Some(arch.clone());
    }
    if let Some(grid) = cli_grid {
        launch.grid = grid;
    }
    if let Some(block) = cli_block {
        launch.block = block;
    }
    if args.cubin_shared_mem > 0 {
        launch.shared_mem_bytes = args.cubin_shared_mem;
    }
    if let Some(ref params_json) = args.cubin_params {
        launch.params_json = Some(params_json.clone());
    }
}

async fn exec_gpu(args: ExecArgs) -> Result<(serde_json::Value, i32)> {
    let request_text = read_request_source(args.request.as_deref(), args.cubin.is_some())?;
    let (command, spec) = match build_gpu_exec_inputs(&args, request_text.as_deref()) {
        Ok(parts) => parts,
        Err(refused) => {
            let (mut resp, code) = response_of(None, Err(refused));
            resp["backend"] = json!("gpu");
            resp["os"] = json!(std::env::consts::OS);
            resp["device"] = serde_json::Value::Null;
            resp["deadlineMs"] = args
                .timeout_ms
                .map(|ms| json!(ms))
                .unwrap_or(serde_json::Value::Null);
            return Ok((resp, code));
        }
    };

    let endpoint = args.gcpu_endpoint.clone();
    let token = args
        .gcpu_token
        .clone()
        .or_else(|| std::env::var("GCPU_AUTH_TOKEN").ok())
        .filter(|t| !t.is_empty());
    let fallback_deadline = spec
        .gpu
        .as_ref()
        .and_then(|g| g.wall_clock)
        .map(|d| d.as_millis() as u64);

    let outcome = tokio::task::spawn_blocking(move || {
        let sandbox = match endpoint {
            Some(ep) => {
                let transport = GcpuTransportConfig::from_endpoint_str(&ep, token)?;
                GpuSandbox::connect(transport)?
            }
            None => GpuSandbox::new(),
        };
        let report = report_of(&sandbox, &spec);
        let probe_device = sandbox.probe().device.clone();
        let run_result = sandbox.run(&command, &spec);
        let telemetry = sandbox.last_telemetry();
        Ok::<_, SandboxError>((report, probe_device, telemetry, run_result))
    })
    .await?;

    match outcome {
        Err(err) => {
            let (mut resp, code) = response_of(None, Err(err));
            resp["backend"] = json!("gpu");
            resp["os"] = json!(std::env::consts::OS);
            resp["device"] = serde_json::Value::Null;
            resp["deadlineMs"] = fallback_deadline
                .map(|ms| json!(ms))
                .unwrap_or(serde_json::Value::Null);
            Ok((resp, code))
        }
        Ok((report, probe_device, telemetry, run_result)) => {
            let device_json = telemetry
                .as_ref()
                .and_then(|t| t.device.as_ref())
                .or(probe_device.as_ref())
                .and_then(|d| serde_json::to_value(d).ok())
                .unwrap_or(serde_json::Value::Null);
            let deadline_json = telemetry
                .as_ref()
                .and_then(|t| t.deadline_ms)
                .or(fallback_deadline)
                .map(|ms| json!(ms))
                .unwrap_or(serde_json::Value::Null);
            let (mut resp, code) = response_of(Some(report), run_result);
            resp["device"] = device_json;
            resp["deadlineMs"] = deadline_json;
            if let Some(telem) = telemetry {
                if let Some(sbx_id) = telem.sandbox_id {
                    resp["sandboxId"] = json!(sbx_id);
                }
                if let Some(elapsed) = telem.elapsed_ms {
                    resp["elapsedMs"] = json!(elapsed);
                }
            }
            Ok((resp, code))
        }
    }
}

/// Run one request: read it, run it, print the response.
pub async fn exec(args: ExecArgs) -> Result<i32> {
    if args.backend == ExecBackend::Gpu {
        let (response, code) = exec_gpu(args).await?;
        println!("{response}");
        return Ok(code);
    }

    if args.cubin.is_some()
        || args.enclave
        || args.gcpu_endpoint.is_some()
        || args.vram_arena.is_some()
        || args.tenant_id.is_some()
        || args.sandbox_id.is_some()
    {
        let (response, code) = response_of(
            None,
            Err(SandboxError::InvalidSpec(
                "GPU flags (--cubin, --enclave, --vram-arena, --tenant-id, --sandbox-id, --gcpu-endpoint) require --backend gpu"
                    .to_string(),
            )),
        );
        println!("{response}");
        return Ok(code);
    }

    let text = read_request_source(args.request.as_deref(), false)?.unwrap_or_default();
    let (response, code) = match hv2_sandbox::request::Request::from_json(&text) {
        Err(refused) => response_of(None, Err(refused)),
        Ok(request) => {
            let hosts = request.network.allow.clone();
            let (mut command, mut spec) = request.into_parts();
            // Held until the run is over: dropping it stops the proxy.
            let proxy = if hosts.is_empty() {
                Ok(None)
            } else {
                allow_only(&hosts, &mut spec, &mut command.env, None)
                    .await
                    .map(Some)
            };
            match proxy {
                Err(refused) => response_of(None, Err(refused)),
                Ok(_proxy) => {
                    let sandbox = ProcessSandbox::new();
                    let report = report_of(&sandbox, &spec);
                    let result =
                        tokio::task::spawn_blocking(move || sandbox.run(&command, &spec)).await?;
                    response_of(Some(report), result)
                }
            }
        }
    };
    println!("{response}");
    Ok(code)
}

/// Run it: report, stream, and return the exit code to leave with.
pub async fn run(args: RunArgs) -> Result<i32> {
    let mut spec = spec_of(&args)?;
    let mut env = env_of(&args, |k| std::env::var(k).ok())?;
    // Held until the run is over: dropping it stops the proxy.
    let _proxy = if args.allow_host.is_empty() {
        None
    } else {
        if args.net != Net::Deny {
            bail!(
                "--allow-host is a network of its own, everything closed but the hosts \
                 named; it does not go with --net"
            );
        }
        let refusals: Option<hv2_net::forward_proxy::Observer> = (args.report != Report::None)
            .then(|| {
                Arc::new(|decision: &hv2_net::forward_proxy::Decision| {
                    if !decision.allowed {
                        eprintln!(
                            "hm sandbox: refused {}:{} ({})",
                            decision.host, decision.port, decision.reason
                        );
                    }
                }) as hv2_net::forward_proxy::Observer
            });
        Some(
            allow_only(&args.allow_host, &mut spec, &mut env, refusals)
                .await
                .map_err(|e| anyhow!("{e}"))?,
        )
    };
    let (program, rest) = args
        .command
        .split_first()
        .ok_or_else(|| anyhow!("no program to run"))?;
    let mut command = SandboxCommand::new(program.clone()).args(rest.iter().cloned());
    command.env = env;
    command.working_dir = args.workdir.clone();

    let sandbox = ProcessSandbox::new();
    print_report(&report_of(&sandbox, &spec), args.report);

    let cancel = Arc::new(AtomicBool::new(false));
    let io = RunIo {
        on_output: Some(Arc::new(|stream, bytes: &[u8]| match stream {
            OutputStream::Stdout => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
            OutputStream::Stderr => {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(bytes);
                let _ = err.flush();
            }
        })),
        cancel: Some(Arc::clone(&cancel)),
        on_start: None,
    };

    let mut task = tokio::task::spawn_blocking(move || sandbox.run_with(&command, &spec, &io));
    let mut interrupted = false;
    let result = loop {
        tokio::select! {
            joined = &mut task => break joined?,
            _ = tokio::signal::ctrl_c(), if !interrupted => {
                interrupted = true;
                cancel.store(true, Ordering::SeqCst);
            }
        }
    };

    Ok(match result {
        _ if interrupted => 130,
        Ok(output) => {
            if !output.unenforced.is_empty() && args.report != Report::None {
                let names: Vec<String> =
                    output.unenforced.iter().map(ToString::to_string).collect();
                eprintln!("hm sandbox: ran without {}", names.join(", "));
            }
            match (output.killed_by, output.exit_code, output.signal) {
                (Some(Control::WallClock), _, _) => {
                    eprintln!("hm sandbox: killed at the wall-clock deadline");
                    124
                }
                (Some(control), _, _) => {
                    eprintln!("hm sandbox: killed by the {control}");
                    125
                }
                (None, Some(code), _) => code,
                (None, None, Some(signal)) => 128i32.saturating_add(signal),
                (None, None, None) => 1,
            }
        }
        Err(SandboxError::Spawn { program, source }) => {
            eprintln!("hm sandbox: could not start {program}: {source}");
            127
        }
        Err(SandboxError::Unsupported { controls }) => {
            eprintln!(
                "hm sandbox: --strict, and this host cannot enforce: {}. Drop --strict to run without them, or drop the flags that ask for them.",
                controls.join("; ")
            );
            125
        }
        Err(e) => {
            eprintln!("hm sandbox: {e}");
            125
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct T {
        #[command(flatten)]
        args: RunArgs,
    }

    fn parse(argv: &[&str]) -> RunArgs {
        T::try_parse_from(std::iter::once("t").chain(argv.iter().copied()))
            .unwrap()
            .args
    }

    #[test]
    fn cpus_parse_as_thousandths_of_one() {
        assert_eq!(parse_cpus("1.5"), Ok(1500));
        assert_eq!(parse_cpus("2"), Ok(2000));
        assert_eq!(parse_cpus("0.25"), Ok(250));
        assert_eq!(parse_cpus(".5"), Ok(500));
        assert_eq!(parse_cpus("0.01"), Ok(10));
        assert!(parse_cpus("0.001").is_err());
        assert!(parse_cpus("0").is_err());
        assert!(parse_cpus("1.2345").is_err());
        assert!(parse_cpus("-1").is_err());
        assert!(parse_cpus("two").is_err());
        assert!(parse_cpus(".").is_err());
        assert!(parse_cpus("99999999").is_err());
    }

    #[test]
    fn sizes_parse_in_binary_units() {
        assert_eq!(parse_size("512"), Ok(512));
        assert_eq!(parse_size("64K"), Ok(64 << 10));
        assert_eq!(parse_size("512M"), Ok(512 << 20));
        assert_eq!(parse_size("4G"), Ok(4 << 30));
        assert_eq!(parse_size("4GiB"), Ok(4 << 30));
        assert_eq!(parse_size("2gb"), Ok(2 << 30));
        assert!(parse_size("lots").is_err());
        assert!(parse_size("99999999999T").is_err());
    }

    #[test]
    fn flags_become_the_spec() {
        let a = parse(&[
            "--memory",
            "4G",
            "--cpu-time",
            "60",
            "--cpus",
            "1.5",
            "--wall-clock",
            "90",
            "--max-processes",
            "64",
            "--net",
            "host",
            "--strict",
            "--",
            "prog",
            "arg",
        ]);
        let s = spec_of(&a).unwrap();
        assert_eq!(s.memory_bytes, Some(4 << 30));
        assert_eq!(s.cpu_time, Some(Duration::from_secs(60)));
        assert_eq!(s.cpu_millicores, Some(1500));
        assert_eq!(s.wall_clock, Some(Duration::from_secs(90)));
        assert_eq!(s.max_processes, Some(64));
        assert_eq!(s.network, NetworkPolicy::Host);
        assert!(!s.best_effort);
        assert_eq!(a.command, ["prog", "arg"]);
    }

    #[test]
    fn a_proxy_is_named_by_its_port_and_nothing_else_is_a_network() {
        let s = spec_of(&parse(&["--net", "proxy:3128", "--", "prog"])).unwrap();
        assert_eq!(s.network, NetworkPolicy::Proxy { port: 3128 });
        for wrong in [
            "proxy",
            "proxy:",
            "proxy:0",
            "proxy:70000",
            "proxy:http",
            "none",
        ] {
            assert!(
                T::try_parse_from(["t", "--net", wrong, "--", "prog"]).is_err(),
                "{wrong} was taken for a network"
            );
        }
    }

    /// Allowed hosts become a proxy's port as the whole network, with the
    /// program pointed at it and a caller's own setting left alone.
    #[tokio::test]
    async fn allowed_hosts_become_a_proxy_the_program_is_pointed_at() {
        let args = parse(&["--allow-host", "example.com", "--", "prog"]);
        assert_eq!(args.allow_host, ["example.com"]);
        let mut spec = spec_of(&args).unwrap();
        assert_eq!(spec.network, NetworkPolicy::Denied);
        let mut env = BTreeMap::from([("https_proxy".to_string(), "http://mine:1".to_string())]);

        let proxy = allow_only(&args.allow_host, &mut spec, &mut env, None)
            .await
            .unwrap();
        assert_ne!(proxy.port(), 0);
        assert_eq!(spec.network, NetworkPolicy::Proxy { port: proxy.port() });
        assert!(spec.required().contains(&Control::NetworkProxy));
        let address = format!("http://127.0.0.1:{}", proxy.port());
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy"] {
            assert_eq!(env.get(name), Some(&address), "{name}");
        }
        assert_eq!(env["https_proxy"], "http://mine:1");

        // What is neither a name nor an address is refused, not skipped.
        let mut untouched = spec_of(&args).unwrap();
        let refused = allow_only(
            &["exa*mple.com".to_string()],
            &mut untouched,
            &mut BTreeMap::new(),
            None,
        )
        .await;
        assert!(matches!(refused, Err(SandboxError::InvalidSpec(_))));
        assert_eq!(untouched.network, NetworkPolicy::Denied);
    }

    #[test]
    fn the_defaults_deny_the_network_and_run_best_effort() {
        let s = spec_of(&parse(&["--", "prog"])).unwrap();
        assert_eq!(s.network, NetworkPolicy::Denied);
        assert_eq!(s.filesystem, FilesystemPolicy::Host);
        assert!(s.best_effort);
    }

    #[test]
    fn isolated_filesystems_take_a_root_and_read_only_mounts() {
        let s = spec_of(&parse(&[
            "--fs",
            "isolated:/srv/root",
            "--ro",
            "/usr",
            "--",
            "p",
        ]))
        .unwrap();
        assert_eq!(
            s.filesystem,
            FilesystemPolicy::Isolated {
                root: "/srv/root".into(),
                read_only: vec!["/usr".into()]
            }
        );
        assert!(spec_of(&parse(&["--fs", "isolated:", "--", "p"])).is_err());
        assert!(spec_of(&parse(&["--fs", "chroot", "--", "p"])).is_err());
        // Inside an isolated root `--ro` is a mount and nothing more.
        assert!(s.grants.is_empty());

        // With the host's filesystem, `--ro` and `--rw` are grants: paths
        // opened to the program where its containment would hide them.
        let s = spec_of(&parse(&["--ro", "/usr", "--rw", "/work", "--", "p"])).unwrap();
        assert_eq!(s.filesystem, FilesystemPolicy::Host);
        assert_eq!(s.grants.read_only, vec![std::path::PathBuf::from("/usr")]);
        assert_eq!(s.grants.read_write, vec![std::path::PathBuf::from("/work")]);
    }

    #[test]
    fn the_environment_is_a_base_plus_what_is_named_and_nothing_else() {
        let host = |k: &str| match k {
            "PATH" => Some("/bin".to_string()),
            "SECRET_TOKEN" => Some("t".to_string()),
            "AWS_SECRET_ACCESS_KEY" => Some("k".to_string()),
            _ => None,
        };
        let env = env_of(
            &parse(&["--env", "A=1=2", "--pass-env", "SECRET_TOKEN", "--", "p"]),
            host,
        )
        .unwrap();
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
        assert_eq!(env.get("A").map(String::as_str), Some("1=2"));
        assert_eq!(env.get("SECRET_TOKEN").map(String::as_str), Some("t"));
        assert!(!env.contains_key("AWS_SECRET_ACCESS_KEY"));

        let clean = env_of(&parse(&["--clean-env", "--", "p"]), host).unwrap();
        assert!(clean.is_empty());
        assert!(env_of(&parse(&["--env", "=x", "--", "p"]), host).is_err());
        assert!(env_of(&parse(&["--pass-env", "NOPE", "--", "p"]), host).is_err());
    }
}
