//! End-to-end tests for `hv2-replay` (`record`, `replay`, `compare`) against
//! in-process mock Daytona 0.x, Daytona 2.x, and E2B servers with admission
//! queue retries, `/metrics` scraping, secret redaction, and failure injection.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use hv2_replay::client::{ClientConfig, ReplayClient, QUEUE_TICKET_HEADER};
use hv2_replay::compare::{compare_reports, render_markdown, CompareGates};
use hv2_replay::record::serve_proxy;
use hv2_replay::replay::{run_replay, ReplayConfig, StartMode, TimingMode};
use hv2_replay::schema::{
    generate_corpus, load_episodes, ApiDialect, CorpusProfile, SandboxSpec, StepKind,
};

#[derive(Default)]
struct MockState {
    next_id: AtomicUsize,
    queue_reject_remaining: AtomicUsize,
    fail_exec_on_match: Mutex<Option<String>>,
    sandboxes: Mutex<HashMap<String, HashMap<String, Vec<u8>>>>,
    deleted: Mutex<Vec<String>>,
    seen_tickets: Mutex<Vec<String>>,
    v2_wait_polls: AtomicUsize,
}

async fn spawn_mock_server(state: Arc<MockState>) -> SocketAddr {
    let app = Router::new()
        // Daytona 0.x
        .route("/api/sandbox", post(mock_create_v0))
        .route("/api/sandbox/{id}", delete(mock_delete))
        .route("/api/sandbox/{id}/stop", post(mock_ok_json))
        .route("/api/sandbox/{id}/start", post(mock_ok_json))
        .route("/api/toolbox/{id}/process/execute", post(mock_exec_v0))
        .route("/api/toolbox/{id}/process/session", post(mock_session_v0))
        .route(
            "/api/toolbox/{id}/process/session/{sid}",
            delete(mock_ok_json),
        )
        .route(
            "/api/toolbox/{id}/process/session/{sid}/exec",
            post(mock_exec_v0),
        )
        .route(
            "/api/toolbox/{id}/files/bulk-upload",
            post(mock_bulk_upload_v0),
        )
        .route("/api/toolbox/{id}/files/download", get(mock_download))
        // Daytona 2.x
        .route("/api/v2/sandboxes", post(mock_create_v2))
        .route("/api/v2/sandboxes/{id}", delete(mock_delete))
        .route("/api/v2/sandboxes/{id}/stop", post(mock_ok_json))
        .route("/api/v2/sandboxes/{id}/start", post(mock_ok_json))
        .route(
            "/api/v2/toolbox/{id}/processes",
            post(mock_processes_v2),
        )
        .route(
            "/api/v2/toolbox/{id}/processes/{pid}",
            delete(mock_ok_json),
        )
        .route(
            "/api/v2/toolbox/{id}/processes/{pid}/wait",
            get(mock_wait_v2),
        )
        .route(
            "/api/v2/toolbox/{id}/files/upload",
            post(mock_upload_v2),
        )
        .route("/api/v2/toolbox/{id}/files/download", get(mock_download))
        // E2B REST + command history
        .route("/v2/sandboxes", post(mock_create_e2b))
        .route("/sandboxes/{id}", get(mock_get_e2b).delete(mock_delete))
        .route("/sandboxes/{id}/exec", post(mock_exec_e2b))
        .route("/sandboxes/{id}/pause", post(mock_ok_json))
        .route("/sandboxes/{id}/resume", post(mock_ok_json))
        .route("/sandboxes/{id}/commands", get(mock_history_commands))
        // Prometheus metrics
        .route("/metrics", get(mock_metrics))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

fn maybe_queue_503(state: &MockState, headers: &HeaderMap) -> Option<Response> {
    if let Some(t) = headers
        .get(QUEUE_TICKET_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        state.seen_tickets.lock().push(t.to_string());
    }
    let rem = state.queue_reject_remaining.load(Ordering::SeqCst);
    if rem > 0
        && state
            .queue_reject_remaining
            .compare_exchange(rem, rem - 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        let ticket = headers
            .get(QUEUE_TICKET_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .unwrap_or_else(|| format!("tkt-{}", rem));
        return Some(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [
                    (QUEUE_TICKET_HEADER, ticket.clone()),
                    ("retry-after", "0".to_string()),
                ],
                Json(json!({ "queueTicket": ticket, "queuePosition": 1 })),
            )
                .into_response(),
        );
    }
    None
}

async fn mock_create_v0(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    if let Some(resp) = maybe_queue_503(&state, &headers) {
        return resp;
    }
    let id = format!(
        "sbx-v0-{}",
        state.next_id.fetch_add(1, Ordering::SeqCst) + 1
    );
    state.sandboxes.lock().insert(id.clone(), HashMap::new());
    Json(json!({ "id": id, "state": "started" })).into_response()
}

async fn mock_create_v2(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    if let Some(resp) = maybe_queue_503(&state, &headers) {
        return resp;
    }
    let id = format!(
        "sbx-v2-{}",
        state.next_id.fetch_add(1, Ordering::SeqCst) + 1
    );
    state.sandboxes.lock().insert(id.clone(), HashMap::new());
    Json(json!({ "id": id, "status": "running" })).into_response()
}

async fn mock_create_e2b(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    if let Some(resp) = maybe_queue_503(&state, &headers) {
        return resp;
    }
    let id = format!(
        "sbx-e2b-{}",
        state.next_id.fetch_add(1, Ordering::SeqCst) + 1
    );
    state.sandboxes.lock().insert(id.clone(), HashMap::new());
    (
        StatusCode::CREATED,
        Json(json!({ "sandboxID": id, "templateID": "base" })),
    )
        .into_response()
}

async fn mock_get_e2b(Path(id): Path<String>) -> Response {
    Json(json!({
        "sandboxID": id,
        "templateID": "custom-tpl",
        "cpuCount": 2,
        "memoryMB": 1024,
        "metadata": { "suite": "export-test" }
    }))
    .into_response()
}

async fn mock_history_commands() -> Response {
    Json(json!({
        "commands": [
            { "n": 1, "source": "exec", "cmd": "echo hi API_KEY=topsecret", "startedAt": 1000, "endedAt": 1015, "exitCode": 0 },
            { "n": 2, "source": "daytona", "cmd": "ls -la /tmp", "startedAt": 1200, "endedAt": 1210, "exitCode": 0 }
        ]
    }))
    .into_response()
}

async fn mock_delete(State(state): State<Arc<MockState>>, Path(id): Path<String>) -> Response {
    state.sandboxes.lock().remove(&id);
    state.deleted.lock().push(id);
    StatusCode::NO_CONTENT.into_response()
}

async fn mock_ok_json() -> Response {
    Json(json!({})).into_response()
}

async fn mock_session_v0() -> Response {
    (StatusCode::CREATED, Json(json!({}))).into_response()
}

async fn mock_exec_v0(State(state): State<Arc<MockState>>, Json(body): Json<Value>) -> Response {
    let cmd = body.get("command").and_then(Value::as_str).unwrap_or("");
    if let Some(needle) = state.fail_exec_on_match.lock().clone() {
        if cmd.contains(&needle) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "injected exec failure with Bearer sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456",
            )
                .into_response();
        }
    }
    let exit_code = if cmd.contains("exit 7") { 7 } else { 0 };
    Json(json!({ "exitCode": exit_code, "result": format!("ran:{cmd}") })).into_response()
}

async fn mock_processes_v2(Json(body): Json<Value>) -> Response {
    let kind = body.get("kind").and_then(Value::as_str).unwrap_or("exec");
    if kind == "session" {
        return Json(json!({ "id": "ses_mock_1", "kind": "session", "state": "running" }))
            .into_response();
    }
    let cmd = body
        .get("shellCommand")
        .and_then(Value::as_str)
        .unwrap_or("");
    if cmd.contains("slow-wait") {
        return Json(json!({ "id": "proc_slow", "kind": "exec", "state": "running" }))
            .into_response();
    }
    Json(json!({
        "id": "proc_1",
        "kind": "exec",
        "state": "terminal",
        "exitCode": 0
    }))
    .into_response()
}

async fn mock_wait_v2(State(state): State<Arc<MockState>>) -> Response {
    state.v2_wait_polls.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "exitCode": 0, "reason": "exited" })).into_response()
}

async fn mock_exec_e2b(Json(body): Json<Value>) -> Response {
    let cmd = body.get("cmd").and_then(Value::as_str).unwrap_or("");
    let stdout = if cmd.starts_with("base64 ") {
        "aGVsbG8K"
    } else {
        "ok\n"
    };
    Json(json!({ "exit_code": 0, "stdout": stdout, "stderr": "", "timed_out": false }))
        .into_response()
}

async fn mock_bulk_upload_v0(
    State(state): State<Arc<MockState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if let Some((path, data)) = extract_simple_v0_upload(ct, &body) {
        if let Some(files) = state.sandboxes.lock().get_mut(&id) {
            files.insert(path, data);
        }
    }
    Json(json!({})).into_response()
}

async fn mock_upload_v2(
    State(state): State<Arc<MockState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if let (Some(path), Some(data)) = (q.get("path"), extract_simple_file_part(ct, &body, "file")) {
        if let Some(files) = state.sandboxes.lock().get_mut(&id) {
            files.insert(path.clone(), data);
        }
    }
    Json(json!({ "ok": true })).into_response()
}

async fn mock_download(
    State(state): State<Arc<MockState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    let data = state
        .sandboxes
        .lock()
        .get(&id)
        .and_then(|m| m.get(&path))
        .cloned()
        .unwrap_or_else(|| b"default-content\n".to_vec());
    ([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response()
}

async fn mock_metrics() -> Response {
    let body = "\
hv2_control_admission_waiting 3
hv2_control_admission_tickets 4
hv2_control_admission_oldest_seconds 1.5
hv2_control_admission_reserved_cores 0
hv2_control_admission_expired_total{reason=\"ttl\"} 0
hv2_cluster_nodes 2
hv2_cluster_capacity 8
hv2_cluster_sandboxes 2
";
    (StatusCode::OK, body).into_response()
}

fn extract_simple_v0_upload(ct: &str, body: &[u8]) -> Option<(String, Vec<u8>)> {
    let path = extract_simple_file_part(ct, body, "files[0].path")?;
    let data = extract_simple_file_part(ct, body, "files[0].file")?;
    Some((String::from_utf8_lossy(&path).to_string(), data))
}

fn extract_simple_file_part(ct: &str, body: &[u8], field: &str) -> Option<Vec<u8>> {
    let boundary = ct
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))?
        .trim_matches('"');
    let sep = format!("--{boundary}");
    let text = String::from_utf8_lossy(body);
    for chunk in text.split(&sep) {
        if let Some((hdr, val)) = chunk.split_once("\r\n\r\n") {
            if hdr.contains(&format!("name=\"{field}\"")) {
                return Some(val.trim_end_matches("\r\n").as_bytes().to_vec());
            }
        }
    }
    None
}

#[tokio::test]
async fn record_proxy_to_replay_and_compare_daytona_v0() {
    let upstream_state = Arc::new(MockState::default());
    let upstream_addr = spawn_mock_server(upstream_state.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let recorded_path = tmp.path().join("recorded.jsonl");

    let (tx, rx) = oneshot::channel();
    let (proxy_addr, recorder) = serve_proxy(
        "127.0.0.1:0".parse().unwrap(),
        format!("http://{upstream_addr}"),
        &recorded_path,
        rx,
    )
    .await
    .unwrap();

    // Drive a real Daytona 0.x episode through the recording proxy.
    let client = ReplayClient::new(ClientConfig {
        endpoints: vec![format!("http://{proxy_addr}")],
        api: ApiDialect::DaytonaV0,
        api_key: Some("test-key".into()),
        cluster_token: None,
        request_timeout: Duration::from_secs(10),
        admission_retry_timeout: Duration::from_secs(10),
        max_idle_per_host: 8,
    })
    .unwrap();

    let created = client
        .create_sandbox(&SandboxSpec::default(), None)
        .await
        .unwrap();
    let mut sessions = std::collections::BTreeMap::new();
    client
        .run_step(
            created.endpoint_index,
            &created.sandbox_id,
            &StepKind::SessionCreate {
                session_id: "main".into(),
                cwd: None,
                env: Default::default(),
            },
            &mut sessions,
        )
        .await
        .unwrap();
    client
        .run_step(
            created.endpoint_index,
            &created.sandbox_id,
            &StepKind::Exec {
                command: "echo hello TOKEN=supersecret123456".into(),
                session_id: Some("main".into()),
                cwd: None,
                env: Default::default(),
                timeout_secs: Some(30),
            },
            &mut sessions,
        )
        .await
        .unwrap();
    client
        .run_step(
            created.endpoint_index,
            &created.sandbox_id,
            &StepKind::FileUpload {
                path: "/tmp/a.txt".into(),
                content_base64: None,
                content_utf8: Some("payload-123".into()),
            },
            &mut sessions,
        )
        .await
        .unwrap();
    client
        .run_step(
            created.endpoint_index,
            &created.sandbox_id,
            &StepKind::FileDownload {
                path: "/tmp/a.txt".into(),
                expected_sha256: None,
            },
            &mut sessions,
        )
        .await
        .unwrap();
    client
        .run_step(
            created.endpoint_index,
            &created.sandbox_id,
            &StepKind::Stop,
            &mut sessions,
        )
        .await
        .unwrap();
    client
        .run_step(
            created.endpoint_index,
            &created.sandbox_id,
            &StepKind::Start,
            &mut sessions,
        )
        .await
        .unwrap();
    client
        .delete_sandbox(created.endpoint_index, &created.sandbox_id)
        .await
        .unwrap();

    let _ = tx.send(());
    assert_eq!(recorder.recorded_count(), 1);

    // Load recorded JSONL and verify secret redaction + steps.
    let (episodes, sha) = load_episodes(&recorded_path).unwrap();
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0].steps.len(), 6);
    let raw_jsonl = std::fs::read_to_string(&recorded_path).unwrap();
    assert!(!raw_jsonl.contains("supersecret123456"));
    assert!(raw_jsonl.contains("TOKEN=[redacted]"));

    // Replay recorded episode directly against upstream (4 episodes, concurrency 2).
    let report = run_replay(
        &episodes,
        sha.clone(),
        ReplayConfig {
            endpoints: vec![format!("http://{upstream_addr}")],
            api: ApiDialect::DaytonaV0,
            api_key: None,
            cluster_token: None,
            episodes_count: Some(4),
            concurrency: 2,
            start_mode: StartMode::Burst,
            ramp_secs: 0.0,
            rate_per_sec: 0.0,
            timing_mode: TimingMode::Fast,
            time_scale: 1.0,
            request_timeout: Duration::from_secs(10),
            admission_retry_timeout: Duration::from_secs(10),
            metrics_url: Some(format!("http://{upstream_addr}/metrics")),
            template_override: None,
            environment: Some("mock-ci".into()),
            git_commit: Some("deadbeef".into()),
            omit_step_details: false,
        },
    )
    .await
    .unwrap();

    assert_eq!(report.counts.episodes_attempted, 4);
    assert_eq!(report.counts.episodes_succeeded, 4);
    assert_eq!(report.counts.episodes_failed, 0);
    assert_eq!(report.counts.exit_code_matches, 4);
    assert_eq!(report.counts.exit_code_mismatches, 0);
    assert!(report.admission.metrics.as_ref().unwrap().samples >= 1);
    assert_eq!(report.admission.metrics.as_ref().unwrap().peak_waiting, 3.0);

    // Compare identical reports -> gates pass and markdown renders cleanly.
    let cmp = compare_reports(
        "base",
        &report,
        "cand",
        &report,
        &CompareGates {
            max_create_p50_regression_pct: Some(5.0),
            max_cmd_p50_regression_pct: Some(5.0),
            max_error_rate_pct: Some(0.0),
            max_exit_mismatch_rate_pct: Some(0.0),
            ..Default::default()
        },
    );
    assert!(cmp.passed);
    let md = render_markdown(&cmp, &report, &report);
    assert!(md.contains("create_to_ready_p50"));
    assert!(md.contains("**Gates:** PASS"));
}

#[tokio::test]
async fn admission_queue_ticket_retry_and_daytona_v2_wait_polling() {
    let state = Arc::new(MockState::default());
    state.queue_reject_remaining.store(2, Ordering::SeqCst);
    let addr = spawn_mock_server(state.clone()).await;

    let mut episodes = generate_corpus(
        1,
        3,
        7,
        CorpusProfile::TerminalRl,
        "base",
        1,
        512,
        ApiDialect::DaytonaV2,
    );
    episodes[0].steps.push(hv2_replay::schema::Step {
        seq: 4,
        delay_ms: 0,
        kind: StepKind::Exec {
            command: "slow-wait".into(),
            session_id: None,
            cwd: None,
            env: Default::default(),
            timeout_secs: Some(10),
        },
        recorded_exit_code: Some(0),
        recorded_duration_ms: None,
    });

    let report = run_replay(
        &episodes,
        "abc123".into(),
        ReplayConfig {
            endpoints: vec![format!("http://{addr}"), format!("http://{addr}")],
            api: ApiDialect::DaytonaV2,
            api_key: None,
            cluster_token: None,
            episodes_count: Some(1),
            concurrency: 1,
            start_mode: StartMode::Burst,
            ramp_secs: 0.0,
            rate_per_sec: 0.0,
            timing_mode: TimingMode::Fast,
            time_scale: 1.0,
            request_timeout: Duration::from_secs(10),
            admission_retry_timeout: Duration::from_secs(10),
            metrics_url: None,
            template_override: None,
            environment: None,
            git_commit: None,
            omit_step_details: false,
        },
    )
    .await
    .unwrap();

    assert_eq!(report.counts.episodes_succeeded, 1);
    assert_eq!(report.admission.tickets_issued, 1);
    assert_eq!(report.admission.total_ticket_retries, 2);
    assert!(state.seen_tickets.lock().iter().any(|t| t == "tkt-2"));
    assert_eq!(state.v2_wait_polls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failure_accounting_still_cleans_up_and_redacts_errors() {
    let state = Arc::new(MockState::default());
    *state.fail_exec_on_match.lock() = Some("boom".to_string());
    let addr = spawn_mock_server(state.clone()).await;

    let mut episodes = generate_corpus(
        1,
        2,
        99,
        CorpusProfile::ExecOnly,
        "base",
        1,
        512,
        ApiDialect::DaytonaV0,
    );
    episodes[0].steps[1].kind = StepKind::Exec {
        command: "echo boom".into(),
        session_id: None,
        cwd: None,
        env: Default::default(),
        timeout_secs: Some(10),
    };

    let report = run_replay(
        &episodes,
        "def456".into(),
        ReplayConfig {
            endpoints: vec![format!("http://{addr}")],
            api: ApiDialect::DaytonaV0,
            api_key: None,
            cluster_token: None,
            episodes_count: Some(1),
            concurrency: 1,
            start_mode: StartMode::Burst,
            ramp_secs: 0.0,
            rate_per_sec: 0.0,
            timing_mode: TimingMode::Fast,
            time_scale: 1.0,
            request_timeout: Duration::from_secs(10),
            admission_retry_timeout: Duration::from_secs(10),
            metrics_url: None,
            template_override: None,
            environment: None,
            git_commit: None,
            omit_step_details: true,
        },
    )
    .await
    .unwrap();

    assert_eq!(report.counts.episodes_failed, 1);
    assert_eq!(report.counts.cleanup_errors, 0);
    assert_eq!(state.deleted.lock().len(), 1);
    assert_eq!(report.errors_by_phase.get("exec"), Some(&1));
    assert_eq!(report.errors_by_status.get("http_500"), Some(&1));
    let err_text = report.episodes[0].error.as_deref().unwrap_or("");
    assert!(!err_text.contains("sk-ant-api03-"));
    assert!(err_text.contains("[redacted]"));

    // Gate check must fail when max_error_rate_pct is 0.0.
    let cmp = compare_reports(
        "base",
        &report,
        "cand",
        &report,
        &CompareGates {
            max_error_rate_pct: Some(0.0),
            ..Default::default()
        },
    );
    assert!(!cmp.passed);
    assert!(!cmp.gate_failures.is_empty());
}

#[tokio::test]
async fn e2b_export_from_sandbox_and_replay_roundtrip() {
    let state = Arc::new(MockState::default());
    let addr = spawn_mock_server(state).await;
    let client = ReplayClient::new(ClientConfig {
        endpoints: vec![format!("http://{addr}")],
        api: ApiDialect::E2b,
        api_key: None,
        cluster_token: None,
        request_timeout: Duration::from_secs(10),
        admission_retry_timeout: Duration::from_secs(10),
        max_idle_per_host: 8,
    })
    .unwrap();

    let ep = client.export_from_sandbox("sbx-live-1").await.unwrap();
    assert_eq!(ep.sandbox.template, "custom-tpl");
    assert_eq!(ep.sandbox.cpus, 2);
    assert_eq!(ep.steps.len(), 2);
    let StepKind::Exec { command, .. } = &ep.steps[0].kind else {
        panic!("expected exec step");
    };
    assert_eq!(command, "echo hi API_KEY=[redacted]");

    let report = run_replay(
        &[ep],
        "e2bsha".into(),
        ReplayConfig {
            endpoints: vec![format!("http://{addr}")],
            api: ApiDialect::E2b,
            api_key: None,
            cluster_token: None,
            episodes_count: Some(2),
            concurrency: 2,
            start_mode: StartMode::Burst,
            ramp_secs: 0.0,
            rate_per_sec: 0.0,
            timing_mode: TimingMode::Fast,
            time_scale: 1.0,
            request_timeout: Duration::from_secs(10),
            admission_retry_timeout: Duration::from_secs(10),
            metrics_url: None,
            template_override: None,
            environment: None,
            git_commit: None,
            omit_step_details: false,
        },
    )
    .await
    .unwrap();

    assert_eq!(report.counts.episodes_succeeded, 2);
    assert_eq!(report.counts.exit_code_matches, 4);
}
