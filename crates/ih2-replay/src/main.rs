//! CLI entrypoint for `ih2-replay` (`record`, `replay`, `compare`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tokio::sync::oneshot;

use ih2_replay::client::{ClientConfig, ReplayClient};
use ih2_replay::compare::{compare_reports, render_markdown, CompareGates};
use ih2_replay::record::serve_proxy;
use ih2_replay::replay::{run_replay, ReplayConfig, StartMode, TimingMode};
use ih2_replay::schema::{
    append_episode_jsonl, generate_corpus, load_episodes, write_episodes_jsonl, ApiDialect,
    CorpusProfile,
};
use ih2_replay::stats::ReplayReport;

#[derive(Debug, Parser)]
#[command(
    name = "ih2-replay",
    version,
    about = "Record, replay without a model, and compare IronHypervisor sandbox episodes at scale"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Record sandbox episodes from live traffic, a live sandbox's history, or a synthetic generator.
    Record {
        #[command(subcommand)]
        mode: RecordMode,
    },
    /// Replay recorded episodes against a node or control-plane pool with no LLM.
    Replay(ReplayArgs),
    /// Compare two replay reports and optionally enforce regression gates.
    Compare(CompareArgs),
}

#[derive(Debug, Subcommand)]
enum RecordMode {
    /// Transparent HTTP reverse proxy that logs Daytona 0.x/2.x and E2B episodes as JSONL.
    Proxy {
        /// Local socket address to bind the proxy listener.
        #[arg(long, default_value = "127.0.0.1:4900")]
        listen: SocketAddr,
        /// Upstream IronHypervisor control-plane or node URL.
        #[arg(long)]
        upstream: String,
        /// Output JSONL file to append completed redacted episodes.
        #[arg(long)]
        out: PathBuf,
    },
    /// Export an episode from an active IronHypervisor sandbox's command history API.
    FromSandbox {
        /// Control-plane or node URL.
        #[arg(long)]
        endpoint: String,
        /// Target sandbox ID.
        #[arg(long)]
        sandbox_id: String,
        /// Dialect label saved in episode metadata.
        #[arg(long, value_enum, default_value = "e2b")]
        api: ApiDialect,
        /// Environment variable holding the control-plane API key.
        #[arg(long, default_value = "IH2_API_KEY")]
        api_key_env: String,
        /// Environment variable holding a standalone node's cluster token.
        #[arg(long, default_value = "IH2_CLUSTER_TOKEN")]
        cluster_token_env: String,
        /// Output JSONL path (appended if it exists).
        #[arg(long)]
        out: PathBuf,
    },
    /// Generate a deterministic corpus of POSIX terminal-agent RL episodes.
    Generate {
        /// Number of episodes to generate.
        #[arg(long, default_value_t = 64)]
        episodes: usize,
        /// Number of steps per episode.
        #[arg(long, default_value_t = 8)]
        steps_per_episode: usize,
        /// Deterministic PRNG seed.
        #[arg(long, default_value_t = 42)]
        seed: u64,
        /// Workload profile (`terminal-rl` includes file upload/download + exec; `exec-only` uses exec only).
        #[arg(long, value_enum, default_value = "terminal-rl")]
        profile: CorpusProfile,
        /// Default template or image name embedded in generated episodes.
        #[arg(long, default_value = "base")]
        template: String,
        /// Requested vCPUs per sandbox.
        #[arg(long, default_value_t = 1)]
        cpus: u32,
        /// Requested memory (MiB) per sandbox.
        #[arg(long, default_value_t = 512)]
        memory_mb: u32,
        /// Source dialect label written into the corpus.
        #[arg(long, value_enum, default_value = "daytona-v0")]
        api: ApiDialect,
        /// Output JSONL file path.
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug, Parser)]
struct ReplayArgs {
    /// Path to a `.jsonl` / `.json` corpus file or directory of episode files.
    #[arg(long)]
    episodes: PathBuf,
    /// Control-plane or node base URL (repeatable for round-robin across replicas).
    #[arg(long = "endpoint", required = true)]
    endpoints: Vec<String>,
    /// Target sandbox API dialect.
    #[arg(long, value_enum, default_value = "daytona-v0")]
    api: ApiDialect,
    /// Environment variable holding the API key (`X-API-Key` / `Authorization: Bearer`).
    #[arg(long, default_value = "IH2_API_KEY")]
    api_key_env: String,
    /// Environment variable holding a node's `X-IH2-Cluster-Token`.
    #[arg(long, default_value = "IH2_CLUSTER_TOKEN")]
    cluster_token_env: String,
    /// Total episodes to execute (defaults to corpus length; cycles deterministically if larger).
    #[arg(long)]
    episodes_count: Option<usize>,
    /// Maximum concurrent in-flight episodes.
    #[arg(long, default_value_t = 16)]
    concurrency: usize,
    /// Launch pacing mode (`burst`, `ramp`, `rate`).
    #[arg(long, value_enum, default_value = "burst")]
    start_mode: StartMode,
    /// Total ramp duration in seconds (for `--start-mode ramp`).
    #[arg(long, default_value_t = 10.0)]
    ramp_secs: f64,
    /// Launch rate in episodes/sec (for `--start-mode rate`).
    #[arg(long, default_value_t = 10.0)]
    rate_per_sec: f64,
    /// Inter-step think-time replay mode (`fast`, `recorded`, `scaled`).
    #[arg(long, value_enum, default_value = "fast")]
    timing_mode: TimingMode,
    /// Multiplier for `--timing-mode scaled`.
    #[arg(long, default_value_t = 1.0)]
    time_scale: f64,
    /// Per-HTTP-request timeout in seconds.
    #[arg(long, default_value_t = 120)]
    request_timeout_secs: u64,
    /// Overall retry deadline in seconds when waiting on `503` / `x-ih-queue-ticket`.
    #[arg(long, default_value_t = 600)]
    admission_retry_timeout_secs: u64,
    /// Optional Prometheus `/metrics` URL to scrape during the run.
    #[arg(long)]
    metrics_url: Option<String>,
    /// Optional template/image override applied to every episode.
    #[arg(long)]
    template_override: Option<String>,
    /// Free-text description of host/cluster environment recorded in provenance.
    #[arg(long)]
    environment: Option<String>,
    /// Optional git commit SHA recorded in provenance.
    #[arg(long)]
    git_commit: Option<String>,
    /// Omit passing step details from `report.json` (failures are always kept).
    #[arg(long)]
    omit_step_details: bool,
    /// Exit 0 even if one or more episodes fail (default exits 1 on any failure).
    #[arg(long)]
    allow_failures: bool,
    /// Output JSON report path.
    #[arg(long)]
    out: PathBuf,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CompareFormat {
    Markdown,
    Json,
}

#[derive(Debug, Parser)]
struct CompareArgs {
    /// Baseline `report.json` path.
    baseline: PathBuf,
    /// Candidate `report.json` path.
    candidate: PathBuf,
    /// Optional label for baseline in output.
    #[arg(long)]
    baseline_label: Option<String>,
    /// Optional label for candidate in output.
    #[arg(long)]
    candidate_label: Option<String>,
    /// Output format (`markdown` or `json`).
    #[arg(long, value_enum, default_value = "markdown")]
    format: CompareFormat,
    /// Optional file path to write the rendered comparison (also printed to stdout).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Fail if candidate `create_to_ready` p50 regresses by more than this percentage.
    #[arg(long)]
    max_create_p50_regression_pct: Option<f64>,
    /// Fail if candidate `create_to_ready` p95 regresses by more than this percentage.
    #[arg(long)]
    max_create_p95_regression_pct: Option<f64>,
    /// Fail if candidate `command_rtt` p50 regresses by more than this percentage.
    #[arg(long)]
    max_cmd_p50_regression_pct: Option<f64>,
    /// Fail if candidate `command_rtt` p95 regresses by more than this percentage.
    #[arg(long)]
    max_cmd_p95_regression_pct: Option<f64>,
    /// Fail if candidate episode error rate exceeds this percentage.
    #[arg(long)]
    max_error_rate_pct: Option<f64>,
    /// Fail if candidate exit-code mismatch rate exceeds this percentage.
    #[arg(long)]
    max_exit_mismatch_rate_pct: Option<f64>,
}

fn read_opt_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Record { mode } => match mode {
            RecordMode::Proxy {
                listen,
                upstream,
                out,
            } => {
                let (tx, rx) = oneshot::channel();
                let (bound, recorder) = serve_proxy(listen, upstream.clone(), &out, rx).await?;
                eprintln!(
                    "ih2-replay recording proxy listening on http://{bound} -> {upstream} (writing {})",
                    out.display()
                );
                tokio::signal::ctrl_c().await?;
                let _ = tx.send(());
                tokio::time::sleep(Duration::from_millis(100)).await;
                let flushed = recorder.flush_remaining()?;
                eprintln!(
                    "recording stopped: {} total episodes written ({} flushed on exit)",
                    recorder.recorded_count(),
                    flushed
                );
            }
            RecordMode::FromSandbox {
                endpoint,
                sandbox_id,
                api,
                api_key_env,
                cluster_token_env,
                out,
            } => {
                let client = ReplayClient::new(ClientConfig {
                    endpoints: vec![endpoint],
                    api,
                    api_key: read_opt_env(&api_key_env),
                    cluster_token: read_opt_env(&cluster_token_env),
                    request_timeout: Duration::from_secs(60),
                    admission_retry_timeout: Duration::from_secs(30),
                    max_idle_per_host: 8,
                })?;
                let ep = client.export_from_sandbox(&sandbox_id).await?;
                append_episode_jsonl(&out, &ep)?;
                println!(
                    "exported episode {} ({} steps) to {}",
                    ep.episode_id,
                    ep.steps.len(),
                    out.display()
                );
            }
            RecordMode::Generate {
                episodes,
                steps_per_episode,
                seed,
                profile,
                template,
                cpus,
                memory_mb,
                api,
                out,
            } => {
                let corpus = generate_corpus(
                    episodes,
                    steps_per_episode,
                    seed,
                    profile,
                    &template,
                    cpus,
                    memory_mb,
                    api,
                );
                let sha = write_episodes_jsonl(&out, &corpus)?;
                println!(
                    "generated {} episodes ({} steps each, sha256={}) -> {}",
                    corpus.len(),
                    steps_per_episode,
                    sha,
                    out.display()
                );
            }
        },
        Commands::Replay(args) => {
            let (corpus, sha) = load_episodes(&args.episodes)?;
            let report = run_replay(
                &corpus,
                sha,
                ReplayConfig {
                    endpoints: args.endpoints,
                    api: args.api,
                    api_key: read_opt_env(&args.api_key_env),
                    cluster_token: read_opt_env(&args.cluster_token_env),
                    episodes_count: args.episodes_count,
                    concurrency: args.concurrency,
                    start_mode: args.start_mode,
                    ramp_secs: args.ramp_secs,
                    rate_per_sec: args.rate_per_sec,
                    timing_mode: args.timing_mode,
                    time_scale: args.time_scale,
                    request_timeout: Duration::from_secs(args.request_timeout_secs),
                    admission_retry_timeout: Duration::from_secs(args.admission_retry_timeout_secs),
                    metrics_url: args.metrics_url,
                    template_override: args.template_override,
                    environment: args.environment,
                    git_commit: args.git_commit,
                    omit_step_details: args.omit_step_details,
                },
            )
            .await?;

            if let Some(parent) = args.out.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&args.out, serde_json::to_string_pretty(&report)?)
                .with_context(|| format!("writing {}", args.out.display()))?;

            eprintln!(
                "replay complete: {}/{} episodes succeeded ({:.2}s, {:.2} ep/s, {:.2} cmd/s)",
                report.counts.episodes_succeeded,
                report.counts.episodes_attempted,
                report.provenance.elapsed_seconds,
                report.counts.episodes_per_second,
                report.counts.commands_per_second
            );
            if let Some(c) = &report.latencies.create_to_ready {
                eprintln!(
                    "  create_to_ready: p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms (n={})",
                    c.p50_ms, c.p95_ms, c.p99_ms, c.max_ms, c.n
                );
            }
            if let Some(c) = &report.latencies.command_rtt {
                eprintln!(
                    "  command_rtt:     p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms (n={})",
                    c.p50_ms, c.p95_ms, c.p99_ms, c.max_ms, c.n
                );
            }
            if report.admission.total_ticket_retries > 0 || report.admission.queue_full_503s > 0 {
                eprintln!(
                    "  admission:       tickets_issued={} ticket_retries={} queue_full_503s={}",
                    report.admission.tickets_issued,
                    report.admission.total_ticket_retries,
                    report.admission.queue_full_503s
                );
            }
            if !args.allow_failures && report.counts.episodes_failed > 0 {
                bail!(
                    "{} of {} episodes failed (see {})",
                    report.counts.episodes_failed,
                    report.counts.episodes_attempted,
                    args.out.display()
                );
            }
        }
        Commands::Compare(args) => {
            let base_raw = std::fs::read_to_string(&args.baseline)
                .with_context(|| format!("reading {}", args.baseline.display()))?;
            let cand_raw = std::fs::read_to_string(&args.candidate)
                .with_context(|| format!("reading {}", args.candidate.display()))?;
            let baseline: ReplayReport = serde_json::from_str(&base_raw)
                .with_context(|| format!("parsing {}", args.baseline.display()))?;
            let candidate: ReplayReport = serde_json::from_str(&cand_raw)
                .with_context(|| format!("parsing {}", args.candidate.display()))?;
            let base_label = args.baseline_label.unwrap_or_else(|| {
                args.baseline
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("baseline")
                    .to_string()
            });
            let cand_label = args.candidate_label.unwrap_or_else(|| {
                args.candidate
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("candidate")
                    .to_string()
            });
            let cmp = compare_reports(
                &base_label,
                &baseline,
                &cand_label,
                &candidate,
                &CompareGates {
                    max_create_p50_regression_pct: args.max_create_p50_regression_pct,
                    max_create_p95_regression_pct: args.max_create_p95_regression_pct,
                    max_cmd_p50_regression_pct: args.max_cmd_p50_regression_pct,
                    max_cmd_p95_regression_pct: args.max_cmd_p95_regression_pct,
                    max_error_rate_pct: args.max_error_rate_pct,
                    max_exit_mismatch_rate_pct: args.max_exit_mismatch_rate_pct,
                },
            );
            let rendered = match args.format {
                CompareFormat::Markdown => render_markdown(&cmp, &baseline, &candidate),
                CompareFormat::Json => serde_json::to_string_pretty(&cmp)?,
            };
            println!("{rendered}");
            if let Some(out_path) = &args.out {
                if let Some(parent) = out_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                std::fs::write(out_path, &rendered)?;
            }
            if !cmp.passed {
                bail!(
                    "comparison gates failed ({} violation(s))",
                    cmp.gate_failures.len()
                );
            }
        }
    }
    Ok(())
}
