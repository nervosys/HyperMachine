//! Cross-run replay comparison (Markdown/JSON tables + CI regression gates).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::stats::{round3, LatencySummary, ReplayReport};

/// Regression thresholds evaluated by [`compare_reports`].
#[derive(Debug, Clone, Default)]
pub struct CompareGates {
    pub max_create_p50_regression_pct: Option<f64>,
    pub max_create_p95_regression_pct: Option<f64>,
    pub max_cmd_p50_regression_pct: Option<f64>,
    pub max_cmd_p95_regression_pct: Option<f64>,
    pub max_error_rate_pct: Option<f64>,
    pub max_exit_mismatch_rate_pct: Option<f64>,
}

/// Numeric delta between baseline and candidate for one metric.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricDelta {
    pub metric: String,
    pub unit: String,
    pub baseline: Option<f64>,
    pub candidate: Option<f64>,
    pub delta_abs: Option<f64>,
    pub delta_pct: Option<f64>,
}

/// Result of comparing two [`ReplayReport`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonResult {
    pub baseline_label: String,
    pub candidate_label: String,
    pub provenance_warnings: Vec<String>,
    pub deltas: Vec<MetricDelta>,
    pub gate_failures: Vec<String>,
    pub passed: bool,
}

/// Compare `baseline` against `candidate` and evaluate optional regression gates.
pub fn compare_reports(
    baseline_label: &str,
    baseline: &ReplayReport,
    candidate_label: &str,
    candidate: &ReplayReport,
    gates: &CompareGates,
) -> ComparisonResult {
    let mut warnings = Vec::new();
    if baseline.provenance.episodes_sha256 != candidate.provenance.episodes_sha256 {
        warnings.push(format!(
            "episodes_sha256 differs: baseline={} vs candidate={}",
            &baseline.provenance.episodes_sha256
                [..12.min(baseline.provenance.episodes_sha256.len())],
            &candidate.provenance.episodes_sha256
                [..12.min(candidate.provenance.episodes_sha256.len())]
        ));
    }
    if baseline.provenance.api != candidate.provenance.api {
        warnings.push(format!(
            "API dialect differs: baseline={} vs candidate={}",
            baseline.provenance.api.as_str(),
            candidate.provenance.api.as_str()
        ));
    }
    if baseline.provenance.concurrency != candidate.provenance.concurrency {
        warnings.push(format!(
            "concurrency differs: baseline={} vs candidate={}",
            baseline.provenance.concurrency, candidate.provenance.concurrency
        ));
    }
    if baseline.provenance.environment != candidate.provenance.environment {
        warnings.push(format!(
            "environment differs: baseline={:?} vs candidate={:?}",
            baseline.provenance.environment, candidate.provenance.environment
        ));
    }
    if baseline.provenance.client_debug_assertions != candidate.provenance.client_debug_assertions {
        warnings.push(format!(
            "client_debug_assertions differs: baseline={} vs candidate={}",
            baseline.provenance.client_debug_assertions,
            candidate.provenance.client_debug_assertions
        ));
    }

    let base_err_pct = error_rate_pct(baseline);
    let cand_err_pct = error_rate_pct(candidate);
    let base_mismatch_pct = exit_mismatch_rate_pct(baseline);
    let cand_mismatch_pct = exit_mismatch_rate_pct(candidate);

    let deltas = vec![
        delta_opt(
            "create_to_ready_p50",
            "ms",
            baseline
                .latencies
                .create_to_ready
                .as_ref()
                .map(|s| s.p50_ms),
            candidate
                .latencies
                .create_to_ready
                .as_ref()
                .map(|s| s.p50_ms),
        ),
        delta_opt(
            "create_to_ready_p95",
            "ms",
            baseline
                .latencies
                .create_to_ready
                .as_ref()
                .map(|s| s.p95_ms),
            candidate
                .latencies
                .create_to_ready
                .as_ref()
                .map(|s| s.p95_ms),
        ),
        delta_opt(
            "create_to_ready_p99",
            "ms",
            baseline
                .latencies
                .create_to_ready
                .as_ref()
                .map(|s| s.p99_ms),
            candidate
                .latencies
                .create_to_ready
                .as_ref()
                .map(|s| s.p99_ms),
        ),
        delta_opt(
            "create_http_p50",
            "ms",
            baseline.latencies.create_http.as_ref().map(|s| s.p50_ms),
            candidate.latencies.create_http.as_ref().map(|s| s.p50_ms),
        ),
        delta_opt(
            "command_rtt_p50",
            "ms",
            baseline.latencies.command_rtt.as_ref().map(|s| s.p50_ms),
            candidate.latencies.command_rtt.as_ref().map(|s| s.p50_ms),
        ),
        delta_opt(
            "command_rtt_p95",
            "ms",
            baseline.latencies.command_rtt.as_ref().map(|s| s.p95_ms),
            candidate.latencies.command_rtt.as_ref().map(|s| s.p95_ms),
        ),
        delta_opt(
            "command_rtt_p99",
            "ms",
            baseline.latencies.command_rtt.as_ref().map(|s| s.p99_ms),
            candidate.latencies.command_rtt.as_ref().map(|s| s.p99_ms),
        ),
        delta_opt(
            "admission_wait_p50",
            "ms",
            baseline
                .latencies
                .admission_wait_all
                .as_ref()
                .map(|s| s.p50_ms),
            candidate
                .latencies
                .admission_wait_all
                .as_ref()
                .map(|s| s.p50_ms),
        ),
        delta_opt(
            "episodes_per_second",
            "ep/s",
            Some(baseline.counts.episodes_per_second),
            Some(candidate.counts.episodes_per_second),
        ),
        delta_opt(
            "commands_per_second",
            "cmd/s",
            Some(baseline.counts.commands_per_second),
            Some(candidate.counts.commands_per_second),
        ),
        delta_opt(
            "episode_error_rate",
            "%",
            Some(base_err_pct),
            Some(cand_err_pct),
        ),
        delta_opt(
            "exit_code_mismatch_rate",
            "%",
            Some(base_mismatch_pct),
            Some(cand_mismatch_pct),
        ),
    ];

    let mut gate_failures = Vec::new();
    check_latency_gate(
        "create_to_ready p50",
        baseline.latencies.create_to_ready.as_ref(),
        candidate.latencies.create_to_ready.as_ref(),
        |s| s.p50_ms,
        gates.max_create_p50_regression_pct,
        &mut gate_failures,
    );
    check_latency_gate(
        "create_to_ready p95",
        baseline.latencies.create_to_ready.as_ref(),
        candidate.latencies.create_to_ready.as_ref(),
        |s| s.p95_ms,
        gates.max_create_p95_regression_pct,
        &mut gate_failures,
    );
    check_latency_gate(
        "command_rtt p50",
        baseline.latencies.command_rtt.as_ref(),
        candidate.latencies.command_rtt.as_ref(),
        |s| s.p50_ms,
        gates.max_cmd_p50_regression_pct,
        &mut gate_failures,
    );
    check_latency_gate(
        "command_rtt p95",
        baseline.latencies.command_rtt.as_ref(),
        candidate.latencies.command_rtt.as_ref(),
        |s| s.p95_ms,
        gates.max_cmd_p95_regression_pct,
        &mut gate_failures,
    );
    if let Some(max_err) = gates.max_error_rate_pct {
        if cand_err_pct > max_err {
            gate_failures.push(format!(
                "candidate episode error rate {cand_err_pct:.2}% exceeds max {max_err:.2}%"
            ));
        }
    }
    if let Some(max_mm) = gates.max_exit_mismatch_rate_pct {
        if cand_mismatch_pct > max_mm {
            gate_failures.push(format!(
                "candidate exit-code mismatch rate {cand_mismatch_pct:.2}% exceeds max {max_mm:.2}%"
            ));
        }
    }

    let passed = gate_failures.is_empty();
    ComparisonResult {
        baseline_label: baseline_label.to_string(),
        candidate_label: candidate_label.to_string(),
        provenance_warnings: warnings,
        deltas,
        gate_failures,
        passed,
    }
}

/// Render a [`ComparisonResult`] as a GitHub-flavored Markdown report.
pub fn render_markdown(
    cmp: &ComparisonResult,
    baseline: &ReplayReport,
    candidate: &ReplayReport,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## Replay Comparison: `{}` vs `{}`\n",
        cmp.baseline_label, cmp.candidate_label
    );
    let _ = writeln!(
        out,
        "- **Baseline:** `{}` ({}/{} episodes ok, concurrency {}, api `{}`, elapsed {:.2}s)",
        cmp.baseline_label,
        baseline.counts.episodes_succeeded,
        baseline.counts.episodes_attempted,
        baseline.provenance.concurrency,
        baseline.provenance.api.as_str(),
        baseline.provenance.elapsed_seconds
    );
    let _ = writeln!(
        out,
        "- **Candidate:** `{}` ({}/{} episodes ok, concurrency {}, api `{}`, elapsed {:.2}s)\n",
        cmp.candidate_label,
        candidate.counts.episodes_succeeded,
        candidate.counts.episodes_attempted,
        candidate.provenance.concurrency,
        candidate.provenance.api.as_str(),
        candidate.provenance.elapsed_seconds
    );

    if !cmp.provenance_warnings.is_empty() {
        let _ = writeln!(out, "### Provenance Notices\n");
        for w in &cmp.provenance_warnings {
            let _ = writeln!(out, "- {w}");
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "| Metric | Baseline | Candidate | Delta | Delta % |");
    let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: |");
    for d in &cmp.deltas {
        let b = fmt_opt(d.baseline, &d.unit);
        let c = fmt_opt(d.candidate, &d.unit);
        let da = match d.delta_abs {
            Some(v) => format!("{v:+.3} {}", d.unit),
            None => "-".to_string(),
        };
        let dp = match d.delta_pct {
            Some(v) => format!("{v:+.2}%"),
            None => "-".to_string(),
        };
        let _ = writeln!(out, "| `{}` | {b} | {c} | {da} | {dp} |", d.metric);
    }

    let _ = writeln!(out);
    if cmp.passed {
        let _ = writeln!(out, "**Gates:** PASS");
    } else {
        let _ = writeln!(out, "**Gates:** FAIL");
        for f in &cmp.gate_failures {
            let _ = writeln!(out, "- {f}");
        }
    }
    out
}

fn delta_opt(
    metric: &str,
    unit: &str,
    baseline: Option<f64>,
    candidate: Option<f64>,
) -> MetricDelta {
    let (delta_abs, delta_pct) = match (baseline, candidate) {
        (Some(b), Some(c)) => {
            let abs = round3(c - b);
            let pct = if b.abs() > 1e-9 {
                Some(round3(((c - b) / b) * 100.0))
            } else {
                None
            };
            (Some(abs), pct)
        }
        _ => (None, None),
    };
    MetricDelta {
        metric: metric.to_string(),
        unit: unit.to_string(),
        baseline,
        candidate,
        delta_abs,
        delta_pct,
    }
}

fn check_latency_gate(
    label: &str,
    baseline: Option<&LatencySummary>,
    candidate: Option<&LatencySummary>,
    extract: impl Fn(&LatencySummary) -> f64,
    max_pct: Option<f64>,
    failures: &mut Vec<String>,
) {
    let Some(limit) = max_pct else {
        return;
    };
    match (baseline, candidate) {
        (Some(b), Some(c)) => {
            let bv = extract(b);
            let cv = extract(c);
            if bv > 1e-9 {
                let pct = ((cv - bv) / bv) * 100.0;
                if pct > limit {
                    failures.push(format!(
                        "{label} regressed by {pct:+.2}% ({bv:.3} ms -> {cv:.3} ms, max {limit:.2}%)"
                    ));
                }
            }
        }
        _ => {
            failures.push(format!(
                "{label} missing samples in baseline or candidate report"
            ));
        }
    }
}

fn error_rate_pct(r: &ReplayReport) -> f64 {
    if r.counts.episodes_attempted == 0 {
        0.0
    } else {
        round3((r.counts.episodes_failed as f64 / r.counts.episodes_attempted as f64) * 100.0)
    }
}

fn exit_mismatch_rate_pct(r: &ReplayReport) -> f64 {
    let total = r.counts.exit_code_matches + r.counts.exit_code_mismatches;
    if total == 0 {
        0.0
    } else {
        round3((r.counts.exit_code_mismatches as f64 / total as f64) * 100.0)
    }
}

fn fmt_opt(val: Option<f64>, unit: &str) -> String {
    match val {
        Some(v) => format!("{v:.3} {unit}"),
        None => "-".to_string(),
    }
}
