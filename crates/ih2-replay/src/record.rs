//! Episode recording via a transparent HTTP reverse proxy (capturing Daytona
//! 0.x, Daytona 2.x, and E2B traffic into redacted JSONL episodes).

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::schema::{
    append_episode_jsonl, redact_env, redact_text, sha256_hex, ApiDialect, Episode, SandboxSpec,
    Step, StepKind, EPISODE_SCHEMA_VERSION,
};

const MAX_PROXY_BODY: usize = 64 * 1024 * 1024;

#[derive(Debug)]
struct ActiveEpisode {
    episode: Episode,
    last_step_at: Instant,
    next_seq: u32,
}

/// Shared state for the recording reverse proxy.
pub struct ProxyRecorder {
    upstream: String,
    out_path: PathBuf,
    http: reqwest::Client,
    active: Mutex<HashMap<String, ActiveEpisode>>,
    recorded_count: Mutex<usize>,
}

impl ProxyRecorder {
    /// Create a new recorder forwarding to `upstream` and appending JSONL episodes to `out_path`.
    pub fn new(upstream: String, out_path: PathBuf) -> Result<Arc<Self>> {
        let http = ih2_tls::http_client_builder()
            .timeout(Duration::from_secs(300))
            .build()
            .context("building proxy upstream HTTP client")?;
        Ok(Arc::new(Self {
            upstream: upstream.trim_end_matches('/').to_string(),
            out_path,
            http,
            active: Mutex::new(HashMap::new()),
            recorded_count: Mutex::new(0),
        }))
    }

    /// Number of episodes flushed to disk so far.
    pub fn recorded_count(&self) -> usize {
        *self.recorded_count.lock()
    }

    /// Flush any still-open episodes (for example when the client exits without deleting).
    pub fn flush_remaining(&self) -> Result<usize> {
        let drained: Vec<Episode> = {
            let mut map = self.active.lock();
            map.drain().map(|(_, v)| v.episode).collect()
        };
        let count = drained.len();
        for ep in drained {
            append_episode_jsonl(&self.out_path, &ep)?;
            *self.recorded_count.lock() += 1;
        }
        Ok(count)
    }

    fn begin_episode(&self, sandbox_id: String, dialect: ApiDialect, spec: SandboxSpec) {
        let ep = Episode {
            schema_version: EPISODE_SCHEMA_VERSION,
            episode_id: format!("rec-{sandbox_id}"),
            recorded_at: Some(chrono::Utc::now().to_rfc3339()),
            source_api: dialect,
            sandbox: spec,
            steps: Vec::new(),
        };
        self.active.lock().insert(
            sandbox_id,
            ActiveEpisode {
                episode: ep,
                last_step_at: Instant::now(),
                next_seq: 1,
            },
        );
    }

    fn push_step(
        &self,
        sandbox_id: &str,
        kind: StepKind,
        recorded_exit_code: Option<i32>,
        recorded_duration_ms: f64,
    ) {
        let mut map = self.active.lock();
        if let Some(active) = map.get_mut(sandbox_id) {
            let now = Instant::now();
            let delay_ms = now.duration_since(active.last_step_at).as_millis() as u64;
            active.last_step_at = now;
            let seq = active.next_seq;
            active.next_seq += 1;
            active.episode.steps.push(Step {
                seq,
                delay_ms,
                kind,
                recorded_exit_code,
                recorded_duration_ms: Some((recorded_duration_ms * 1000.0).round() / 1000.0),
            });
        }
    }

    fn finish_episode(&self, sandbox_id: &str) {
        let maybe = self.active.lock().remove(sandbox_id);
        if let Some(active) = maybe {
            if let Err(e) = append_episode_jsonl(&self.out_path, &active.episode) {
                tracing::warn!(sandbox_id, error = %e, "failed to flush recorded episode");
            } else {
                *self.recorded_count.lock() += 1;
            }
        }
    }
}

/// Build an Axum router that proxies and records all sandbox traffic.
pub fn router(recorder: Arc<ProxyRecorder>) -> Router {
    Router::new().fallback(handle_proxy).with_state(recorder)
}

/// Bind and serve the recording reverse proxy until `shutdown` resolves.
pub async fn serve_proxy(
    listen: SocketAddr,
    upstream: String,
    out_path: &Path,
    shutdown: oneshot::Receiver<()>,
) -> Result<(SocketAddr, Arc<ProxyRecorder>)> {
    let recorder = ProxyRecorder::new(upstream, out_path.to_path_buf())?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding recording proxy on {listen}"))?;
    let bound = listener.local_addr()?;
    let app = router(recorder.clone());
    let rec_for_flush = recorder.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.await;
            })
            .await;
        let _ = rec_for_flush.flush_remaining();
    });
    Ok((bound, recorder))
}

async fn handle_proxy(State(rec): State<Arc<ProxyRecorder>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let method = parts.method;
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let path = parts.uri.path().to_string();
    let query_map = parse_query(parts.uri.query());
    let req_headers = parts.headers;

    let req_bytes = match axum::body::to_bytes(body, MAX_PROXY_BODY).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("proxy request body limit: {e}"),
            )
                .into_response();
        }
    };

    let upstream_url = format!("{}{}", rec.upstream, path_and_query);
    let mut forward = rec.http.request(method.clone(), &upstream_url);
    for (name, value) in &req_headers {
        if is_hop_by_hop(name) || *name == header::HOST || *name == header::CONTENT_LENGTH {
            continue;
        }
        forward = forward.header(name, value);
    }
    if !req_bytes.is_empty() {
        forward = forward.body(req_bytes.clone());
    }

    let start = Instant::now();
    let upstream_resp = match forward.send().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("upstream proxy error: {}", redact_text(&e.to_string())),
            )
                .into_response();
        }
    };
    let status = upstream_resp.status();
    let resp_headers = upstream_resp.headers().clone();
    let resp_bytes = upstream_resp.bytes().await.unwrap_or_default();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    if status.is_success() {
        observe_exchange(
            &rec,
            &method,
            &path,
            &query_map,
            &req_headers,
            &req_bytes,
            &resp_bytes,
            elapsed_ms,
        );
    }

    let mut out = Response::builder().status(status);
    for (name, value) in &resp_headers {
        if is_hop_by_hop(name) || *name == header::CONTENT_LENGTH {
            continue;
        }
        out = out.header(name, value);
    }
    out.body(Body::from(resp_bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[allow(clippy::too_many_arguments)]
fn observe_exchange(
    rec: &ProxyRecorder,
    method: &Method,
    path: &str,
    query: &HashMap<String, String>,
    req_headers: &HeaderMap,
    req_bytes: &[u8],
    resp_bytes: &[u8],
    elapsed_ms: f64,
) {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let req_json = || serde_json::from_slice::<Value>(req_bytes).ok();
    let resp_json = || serde_json::from_slice::<Value>(resp_bytes).ok();

    match (method.as_str(), segs.as_slice()) {
        // ---- Sandbox create ----
        ("POST", ["api", "sandbox"]) => {
            if let (Some(rq), Some(rs)) = (req_json(), resp_json()) {
                if let Some(id) = rs.get("id").and_then(Value::as_str) {
                    rec.begin_episode(id.to_string(), ApiDialect::DaytonaV0, parse_spec_v0(&rq));
                }
            }
        }
        ("POST", ["api", "v2", "sandboxes"]) => {
            if let (Some(rq), Some(rs)) = (req_json(), resp_json()) {
                if let Some(id) = rs.get("id").and_then(Value::as_str) {
                    rec.begin_episode(id.to_string(), ApiDialect::DaytonaV2, parse_spec_v2(&rq));
                }
            }
        }
        ("POST", ["sandboxes"]) | ("POST", ["v2", "sandboxes"]) => {
            if let (Some(rq), Some(rs)) = (req_json(), resp_json()) {
                if let Some(id) = rs
                    .get("sandboxID")
                    .or_else(|| rs.get("id"))
                    .and_then(Value::as_str)
                {
                    rec.begin_episode(id.to_string(), ApiDialect::E2b, parse_spec_e2b(&rq));
                }
            }
        }

        // ---- Sandbox delete ----
        ("DELETE", ["api", "sandbox", id])
        | ("DELETE", ["api", "v2", "sandboxes", id])
        | ("DELETE", ["sandboxes", id]) => {
            rec.finish_episode(id);
        }

        // ---- Stop / pause / start / resume ----
        ("POST", ["api", "sandbox", id, "stop"])
        | ("POST", ["api", "v2", "sandboxes", id, "stop"])
        | ("POST", ["sandboxes", id, "pause"]) => {
            rec.push_step(id, StepKind::Stop, None, elapsed_ms);
        }
        ("POST", ["api", "sandbox", id, "start"])
        | ("POST", ["api", "v2", "sandboxes", id, "start"])
        | ("POST", ["sandboxes", id, "resume"]) => {
            rec.push_step(id, StepKind::Start, None, elapsed_ms);
        }

        // ---- Daytona 0.x toolbox ----
        ("POST", ["api", "toolbox", id, "process", "execute"]) => {
            if let Some(rq) = req_json() {
                if let Some(cmd) = rq.get("command").and_then(Value::as_str) {
                    let exit = resp_json()
                        .and_then(|v| v.get("exitCode").and_then(Value::as_i64))
                        .map(|c| c as i32);
                    rec.push_step(
                        id,
                        StepKind::Exec {
                            command: redact_text(cmd),
                            session_id: None,
                            cwd: rq.get("cwd").and_then(Value::as_str).map(str::to_string),
                            env: redact_env(&extract_str_map(rq.get("envs"))),
                            timeout_secs: rq.get("timeout").and_then(Value::as_u64),
                        },
                        exit,
                        elapsed_ms,
                    );
                }
            }
        }
        ("POST", ["api", "toolbox", id, "process", "session"]) => {
            if let Some(rq) = req_json() {
                if let Some(sid) = rq.get("sessionId").and_then(Value::as_str) {
                    rec.push_step(
                        id,
                        StepKind::SessionCreate {
                            session_id: sid.to_string(),
                            cwd: None,
                            env: BTreeMap::new(),
                        },
                        None,
                        elapsed_ms,
                    );
                }
            }
        }
        ("DELETE", ["api", "toolbox", id, "process", "session", sid]) => {
            rec.push_step(
                id,
                StepKind::SessionDelete {
                    session_id: (*sid).to_string(),
                },
                None,
                elapsed_ms,
            );
        }
        ("POST", ["api", "toolbox", id, "process", "session", sid, "exec"]) => {
            if let Some(rq) = req_json() {
                if let Some(cmd) = rq.get("command").and_then(Value::as_str) {
                    let exit = resp_json()
                        .and_then(|v| v.get("exitCode").and_then(Value::as_i64))
                        .map(|c| c as i32);
                    rec.push_step(
                        id,
                        StepKind::Exec {
                            command: redact_text(cmd),
                            session_id: Some((*sid).to_string()),
                            cwd: None,
                            env: BTreeMap::new(),
                            timeout_secs: None,
                        },
                        exit,
                        elapsed_ms,
                    );
                }
            }
        }
        ("POST", ["api", "toolbox", id, "files", "bulk-upload"]) => {
            if let Some(ct) = req_headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
            {
                for (path, data) in parse_v0_bulk_upload(ct, req_bytes) {
                    rec.push_step(
                        id,
                        StepKind::FileUpload {
                            path,
                            content_base64: Some(
                                base64::engine::general_purpose::STANDARD.encode(&data),
                            ),
                            content_utf8: None,
                        },
                        None,
                        elapsed_ms,
                    );
                }
            }
        }
        ("GET", ["api", "toolbox", id, "files", "download"]) => {
            if let Some(p) = query.get("path") {
                rec.push_step(
                    id,
                    StepKind::FileDownload {
                        path: p.clone(),
                        expected_sha256: Some(sha256_hex(resp_bytes)),
                    },
                    None,
                    elapsed_ms,
                );
            }
        }

        // ---- Daytona 2.x toolbox ----
        ("POST", ["api", "v2", "toolbox", id, "processes"]) => {
            if let Some(rq) = req_json() {
                let kind = rq.get("kind").and_then(Value::as_str).unwrap_or("exec");
                if kind == "session" {
                    let sid = resp_json()
                        .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_else(|| "session".to_string());
                    rec.push_step(
                        id,
                        StepKind::SessionCreate {
                            session_id: sid,
                            cwd: rq.get("cwd").and_then(Value::as_str).map(str::to_string),
                            env: redact_env(&extract_str_map(rq.get("env"))),
                        },
                        None,
                        elapsed_ms,
                    );
                } else if kind == "exec" {
                    if let Some(cmd) = rq.get("shellCommand").and_then(Value::as_str) {
                        let exit = resp_json()
                            .and_then(|v| v.get("exitCode").and_then(Value::as_i64))
                            .map(|c| c as i32);
                        rec.push_step(
                            id,
                            StepKind::Exec {
                                command: redact_text(cmd),
                                session_id: rq
                                    .get("sessionId")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                cwd: rq.get("cwd").and_then(Value::as_str).map(str::to_string),
                                env: redact_env(&extract_str_map(rq.get("env"))),
                                timeout_secs: rq
                                    .get("timeoutMs")
                                    .and_then(Value::as_u64)
                                    .map(|ms| ms.div_ceil(1000)),
                            },
                            exit,
                            elapsed_ms,
                        );
                    }
                }
            }
        }
        ("DELETE", ["api", "v2", "toolbox", id, "processes", pid]) => {
            rec.push_step(
                id,
                StepKind::SessionDelete {
                    session_id: (*pid).to_string(),
                },
                None,
                elapsed_ms,
            );
        }
        ("POST", ["api", "v2", "toolbox", id, "files", "upload"]) => {
            if let (Some(p), Some(ct)) = (
                query.get("path"),
                req_headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
            ) {
                if let Some(data) = parse_v2_file_upload(ct, req_bytes) {
                    rec.push_step(
                        id,
                        StepKind::FileUpload {
                            path: p.clone(),
                            content_base64: Some(
                                base64::engine::general_purpose::STANDARD.encode(&data),
                            ),
                            content_utf8: None,
                        },
                        None,
                        elapsed_ms,
                    );
                }
            }
        }
        ("GET", ["api", "v2", "toolbox", id, "files", "download"]) => {
            if let Some(p) = query.get("path") {
                rec.push_step(
                    id,
                    StepKind::FileDownload {
                        path: p.clone(),
                        expected_sha256: Some(sha256_hex(resp_bytes)),
                    },
                    None,
                    elapsed_ms,
                );
            }
        }

        // ---- E2B REST exec ----
        ("POST", ["sandboxes", id, "exec"]) => {
            if let Some(rq) = req_json() {
                let cmd = rq
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        rq.get("argv").and_then(Value::as_array).map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                    });
                if let Some(cmd) = cmd {
                    let exit = resp_json()
                        .and_then(|v| v.get("exit_code").and_then(Value::as_i64))
                        .map(|c| c as i32);
                    rec.push_step(
                        id,
                        StepKind::Exec {
                            command: redact_text(&cmd),
                            session_id: None,
                            cwd: None,
                            env: BTreeMap::new(),
                            timeout_secs: rq.get("timeout_secs").and_then(Value::as_u64),
                        },
                        exit,
                        elapsed_ms,
                    );
                }
            }
        }
        _ => {}
    }
}

fn parse_spec_v0(rq: &Value) -> SandboxSpec {
    let mut spec = SandboxSpec::default();
    if let Some(tpl) = rq
        .get("snapshot")
        .or_else(|| rq.get("image"))
        .and_then(Value::as_str)
    {
        spec.template = tpl.to_string();
    }
    if let Some(c) = rq.get("cpu").and_then(Value::as_u64) {
        spec.cpus = (c as u32).max(1);
    }
    if let Some(m_gib) = rq.get("memory").and_then(Value::as_u64) {
        spec.memory_mb = ((m_gib as u32).saturating_mul(1024)).max(256);
    }
    spec.labels = extract_str_map(rq.get("labels"));
    spec.env = redact_env(&extract_str_map(rq.get("env")));
    spec
}

fn parse_spec_v2(rq: &Value) -> SandboxSpec {
    let mut spec = SandboxSpec::default();
    if let Some(tpl) = rq
        .get("image")
        .or_else(|| rq.get("snapshot"))
        .and_then(Value::as_str)
    {
        spec.template = tpl.to_string();
    }
    if let Some(c) = rq.get("cpu").and_then(Value::as_u64) {
        spec.cpus = (c as u32).max(1);
    }
    if let Some(m) = rq.get("memory_mib").and_then(Value::as_u64) {
        spec.memory_mb = (m as u32).max(256);
    }
    spec.labels = extract_str_map(rq.get("labels"));
    spec.env = redact_env(&extract_str_map(rq.get("env")));
    spec
}

fn parse_spec_e2b(rq: &Value) -> SandboxSpec {
    let mut spec = SandboxSpec::default();
    if let Some(tpl) = rq.get("templateID").and_then(Value::as_str) {
        spec.template = tpl.to_string();
    }
    if let Some(c) = rq.get("cpuCount").and_then(Value::as_u64) {
        spec.cpus = (c as u32).max(1);
    }
    if let Some(m) = rq.get("memoryMB").and_then(Value::as_u64) {
        spec.memory_mb = (m as u32).max(256);
    }
    if let Some(t) = rq.get("timeout").and_then(Value::as_u64) {
        spec.timeout_secs = t;
    }
    spec.labels = extract_str_map(rq.get("metadata"));
    spec.env = redact_env(&extract_str_map(rq.get("envVars")));
    spec
}

fn extract_str_map(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = val.and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            } else {
                out.insert(k.clone(), v.to_string());
            }
        }
    }
    out
}

fn parse_query(query: Option<&str>) -> HashMap<String, String> {
    let Some(q) = query else {
        return HashMap::new();
    };
    form_urlencoded::parse(q.as_bytes()).into_owned().collect()
}

fn is_hop_by_hop(name: &header::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn parse_multipart_fields(content_type: &str, body: &[u8]) -> Vec<(String, Vec<u8>)> {
    let Some(boundary) = content_type
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))
        .map(|b| b.trim_matches('"'))
    else {
        return Vec::new();
    };
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut parts = Vec::new();
    let mut pos = 0usize;
    while let Some(found) = find_bytes(&body[pos..], delim_bytes) {
        let start = pos + found + delim_bytes.len();
        if start + 2 <= body.len() && &body[start..start + 2] == b"--" {
            break;
        }
        let chunk_start = if body.get(start..start + 2) == Some(b"\r\n") {
            start + 2
        } else {
            start
        };
        let Some(next) = find_bytes(&body[chunk_start..], delim_bytes) else {
            break;
        };
        let mut chunk = &body[chunk_start..chunk_start + next];
        if chunk.ends_with(b"\r\n") {
            chunk = &chunk[..chunk.len() - 2];
        }
        if let Some(hdr_end) = find_bytes(chunk, b"\r\n\r\n") {
            let hdr_str = String::from_utf8_lossy(&chunk[..hdr_end]);
            let data = chunk[hdr_end + 4..].to_vec();
            if let Some(name) = extract_multipart_name(&hdr_str) {
                parts.push((name, data));
            }
        }
        pos = chunk_start + next;
    }
    parts
}

fn parse_v0_bulk_upload(content_type: &str, body: &[u8]) -> Vec<(String, Vec<u8>)> {
    let fields = parse_multipart_fields(content_type, body);
    let mut out = Vec::new();
    let mut i = 0usize;
    loop {
        let path_key = format!("files[{i}].path");
        let file_key = format!("files[{i}].file");
        let Some((_, path_bytes)) = fields.iter().find(|(k, _)| k == &path_key) else {
            break;
        };
        let path = String::from_utf8_lossy(path_bytes).to_string();
        let data = fields
            .iter()
            .find(|(k, _)| k == &file_key)
            .map(|(_, d)| d.clone())
            .unwrap_or_default();
        out.push((path, data));
        i += 1;
    }
    out
}

fn parse_v2_file_upload(content_type: &str, body: &[u8]) -> Option<Vec<u8>> {
    parse_multipart_fields(content_type, body)
        .into_iter()
        .find(|(k, _)| k == "file")
        .map(|(_, d)| d)
}

fn extract_multipart_name(headers: &str) -> Option<String> {
    for line in headers.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("content-disposition:") {
            for seg in line.split(';') {
                let seg = seg.trim();
                if let Some(rest) = seg.strip_prefix("name=") {
                    return Some(rest.trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
