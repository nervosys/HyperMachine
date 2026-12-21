//! High-concurrency episode replay engine (no LLM), admission queue tracking,
//! Prometheus `/metrics` scraper, and honest failure accounting.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::ValueEnum;
use tokio::sync::{watch, Barrier, Semaphore};

use crate::client::{ClientConfig, ReplayClient};
use crate::schema::{sanitize_endpoint, ApiDialect, Episode, StepKind};
use crate::stats::{
    round3, AdmissionStats, CountsAndThroughput, EpisodeOutcome, LatencyReport, LatencySummary,
    MetricsSummary, Provenance, ReplayReport, StepOutcome, REPORT_SCHEMA_VERSION,
};

/// How episode launches are paced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StartMode {
    /// Launch all episodes up to `--concurrency` simultaneously behind a barrier.
    Burst,
    /// Spread episode launches linearly over `--ramp-secs`.
    Ramp,
    /// Pace launches at `--rate-per-sec` episodes per second.
    Rate,
}

impl StartMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Burst => "burst",
            Self::Ramp => "ramp",
            Self::Rate => "rate",
        }
    }
}

/// How inter-step think times from recorded episodes are replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TimingMode {
    /// Ignore recorded `delay_ms` and execute steps back-to-back.
    Fast,
    /// Sleep for each step's exact `delay_ms`.
    Recorded,
    /// Sleep for `delay_ms * time_scale`.
    Scaled,
}

impl TimingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Recorded => "recorded",
            Self::Scaled => "scaled",
        }
    }
}

/// Configuration for [`run_replay`].
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    pub endpoints: Vec<String>,
    pub api: ApiDialect,
    pub api_key: Option<String>,
    pub cluster_token: Option<String>,
    pub episodes_count: Option<usize>,
    pub concurrency: usize,
    pub start_mode: StartMode,
    pub ramp_secs: f64,
    pub rate_per_sec: f64,
    pub timing_mode: TimingMode,
    pub time_scale: f64,
    pub request_timeout: Duration,
    pub admission_retry_timeout: Duration,
    pub metrics_url: Option<String>,
    pub template_override: Option<String>,
    pub environment: Option<String>,
    pub git_commit: Option<String>,
    pub omit_step_details: bool,
}

/// Execute `corpus` against the configured endpoint(s) and return a structured [`ReplayReport`].
pub async fn run_replay(
    corpus: &[Episode],
    corpus_sha256: String,
    cfg: ReplayConfig,
) -> Result<ReplayReport> {
    let requested = cfg.episodes_count.unwrap_or(corpus.len()).max(1);
    let concurrency = cfg.concurrency.max(1).min(requested);

    let client = Arc::new(ReplayClient::new(ClientConfig {
        endpoints: cfg.endpoints.clone(),
        api: cfg.api,
        api_key: cfg.api_key.clone(),
        cluster_token: cfg.cluster_token.clone(),
        request_timeout: cfg.request_timeout,
        admission_retry_timeout: cfg.admission_retry_timeout,
        max_idle_per_host: concurrency.saturating_add(32),
    })?);

    let (stop_tx, stop_rx) = watch::channel(false);
    let metrics_handle = cfg
        .metrics_url
        .clone()
        .map(|url| tokio::spawn(scrape_metrics_loop(url, stop_rx)));

    let started_at = chrono::Utc::now();
    let run_start = Instant::now();

    let sem = Arc::new(Semaphore::new(concurrency));
    let burst_barrier = if cfg.start_mode == StartMode::Burst && concurrency > 1 {
        Some(Arc::new(Barrier::new(concurrency)))
    } else {
        None
    };

    let mut handles = Vec::with_capacity(requested);
    for run_idx in 0..requested {
        let ep = corpus[run_idx % corpus.len()].clone();
        let client = client.clone();
        let sem = sem.clone();
        let barrier = if run_idx < concurrency {
            burst_barrier.clone()
        } else {
            None
        };
        let template_override = cfg.template_override.clone();
        let timing_mode = cfg.timing_mode;
        let time_scale = cfg.time_scale;
        let omit_step_details = cfg.omit_step_details;
        let start_delay = match cfg.start_mode {
            StartMode::Burst => Duration::ZERO,
            StartMode::Ramp => {
                if requested > 1 && cfg.ramp_secs > 0.0 {
                    Duration::from_secs_f64(
                        cfg.ramp_secs * (run_idx as f64) / ((requested - 1) as f64),
                    )
                } else {
                    Duration::ZERO
                }
            }
            StartMode::Rate => {
                if cfg.rate_per_sec > 0.0 {
                    Duration::from_secs_f64((run_idx as f64) / cfg.rate_per_sec)
                } else {
                    Duration::ZERO
                }
            }
        };

        handles.push(tokio::spawn(async move {
            if !start_delay.is_zero() {
                tokio::time::sleep(start_delay).await;
            }
            let _permit = sem.acquire_owned().await.expect("semaphore closed");
            if let Some(b) = barrier {
                b.wait().await;
            }
            run_one_episode(
                run_idx,
                ep,
                &client,
                template_override.as_deref(),
                timing_mode,
                time_scale,
                omit_step_details,
            )
            .await
        }));
    }

    let mut results = Vec::with_capacity(requested);
    for h in handles {
        results.push(h.await?);
    }
    results.sort_by_key(|r| r.outcome.run_index);

    let elapsed = run_start.elapsed().as_secs_f64().max(0.000_001);
    let finished_at = chrono::Utc::now();

    let _ = stop_tx.send(true);
    let metrics_summary = match metrics_handle {
        Some(h) => h.await.ok(),
        None => None,
    };

    Ok(aggregate_report(
        results,
        corpus.len(),
        corpus_sha256,
        requested,
        concurrency,
        &cfg,
        started_at,
        finished_at,
        elapsed,
        metrics_summary,
    ))
}

struct EpisodeRunData {
    outcome: EpisodeOutcome,
    tickets_issued: u64,
    command_rtts: Vec<f64>,
    file_op_rtts: Vec<f64>,
    file_ops_attempted: usize,
    file_ops_succeeded: usize,
    step_errors: Vec<(String, String)>,
}

async fn run_one_episode(
    run_index: usize,
    ep: Episode,
    client: &ReplayClient,
    template_override: Option<&str>,
    timing_mode: TimingMode,
    time_scale: f64,
    omit_step_details: bool,
) -> EpisodeRunData {
    let ep_start = Instant::now();
    let mut command_rtts = Vec::new();
    let mut file_op_rtts = Vec::new();
    let mut step_outcomes = Vec::new();
    let mut step_errors = Vec::new();
    let mut commands_attempted = 0usize;
    let mut commands_succeeded = 0usize;
    let mut file_ops_attempted = 0usize;
    let mut file_ops_succeeded = 0usize;
    let mut exit_code_matches = 0usize;
    let mut exit_code_mismatches = 0usize;

    let created = match client.create_sandbox(&ep.sandbox, template_override).await {
        Ok(c) => c,
        Err(err) => {
            let dur = round3(ep_start.elapsed().as_secs_f64() * 1000.0);
            step_errors.push((err.phase.to_string(), err.status_label.clone()));
            return EpisodeRunData {
                outcome: EpisodeOutcome {
                    run_index,
                    episode_id: ep.episode_id,
                    sandbox_id: None,
                    ok: false,
                    failed_phase: Some(err.phase.to_string()),
                    error_status: Some(err.status_label),
                    error: Some(err.message),
                    create_to_ready_ms: None,
                    create_http_ms: None,
                    admission_wait_ms: if err.ticket_retries > 0 || err.queue_full_503s > 0 {
                        dur
                    } else {
                        0.0
                    },
                    ticket_retries: err.ticket_retries,
                    queue_full_503s: err.queue_full_503s,
                    delete_ms: None,
                    cleanup_ok: true,
                    episode_duration_ms: dur,
                    commands_attempted: 0,
                    commands_succeeded: 0,
                    exit_code_matches: 0,
                    exit_code_mismatches: 0,
                    steps: Vec::new(),
                },
                tickets_issued: err.tickets_issued,
                command_rtts,
                file_op_rtts,
                file_ops_attempted: 0,
                file_ops_succeeded: 0,
                step_errors,
            };
        }
    };

    let mut session_map = BTreeMap::new();
    let mut failed_phase: Option<String> = None;
    let mut error_status: Option<String> = None;
    let mut error_msg: Option<String> = None;

    for step in &ep.steps {
        let delay = match timing_mode {
            TimingMode::Fast => Duration::ZERO,
            TimingMode::Recorded => Duration::from_millis(step.delay_ms),
            TimingMode::Scaled => {
                Duration::from_secs_f64((step.delay_ms as f64 / 1000.0) * time_scale.max(0.0))
            }
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }

        let is_exec = matches!(step.kind, StepKind::Exec { .. });
        let is_file = matches!(
            step.kind,
            StepKind::FileUpload { .. } | StepKind::FileDownload { .. }
        );
        if is_exec {
            commands_attempted += 1;
        }
        if is_file {
            file_ops_attempted += 1;
        }

        match client
            .run_step(
                created.endpoint_index,
                &created.sandbox_id,
                &step.kind,
                &mut session_map,
            )
            .await
        {
            Ok(res) => {
                if is_exec {
                    commands_succeeded += 1;
                    command_rtts.push(res.duration_ms);
                }
                if is_file {
                    file_ops_succeeded += 1;
                    file_op_rtts.push(res.duration_ms);
                }
                let matched = match (step.recorded_exit_code, res.exit_code) {
                    (Some(expected), Some(got)) => {
                        let m = expected == got;
                        if m {
                            exit_code_matches += 1;
                        } else {
                            exit_code_mismatches += 1;
                        }
                        Some(m)
                    }
                    _ => None,
                };
                if !omit_step_details {
                    step_outcomes.push(StepOutcome {
                        seq: step.seq,
                        phase: step.kind.phase_name().to_string(),
                        ok: true,
                        duration_ms: round3(res.duration_ms),
                        exit_code: res.exit_code,
                        recorded_exit_code: step.recorded_exit_code,
                        exit_code_matched: matched,
                        http_status: res.http_status,
                        error: None,
                    });
                }
            }
            Err(err) => {
                step_errors.push((err.phase.to_string(), err.status_label.clone()));
                failed_phase = Some(err.phase.to_string());
                error_status = Some(err.status_label.clone());
                error_msg = Some(err.message.clone());
                step_outcomes.push(StepOutcome {
                    seq: step.seq,
                    phase: err.phase.to_string(),
                    ok: false,
                    duration_ms: 0.0,
                    exit_code: None,
                    recorded_exit_code: step.recorded_exit_code,
                    exit_code_matched: None,
                    http_status: err.http_status,
                    error: Some(err.message),
                });
                break;
            }
        }
    }

    // Always clean up the sandbox even when a step failed.
    let (delete_ms, cleanup_ok) = match client
        .delete_sandbox(created.endpoint_index, &created.sandbox_id)
        .await
    {
        Ok(ms) => (Some(round3(ms)), true),
        Err(err) => {
            step_errors.push(("cleanup".to_string(), err.status_label.clone()));
            if failed_phase.is_none() {
                failed_phase = Some("delete".to_string());
                error_status = Some(err.status_label);
                error_msg = Some(err.message);
            }
            (None, false)
        }
    };

    let ok = failed_phase.is_none() && cleanup_ok;
    let ep_dur = round3(ep_start.elapsed().as_secs_f64() * 1000.0);

    EpisodeRunData {
        outcome: EpisodeOutcome {
            run_index,
            episode_id: ep.episode_id,
            sandbox_id: Some(created.sandbox_id),
            ok,
            failed_phase,
            error_status,
            error: error_msg,
            create_to_ready_ms: Some(round3(created.create_to_ready_ms)),
            create_http_ms: Some(round3(created.create_http_ms)),
            admission_wait_ms: round3(created.admission_wait_ms),
            ticket_retries: created.ticket_retries,
            queue_full_503s: created.queue_full_503s,
            delete_ms,
            cleanup_ok,
            episode_duration_ms: ep_dur,
            commands_attempted,
            commands_succeeded,
            exit_code_matches,
            exit_code_mismatches,
            steps: step_outcomes,
        },
        tickets_issued: created.tickets_issued,
        command_rtts,
        file_op_rtts,
        file_ops_attempted,
        file_ops_succeeded,
        step_errors,
    }
}

#[allow(clippy::too_many_arguments)]
fn aggregate_report(
    runs: Vec<EpisodeRunData>,
    corpus_len: usize,
    corpus_sha256: String,
    requested: usize,
    concurrency: usize,
    cfg: &ReplayConfig,
    started_at: chrono::DateTime<chrono::Utc>,
    finished_at: chrono::DateTime<chrono::Utc>,
    elapsed_seconds: f64,
    metrics: Option<MetricsSummary>,
) -> ReplayReport {
    let mut create_to_ready = Vec::new();
    let mut create_http = Vec::new();
    let mut admission_wait_all = Vec::new();
    let mut admission_wait_queued = Vec::new();
    let mut command_rtt = Vec::new();
    let mut file_op = Vec::new();
    let mut delete_lat = Vec::new();
    let mut ep_durations = Vec::new();

    let mut counts = CountsAndThroughput {
        episodes_attempted: runs.len(),
        ..Default::default()
    };
    let mut admission = AdmissionStats {
        metrics,
        ..Default::default()
    };
    let mut errors_by_phase: BTreeMap<String, usize> = BTreeMap::new();
    let mut errors_by_status: BTreeMap<String, usize> = BTreeMap::new();
    let mut episodes = Vec::with_capacity(runs.len());

    for r in runs {
        if r.outcome.ok {
            counts.episodes_succeeded += 1;
            ep_durations.push(r.outcome.episode_duration_ms);
        } else {
            counts.episodes_failed += 1;
        }
        if !r.outcome.cleanup_ok {
            counts.cleanup_errors += 1;
        }
        if let Some(ms) = r.outcome.create_to_ready_ms {
            create_to_ready.push(ms);
        }
        if let Some(ms) = r.outcome.create_http_ms {
            create_http.push(ms);
            admission_wait_all.push(r.outcome.admission_wait_ms);
            if r.outcome.ticket_retries > 0 || r.outcome.queue_full_503s > 0 {
                admission_wait_queued.push(r.outcome.admission_wait_ms);
            }
        }
        if let Some(ms) = r.outcome.delete_ms {
            delete_lat.push(ms);
        }

        counts.commands_attempted += r.outcome.commands_attempted;
        counts.commands_succeeded += r.outcome.commands_succeeded;
        counts.commands_failed += r
            .outcome
            .commands_attempted
            .saturating_sub(r.outcome.commands_succeeded);
        counts.file_ops_attempted += r.file_ops_attempted;
        counts.file_ops_succeeded += r.file_ops_succeeded;
        counts.file_ops_failed += r.file_ops_attempted.saturating_sub(r.file_ops_succeeded);
        counts.exit_code_matches += r.outcome.exit_code_matches;
        counts.exit_code_mismatches += r.outcome.exit_code_mismatches;

        admission.total_ticket_retries += r.outcome.ticket_retries;
        admission.max_retries_per_episode = admission
            .max_retries_per_episode
            .max(r.outcome.ticket_retries);
        admission.tickets_issued += r.tickets_issued;
        admission.queue_full_503s += r.outcome.queue_full_503s;

        command_rtt.extend(r.command_rtts);
        file_op.extend(r.file_op_rtts);
        for (phase, status) in r.step_errors {
            *errors_by_phase.entry(phase).or_insert(0) += 1;
            *errors_by_status.entry(status).or_insert(0) += 1;
        }
        episodes.push(r.outcome);
    }

    counts.creates_per_second = round3(create_to_ready.len() as f64 / elapsed_seconds);
    counts.commands_per_second = round3(counts.commands_succeeded as f64 / elapsed_seconds);
    counts.episodes_per_second = round3(counts.episodes_succeeded as f64 / elapsed_seconds);

    let provenance = Provenance {
        schema_version: REPORT_SCHEMA_VERSION,
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        git_commit: cfg.git_commit.clone(),
        episodes_sha256: corpus_sha256,
        episodes_in_corpus: corpus_len,
        episodes_requested: requested,
        concurrency,
        start_mode: cfg.start_mode.as_str().to_string(),
        timing_mode: cfg.timing_mode.as_str().to_string(),
        time_scale: cfg.time_scale,
        api: cfg.api,
        endpoints: cfg.endpoints.iter().map(|e| sanitize_endpoint(e)).collect(),
        template_override: cfg.template_override.clone(),
        environment: cfg.environment.clone(),
        client_os: std::env::consts::OS.to_string(),
        client_arch: std::env::consts::ARCH.to_string(),
        client_debug_assertions: cfg!(debug_assertions),
        started_at: started_at.to_rfc3339(),
        finished_at: finished_at.to_rfc3339(),
        elapsed_seconds: round3(elapsed_seconds),
    };

    ReplayReport {
        provenance,
        counts,
        latencies: LatencyReport {
            create_to_ready: LatencySummary::from_samples(&create_to_ready),
            create_http: LatencySummary::from_samples(&create_http),
            admission_wait_all: LatencySummary::from_samples(&admission_wait_all),
            admission_wait_queued: LatencySummary::from_samples(&admission_wait_queued),
            command_rtt: LatencySummary::from_samples(&command_rtt),
            file_op: LatencySummary::from_samples(&file_op),
            delete: LatencySummary::from_samples(&delete_lat),
            episode_duration: LatencySummary::from_samples(&ep_durations),
        },
        admission,
        errors_by_phase,
        errors_by_status,
        episodes,
    }
}

async fn scrape_metrics_loop(url: String, mut stop_rx: watch::Receiver<bool>) -> MetricsSummary {
    let client = hv2_tls::http_client_builder()
        .timeout(Duration::from_secs(3))
        .build()
        .ok();
    let mut summary = MetricsSummary::default();
    let mut first_expired: Option<f64> = None;
    let mut last_expired: Option<f64> = None;

    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        if let Some(c) = &client {
            scrape_once(c, &url, &mut summary, &mut first_expired, &mut last_expired).await;
        }
        if *stop_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop_rx.changed() => {
                // Take one final reading after replay completion so final_reserved_cores is fresh.
                if let Some(c) = &client {
                    scrape_once(c, &url, &mut summary, &mut first_expired, &mut last_expired).await;
                }
                break;
            }
        }
    }

    if let (Some(a), Some(b)) = (first_expired, last_expired) {
        summary.expired_total_delta = (b - a).max(0.0);
    }
    summary
}

async fn scrape_once(
    client: &reqwest::Client,
    url: &str,
    summary: &mut MetricsSummary,
    first_expired: &mut Option<f64>,
    last_expired: &mut Option<f64>,
) {
    match client.get(url).send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(body) = resp.text().await {
                summary.samples += 1;
                let mut expired_sum = 0.0f64;
                let mut saw_expired = false;
                for line in body.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let mut parts = line.split_whitespace();
                    let Some(metric) = parts.next() else {
                        continue;
                    };
                    let Some(val) = parts.next().and_then(|s| s.parse::<f64>().ok()) else {
                        continue;
                    };
                    let name = metric.split('{').next().unwrap_or(metric);
                    match name {
                        "hv2_control_admission_waiting" => {
                            summary.peak_waiting = summary.peak_waiting.max(val);
                        }
                        "hv2_control_admission_tickets" => {
                            summary.peak_tickets = summary.peak_tickets.max(val);
                        }
                        "hv2_control_admission_oldest_seconds" => {
                            summary.peak_oldest_seconds = summary.peak_oldest_seconds.max(val);
                        }
                        "hv2_control_admission_reserved_cores" => {
                            summary.peak_reserved_cores = summary.peak_reserved_cores.max(val);
                            summary.final_reserved_cores = val;
                        }
                        "hv2_control_admission_expired_total" => {
                            saw_expired = true;
                            expired_sum += val;
                        }
                        "hv2_cluster_nodes" => {
                            summary.peak_cluster_nodes = summary.peak_cluster_nodes.max(val);
                        }
                        "hv2_cluster_capacity" => {
                            summary.peak_cluster_capacity = summary.peak_cluster_capacity.max(val);
                        }
                        "hv2_cluster_sandboxes" => {
                            summary.peak_cluster_sandboxes =
                                summary.peak_cluster_sandboxes.max(val);
                        }
                        _ => {}
                    }
                }
                if saw_expired {
                    if first_expired.is_none() {
                        *first_expired = Some(expired_sum);
                    }
                    *last_expired = Some(expired_sum);
                }
            }
        }
        _ => {
            summary.scrape_errors += 1;
        }
    }
}
