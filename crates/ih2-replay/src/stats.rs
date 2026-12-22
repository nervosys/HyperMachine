//! Exact percentile statistics and structured replay report schemas.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::schema::ApiDialect;

/// Report schema version for `ih2-replay replay` outputs.
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// Exact latency summary over successful samples (milliseconds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencySummary {
    pub n: usize,
    pub min_ms: f64,
    pub mean_ms: f64,
    pub p50_ms: f64,
    pub p90_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl LatencySummary {
    /// Compute exact summary statistics from an unsorted sample slice.
    /// Returns `None` if `samples` is empty.
    pub fn from_samples(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<f64> = samples
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .collect();
        if sorted.is_empty() {
            return None;
        }
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        let sum: f64 = sorted.iter().sum();
        Some(Self {
            n,
            min_ms: round3(sorted[0]),
            mean_ms: round3(sum / (n as f64)),
            p50_ms: round3(percentile(&sorted, 50.0)),
            p90_ms: round3(percentile(&sorted, 90.0)),
            p95_ms: round3(percentile(&sorted, 95.0)),
            p99_ms: round3(percentile(&sorted, 99.0)),
            max_ms: round3(sorted[n - 1]),
        })
    }
}

/// Linear-interpolated percentile (matching NumPy / standard benchmark scripts)
/// on an already-sorted non-empty slice.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (p.clamp(0.0, 100.0) / 100.0) * ((sorted.len() - 1) as f64);
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = rank - (lo as f64);
        sorted[lo] + frac * (sorted[hi] - sorted[lo])
    }
}

pub(crate) fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Provenance recorded in every replay report so runs can be audited and compared honestly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    pub schema_version: u32,
    pub tool_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    pub episodes_sha256: String,
    pub episodes_in_corpus: usize,
    pub episodes_requested: usize,
    pub concurrency: usize,
    pub start_mode: String,
    pub timing_mode: String,
    pub time_scale: f64,
    pub api: ApiDialect,
    pub endpoints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    pub client_os: String,
    pub client_arch: String,
    pub client_debug_assertions: bool,
    pub started_at: String,
    pub finished_at: String,
    pub elapsed_seconds: f64,
}

/// Admission queue behavior observed by the replay client and optional `/metrics` scraper.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AdmissionStats {
    pub total_ticket_retries: u64,
    pub max_retries_per_episode: u64,
    pub tickets_issued: u64,
    pub queue_full_503s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<MetricsSummary>,
}

/// Summary of Prometheus `/metrics` samples scraped from `ih2-control-plane` during replay.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsSummary {
    pub samples: usize,
    pub scrape_errors: usize,
    pub peak_waiting: f64,
    pub peak_tickets: f64,
    pub peak_oldest_seconds: f64,
    pub peak_reserved_cores: f64,
    pub final_reserved_cores: f64,
    pub expired_total_delta: f64,
    pub peak_cluster_nodes: f64,
    pub peak_cluster_capacity: f64,
    pub peak_cluster_sandboxes: f64,
}

/// Throughput and fidelity counters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CountsAndThroughput {
    pub episodes_attempted: usize,
    pub episodes_succeeded: usize,
    pub episodes_failed: usize,
    pub commands_attempted: usize,
    pub commands_succeeded: usize,
    pub commands_failed: usize,
    pub file_ops_attempted: usize,
    pub file_ops_succeeded: usize,
    pub file_ops_failed: usize,
    pub exit_code_matches: usize,
    pub exit_code_mismatches: usize,
    pub cleanup_errors: usize,
    pub creates_per_second: f64,
    pub commands_per_second: f64,
    pub episodes_per_second: f64,
}

/// Aggregated latency sections.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencyReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_to_ready: Option<LatencySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_http: Option<LatencySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_wait_all: Option<LatencySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_wait_queued: Option<LatencySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_rtt: Option<LatencySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_op: Option<LatencySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete: Option<LatencySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_duration: Option<LatencySummary>,
}

/// Per-step result inside an episode (omitted on `--omit-step-details` for passing steps).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepOutcome {
    pub seq: u32,
    pub phase: String,
    pub ok: bool,
    pub duration_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code_matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Outcome for one replayed episode (always retained for honest failure accounting).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeOutcome {
    pub run_index: usize,
    pub episode_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_to_ready_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_http_ms: Option<f64>,
    pub admission_wait_ms: f64,
    pub ticket_retries: u64,
    pub queue_full_503s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_ms: Option<f64>,
    pub cleanup_ok: bool,
    pub episode_duration_ms: f64,
    pub commands_attempted: usize,
    pub commands_succeeded: usize,
    pub exit_code_matches: usize,
    pub exit_code_mismatches: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<StepOutcome>,
}

/// Complete machine-readable replay report written by `ih2-replay replay`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayReport {
    pub provenance: Provenance,
    pub counts: CountsAndThroughput,
    pub latencies: LatencyReport,
    pub admission: AdmissionStats,
    pub errors_by_phase: BTreeMap<String, usize>,
    pub errors_by_status: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub episodes: Vec<EpisodeOutcome>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_exact_percentiles() {
        let s = LatencySummary::from_samples(&[10.0, 20.0, 30.0, 40.0, 50.0]).unwrap();
        assert_eq!(s.n, 5);
        assert_eq!(s.min_ms, 10.0);
        assert_eq!(s.mean_ms, 30.0);
        assert_eq!(s.p50_ms, 30.0);
        assert_eq!(s.max_ms, 50.0);
        assert!(LatencySummary::from_samples(&[]).is_none());
    }
}
