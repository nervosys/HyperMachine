//! Async high-concurrency sandbox API client supporting Daytona 0.x,
//! Daytona 2.x, and E2B REST endpoints with shared FIFO admission ticket
//! retry (`x-ih-queue-ticket` + `Retry-After`) and multi-replica round-robin.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use rand::RngExt as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};

use crate::schema::{
    decode_upload_bytes, redact_env, redact_text, sha256_hex, ApiDialect, Episode, SandboxSpec,
    Step, StepKind, EPISODE_SCHEMA_VERSION,
};

/// Header echoed back to `ih2-control-plane` to preserve FIFO queue rank.
pub const QUEUE_TICKET_HEADER: &str = "x-ih-queue-ticket";
/// Cluster token header used when talking directly to an authenticated `ih2-sandboxd`.
pub const CLUSTER_TOKEN_HEADER: &str = "x-ih2-cluster-token";

/// Structured error returned by a sandbox API call so replay reports retain exact
/// status codes and phases without leaking secrets.
#[derive(Debug, Clone)]
pub struct ApiCallError {
    pub phase: &'static str,
    pub status_label: String,
    pub http_status: Option<u16>,
    pub message: String,
    pub ticket_retries: u64,
    pub tickets_issued: u64,
    pub queue_full_503s: u64,
}

impl std::fmt::Display for ApiCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}:{}] {}", self.phase, self.status_label, self.message)
    }
}

impl std::error::Error for ApiCallError {}

impl ApiCallError {
    pub fn http(phase: &'static str, status: StatusCode, body: &str) -> Self {
        let code = status.as_u16();
        let snippet = truncate_str(&redact_text(body.trim()), 240);
        Self {
            phase,
            status_label: format!("http_{code}"),
            http_status: Some(code),
            message: if snippet.is_empty() {
                format!("HTTP {code}")
            } else {
                format!("HTTP {code}: {snippet}")
            },
            ticket_retries: 0,
            tickets_issued: 0,
            queue_full_503s: 0,
        }
    }

    pub fn transport(phase: &'static str, err: &reqwest::Error) -> Self {
        let status_label = if err.is_timeout() {
            "transport_timeout".to_string()
        } else if err.is_connect() {
            "connect_error".to_string()
        } else {
            "transport_error".to_string()
        };
        Self {
            phase,
            status_label,
            http_status: None,
            message: redact_text(&err.to_string()),
            ticket_retries: 0,
            tickets_issued: 0,
            queue_full_503s: 0,
        }
    }

    pub fn custom(phase: &'static str, status_label: &str, message: impl Into<String>) -> Self {
        Self {
            phase,
            status_label: status_label.to_string(),
            http_status: None,
            message: redact_text(&message.into()),
            ticket_retries: 0,
            tickets_issued: 0,
            queue_full_503s: 0,
        }
    }
}

/// Result of creating a sandbox, including admission retry accounting.
#[derive(Debug, Clone)]
pub struct CreateResult {
    pub sandbox_id: String,
    pub endpoint_index: usize,
    pub create_to_ready_ms: f64,
    pub create_http_ms: f64,
    pub admission_wait_ms: f64,
    pub ticket_retries: u64,
    pub tickets_issued: u64,
    pub queue_full_503s: u64,
}

/// Result of running a single episode step.
#[derive(Debug, Clone)]
pub struct StepExecResult {
    pub duration_ms: f64,
    pub exit_code: Option<i32>,
    pub http_status: Option<u16>,
    pub bytes_transferred: usize,
}

/// Configuration for [`ReplayClient`].
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub endpoints: Vec<String>,
    pub api: ApiDialect,
    pub api_key: Option<String>,
    pub cluster_token: Option<String>,
    pub request_timeout: Duration,
    pub admission_retry_timeout: Duration,
    pub max_idle_per_host: usize,
}

/// High-concurrency async client for replaying episodes and exporting sandbox history.
pub struct ReplayClient {
    http: Client,
    endpoints: Vec<String>,
    api: ApiDialect,
    api_key: Option<String>,
    cluster_token: Option<String>,
    admission_retry_timeout: Duration,
    rr: AtomicUsize,
}

impl ReplayClient {
    /// Construct a new pooled async client.
    pub fn new(cfg: ClientConfig) -> Result<Self> {
        if cfg.endpoints.is_empty() {
            bail!("at least one --endpoint URL is required");
        }
        let endpoints: Vec<String> = cfg
            .endpoints
            .into_iter()
            .map(|e| e.trim_end_matches('/').to_string())
            .collect();
        let http = ih2_tls::http_client_builder()
            .timeout(cfg.request_timeout)
            .pool_max_idle_per_host(cfg.max_idle_per_host.max(64))
            .tcp_nodelay(true)
            .build()
            .context("building reqwest HTTP client")?;
        Ok(Self {
            http,
            endpoints,
            api: cfg.api,
            api_key: cfg.api_key,
            cluster_token: cfg.cluster_token,
            admission_retry_timeout: cfg.admission_retry_timeout,
            rr: AtomicUsize::new(0),
        })
    }

    /// Return the configured dialect.
    pub fn dialect(&self) -> ApiDialect {
        self.api
    }

    fn next_endpoint_index(&self) -> usize {
        self.rr.fetch_add(1, Ordering::Relaxed) % self.endpoints.len()
    }

    fn endpoint(&self, idx: usize) -> &str {
        &self.endpoints[idx % self.endpoints.len()]
    }

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(key) = &self.api_key {
            if let Ok(val) = HeaderValue::from_str(key) {
                headers.insert(HeaderName::from_static("x-api-key"), val);
            }
            if matches!(self.api, ApiDialect::DaytonaV0 | ApiDialect::DaytonaV2) {
                if let Ok(val) = HeaderValue::from_str(&format!("Bearer {key}")) {
                    headers.insert(AUTHORIZATION, val);
                }
            }
        }
        if let Some(tok) = &self.cluster_token {
            if let Ok(val) = HeaderValue::from_str(tok) {
                headers.insert(HeaderName::from_static(CLUSTER_TOKEN_HEADER), val);
            }
        }
        headers
    }

    /// Create a sandbox with full FIFO `x-ih-queue-ticket` + `Retry-After` retry handling.
    pub async fn create_sandbox(
        &self,
        spec: &SandboxSpec,
        template_override: Option<&str>,
    ) -> std::result::Result<CreateResult, ApiCallError> {
        let template = template_override.unwrap_or(spec.template.as_str());
        let (path, payload) = match self.api {
            ApiDialect::DaytonaV0 => {
                let mem_gib = spec.memory_mb.div_ceil(1024).max(1);
                let mut body = json!({
                    "cpu": spec.cpus,
                    "memory": mem_gib,
                    "autoStopInterval": 0,
                });
                if !template.is_empty() && template != "default" {
                    body["snapshot"] = Value::String(template.to_string());
                }
                if !spec.labels.is_empty() {
                    body["labels"] = json!(spec.labels);
                }
                if !spec.env.is_empty() {
                    body["env"] = json!(spec.env);
                }
                ("/api/sandbox", body)
            }
            ApiDialect::DaytonaV2 => {
                let mut body = json!({
                    "cpu": spec.cpus,
                    "memory_mib": spec.memory_mb,
                });
                if !template.is_empty() && template != "default" {
                    body["image"] = Value::String(template.to_string());
                }
                if !spec.labels.is_empty() {
                    body["labels"] = json!(spec.labels);
                }
                if !spec.env.is_empty() {
                    body["env"] = json!(spec.env);
                }
                ("/api/v2/sandboxes", body)
            }
            ApiDialect::E2b => {
                let mut body = json!({
                    "templateID": if template.is_empty() { "base" } else { template },
                    "timeout": spec.timeout_secs.max(60),
                    "cpuCount": spec.cpus,
                    "memoryMB": spec.memory_mb,
                });
                if !spec.labels.is_empty() {
                    body["metadata"] = json!(spec.labels);
                }
                if !spec.env.is_empty() {
                    body["envVars"] = json!(spec.env);
                }
                ("/v2/sandboxes", body)
            }
        };

        let overall_start = Instant::now();
        let deadline = overall_start + self.admission_retry_timeout;
        let mut ticket: Option<String> = None;
        let mut ticket_retries = 0u64;
        let mut tickets_issued = 0u64;
        let mut queue_full_503s = 0u64;
        let mut backoff_ms = 250u64;

        loop {
            let ep_idx = self.next_endpoint_index();
            let url = format!("{}{path}", self.endpoint(ep_idx));
            let mut headers = self.auth_headers();
            if let Some(t) = &ticket {
                if let Ok(val) = HeaderValue::from_str(t) {
                    headers.insert(HeaderName::from_static(QUEUE_TICKET_HEADER), val);
                }
            }

            let attempt_start = Instant::now();
            let resp = self
                .http
                .post(&url)
                .headers(headers)
                .json(&payload)
                .send()
                .await
                .map_err(|e| ApiCallError::transport("create", &e))?;

            let status = resp.status();
            let resp_headers = resp.headers().clone();
            let body_text = resp.text().await.unwrap_or_default();
            let attempt_ms = attempt_start.elapsed().as_secs_f64() * 1000.0;

            if status.is_success() {
                let parsed: Value = serde_json::from_str(&body_text).map_err(|e| {
                    ApiCallError::custom(
                        "create",
                        "invalid_json",
                        format!("create response JSON: {e}"),
                    )
                })?;
                let sandbox_id = extract_sandbox_id(&parsed).ok_or_else(|| {
                    ApiCallError::custom(
                        "create",
                        "missing_sandbox_id",
                        format!(
                            "create response missing sandbox id: {}",
                            truncate_str(&body_text, 160)
                        ),
                    )
                })?;
                let total_ms = overall_start.elapsed().as_secs_f64() * 1000.0;
                let admission_wait_ms = (total_ms - attempt_ms).max(0.0);
                return Ok(CreateResult {
                    sandbox_id,
                    endpoint_index: ep_idx,
                    create_to_ready_ms: total_ms,
                    create_http_ms: attempt_ms,
                    admission_wait_ms,
                    ticket_retries,
                    tickets_issued,
                    queue_full_503s,
                });
            }

            if status == StatusCode::SERVICE_UNAVAILABLE {
                let maybe_ticket = extract_queue_ticket(&resp_headers, &body_text);
                let retry_after_ms = parse_retry_after_ms(&resp_headers);
                if let Some(new_ticket) = maybe_ticket {
                    if ticket.as_deref() != Some(new_ticket.as_str()) {
                        tickets_issued += 1;
                    }
                    ticket = Some(new_ticket);
                    ticket_retries += 1;
                } else {
                    queue_full_503s += 1;
                }

                let now = Instant::now();
                if now >= deadline {
                    let label = if ticket.is_some() {
                        "http_503_queued_timeout"
                    } else {
                        "http_503_queue_full"
                    };
                    return Err(ApiCallError {
                        phase: "create",
                        status_label: label.to_string(),
                        http_status: Some(503),
                        message: format!(
                            "HTTP 503 after {:.1}s ({} ticket retries, {} queue-full 503s): {}",
                            overall_start.elapsed().as_secs_f64(),
                            ticket_retries,
                            queue_full_503s,
                            truncate_str(&redact_text(body_text.trim()), 160)
                        ),
                        ticket_retries,
                        tickets_issued,
                        queue_full_503s,
                    });
                }

                let wait_ms = if ticket.is_some() {
                    let base = retry_after_ms.unwrap_or(500).min(5_000);
                    let jitter: u64 = rand::rng().random_range(0..=150);
                    base + jitter
                } else {
                    let base = retry_after_ms.unwrap_or(backoff_ms).min(5_000);
                    let jitter: u64 = rand::rng().random_range(0..=250);
                    backoff_ms = (backoff_ms * 2).min(4_000);
                    base + jitter
                };
                let remaining = deadline.saturating_duration_since(now);
                tokio::time::sleep(Duration::from_millis(wait_ms).min(remaining)).await;
                continue;
            }

            // Definitive non-503 rejection (400/401/403/404/422/5xx).
            return Err(ApiCallError::http("create", status, &body_text));
        }
    }

    /// Execute one recorded step against an already-created sandbox.
    pub async fn run_step(
        &self,
        endpoint_index: usize,
        sandbox_id: &str,
        step: &StepKind,
        session_map: &mut BTreeMap<String, String>,
    ) -> std::result::Result<StepExecResult, ApiCallError> {
        let base = self.endpoint(endpoint_index);
        let start = Instant::now();

        match step {
            StepKind::SessionCreate {
                session_id,
                cwd,
                env,
            } => {
                match self.api {
                    ApiDialect::DaytonaV0 => {
                        let url = format!("{base}/api/toolbox/{sandbox_id}/process/session");
                        let resp = self
                            .http
                            .post(&url)
                            .headers(self.auth_headers())
                            .json(&json!({ "sessionId": session_id }))
                            .send()
                            .await
                            .map_err(|e| ApiCallError::transport("session", &e))?;
                        let status = resp.status();
                        let body = resp.text().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(ApiCallError::http("session", status, &body));
                        }
                        session_map.insert(session_id.clone(), session_id.clone());
                        Ok(StepExecResult {
                            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                            exit_code: None,
                            http_status: Some(status.as_u16()),
                            bytes_transferred: 0,
                        })
                    }
                    ApiDialect::DaytonaV2 => {
                        let url = format!("{base}/api/v2/toolbox/{sandbox_id}/processes");
                        let mut payload = json!({ "kind": "session" });
                        if let Some(c) = cwd {
                            payload["cwd"] = Value::String(c.clone());
                        }
                        if !env.is_empty() {
                            payload["env"] = json!(env);
                        }
                        let resp = self
                            .http
                            .post(&url)
                            .headers(self.auth_headers())
                            .json(&payload)
                            .send()
                            .await
                            .map_err(|e| ApiCallError::transport("session", &e))?;
                        let status = resp.status();
                        let body = resp.text().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(ApiCallError::http("session", status, &body));
                        }
                        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let remote_id = parsed
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or(session_id)
                            .to_string();
                        session_map.insert(session_id.clone(), remote_id);
                        Ok(StepExecResult {
                            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                            exit_code: None,
                            http_status: Some(status.as_u16()),
                            bytes_transferred: 0,
                        })
                    }
                    ApiDialect::E2b => {
                        // Stateless REST exec dialect: record session logically as a no-op.
                        session_map.insert(session_id.clone(), session_id.clone());
                        Ok(StepExecResult {
                            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                            exit_code: None,
                            http_status: Some(200),
                            bytes_transferred: 0,
                        })
                    }
                }
            }
            StepKind::SessionDelete { session_id } => {
                let remote_id = session_map
                    .remove(session_id)
                    .unwrap_or_else(|| session_id.clone());
                match self.api {
                    ApiDialect::DaytonaV0 => {
                        let url = format!(
                            "{base}/api/toolbox/{sandbox_id}/process/session/{}",
                            percent_encode(&remote_id)
                        );
                        let resp = self
                            .http
                            .delete(&url)
                            .headers(self.auth_headers())
                            .send()
                            .await
                            .map_err(|e| ApiCallError::transport("session", &e))?;
                        let status = resp.status();
                        let body = resp.text().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(ApiCallError::http("session", status, &body));
                        }
                        Ok(StepExecResult {
                            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                            exit_code: None,
                            http_status: Some(status.as_u16()),
                            bytes_transferred: 0,
                        })
                    }
                    ApiDialect::DaytonaV2 => {
                        let url = format!(
                            "{base}/api/v2/toolbox/{sandbox_id}/processes/{}",
                            percent_encode(&remote_id)
                        );
                        let resp = self
                            .http
                            .delete(&url)
                            .headers(self.auth_headers())
                            .send()
                            .await
                            .map_err(|e| ApiCallError::transport("session", &e))?;
                        let status = resp.status();
                        let body = resp.text().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(ApiCallError::http("session", status, &body));
                        }
                        Ok(StepExecResult {
                            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                            exit_code: None,
                            http_status: Some(status.as_u16()),
                            bytes_transferred: 0,
                        })
                    }
                    ApiDialect::E2b => Ok(StepExecResult {
                        duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                        exit_code: None,
                        http_status: Some(200),
                        bytes_transferred: 0,
                    }),
                }
            }
            StepKind::Exec {
                command,
                session_id,
                cwd,
                env,
                timeout_secs,
            } => {
                self.exec_command(
                    base,
                    sandbox_id,
                    command,
                    session_id.as_deref(),
                    cwd.as_deref(),
                    env,
                    *timeout_secs,
                    session_map,
                    start,
                )
                .await
            }
            StepKind::FileUpload {
                path,
                content_base64,
                content_utf8,
            } => {
                let data = decode_upload_bytes(content_base64.as_deref(), content_utf8.as_deref())
                    .map_err(|e| ApiCallError::custom("file", "invalid_upload", e.to_string()))?;
                let bytes_len = data.len();
                match self.api {
                    ApiDialect::DaytonaV0 => {
                        let url = format!("{base}/api/toolbox/{sandbox_id}/files/bulk-upload");
                        let (ct, body) = encode_multipart(&[
                            MultipartPart {
                                name: "files[0].path",
                                filename: None,
                                content_type: None,
                                data: path.as_bytes(),
                            },
                            MultipartPart {
                                name: "files[0].file",
                                filename: Some("upload.bin"),
                                content_type: Some("application/octet-stream"),
                                data: &data,
                            },
                        ]);
                        let mut headers = self.auth_headers();
                        if let Ok(v) = HeaderValue::from_str(&ct) {
                            headers.insert(CONTENT_TYPE, v);
                        }
                        let resp = self
                            .http
                            .post(&url)
                            .headers(headers)
                            .body(body)
                            .send()
                            .await
                            .map_err(|e| ApiCallError::transport("file", &e))?;
                        let status = resp.status();
                        let text = resp.text().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(ApiCallError::http("file", status, &text));
                        }
                        Ok(StepExecResult {
                            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                            exit_code: None,
                            http_status: Some(status.as_u16()),
                            bytes_transferred: bytes_len,
                        })
                    }
                    ApiDialect::DaytonaV2 => {
                        let url = format!(
                            "{base}/api/v2/toolbox/{sandbox_id}/files/upload?path={}",
                            percent_encode(path)
                        );
                        let (ct, body) = encode_multipart(&[MultipartPart {
                            name: "file",
                            filename: Some("upload.bin"),
                            content_type: Some("application/octet-stream"),
                            data: &data,
                        }]);
                        let mut headers = self.auth_headers();
                        if let Ok(v) = HeaderValue::from_str(&ct) {
                            headers.insert(CONTENT_TYPE, v);
                        }
                        let resp = self
                            .http
                            .post(&url)
                            .headers(headers)
                            .body(body)
                            .send()
                            .await
                            .map_err(|e| ApiCallError::transport("file", &e))?;
                        let status = resp.status();
                        let text = resp.text().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(ApiCallError::http("file", status, &text));
                        }
                        Ok(StepExecResult {
                            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                            exit_code: None,
                            http_status: Some(status.as_u16()),
                            bytes_transferred: bytes_len,
                        })
                    }
                    ApiDialect::E2b => {
                        // E2B REST exec fallback: decode base64 into target path.
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
                        let quoted_path = sh_quote(path);
                        let cmd = format!(
                            "mkdir -p \"$(dirname {quoted_path})\" && printf '%s' '{b64}' | base64 -d > {quoted_path}"
                        );
                        let mut res = self
                            .exec_command(
                                base,
                                sandbox_id,
                                &cmd,
                                None,
                                None,
                                &BTreeMap::new(),
                                Some(30),
                                session_map,
                                start,
                            )
                            .await
                            .map_err(|mut e| {
                                e.phase = "file";
                                e
                            })?;
                        if res.exit_code != Some(0) {
                            return Err(ApiCallError::custom(
                                "file",
                                "upload_exec_failed",
                                format!("base64 upload exited {:?}", res.exit_code),
                            ));
                        }
                        res.bytes_transferred = bytes_len;
                        res.exit_code = None;
                        Ok(res)
                    }
                }
            }
            StepKind::FileDownload {
                path,
                expected_sha256,
            } => {
                let bytes = match self.api {
                    ApiDialect::DaytonaV0 | ApiDialect::DaytonaV2 => {
                        let prefix = if self.api == ApiDialect::DaytonaV0 {
                            "/api/toolbox"
                        } else {
                            "/api/v2/toolbox"
                        };
                        let url = format!(
                            "{base}{prefix}/{sandbox_id}/files/download?path={}",
                            percent_encode(path)
                        );
                        let resp = self
                            .http
                            .get(&url)
                            .headers(self.auth_headers())
                            .send()
                            .await
                            .map_err(|e| ApiCallError::transport("file", &e))?;
                        let status = resp.status();
                        if !status.is_success() {
                            let text = resp.text().await.unwrap_or_default();
                            return Err(ApiCallError::http("file", status, &text));
                        }
                        resp.bytes()
                            .await
                            .map_err(|e| ApiCallError::transport("file", &e))?
                            .to_vec()
                    }
                    ApiDialect::E2b => {
                        let url = format!("{base}/sandboxes/{sandbox_id}/exec");
                        let cmd = format!("base64 {} | tr -d '\\r\\n'", sh_quote(path));
                        let resp = self
                            .http
                            .post(&url)
                            .headers(self.auth_headers())
                            .json(&json!({ "cmd": cmd, "timeout_secs": 30 }))
                            .send()
                            .await
                            .map_err(|e| ApiCallError::transport("file", &e))?;
                        let status = resp.status();
                        let text = resp.text().await.unwrap_or_default();
                        if !status.is_success() {
                            return Err(ApiCallError::http("file", status, &text));
                        }
                        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                        if parsed.get("exit_code").and_then(Value::as_i64) != Some(0) {
                            return Err(ApiCallError::custom(
                                "file",
                                "download_exec_failed",
                                format!("download failed for {path}"),
                            ));
                        }
                        let b64 = parsed
                            .get("stdout")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        base64::engine::general_purpose::STANDARD
                            .decode(b64)
                            .map_err(|e| {
                                ApiCallError::custom("file", "invalid_download_b64", e.to_string())
                            })?
                    }
                };
                if let Some(expected) = expected_sha256 {
                    let got = sha256_hex(&bytes);
                    if !got.eq_ignore_ascii_case(expected) {
                        return Err(ApiCallError::custom(
                            "file",
                            "sha256_mismatch",
                            format!("download {path}: expected sha256 {expected}, got {got}"),
                        ));
                    }
                }
                Ok(StepExecResult {
                    duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                    exit_code: None,
                    http_status: Some(200),
                    bytes_transferred: bytes.len(),
                })
            }
            StepKind::Stop => {
                let url = match self.api {
                    ApiDialect::DaytonaV0 => format!("{base}/api/sandbox/{sandbox_id}/stop"),
                    ApiDialect::DaytonaV2 => format!("{base}/api/v2/sandboxes/{sandbox_id}/stop"),
                    ApiDialect::E2b => format!("{base}/sandboxes/{sandbox_id}/pause"),
                };
                let resp = self
                    .http
                    .post(&url)
                    .headers(self.auth_headers())
                    .send()
                    .await
                    .map_err(|e| ApiCallError::transport("stop", &e))?;
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    return Err(ApiCallError::http("stop", status, &text));
                }
                Ok(StepExecResult {
                    duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                    exit_code: None,
                    http_status: Some(status.as_u16()),
                    bytes_transferred: 0,
                })
            }
            StepKind::Start => {
                let url = match self.api {
                    ApiDialect::DaytonaV0 => format!("{base}/api/sandbox/{sandbox_id}/start"),
                    ApiDialect::DaytonaV2 => format!("{base}/api/v2/sandboxes/{sandbox_id}/start"),
                    ApiDialect::E2b => format!("{base}/sandboxes/{sandbox_id}/resume"),
                };
                let resp = self
                    .http
                    .post(&url)
                    .headers(self.auth_headers())
                    .send()
                    .await
                    .map_err(|e| ApiCallError::transport("start", &e))?;
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    return Err(ApiCallError::http("start", status, &text));
                }
                Ok(StepExecResult {
                    duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                    exit_code: None,
                    http_status: Some(status.as_u16()),
                    bytes_transferred: 0,
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn exec_command(
        &self,
        base: &str,
        sandbox_id: &str,
        command: &str,
        session_id: Option<&str>,
        cwd: Option<&str>,
        env: &BTreeMap<String, String>,
        timeout_secs: Option<u64>,
        session_map: &BTreeMap<String, String>,
        start: Instant,
    ) -> std::result::Result<StepExecResult, ApiCallError> {
        match self.api {
            ApiDialect::DaytonaV0 => {
                if let Some(sid) = session_id {
                    let remote = session_map.get(sid).map_or(sid, String::as_str);
                    let url = format!(
                        "{base}/api/toolbox/{sandbox_id}/process/session/{}/exec",
                        percent_encode(remote)
                    );
                    let resp = self
                        .http
                        .post(&url)
                        .headers(self.auth_headers())
                        .json(&json!({ "command": command, "runAsync": false }))
                        .send()
                        .await
                        .map_err(|e| ApiCallError::transport("exec", &e))?;
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    if !status.is_success() {
                        return Err(ApiCallError::http("exec", status, &text));
                    }
                    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let exit_code = parsed
                        .get("exitCode")
                        .and_then(Value::as_i64)
                        .map(|c| c as i32);
                    Ok(StepExecResult {
                        duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                        exit_code,
                        http_status: Some(status.as_u16()),
                        bytes_transferred: text.len(),
                    })
                } else {
                    let url = format!("{base}/api/toolbox/{sandbox_id}/process/execute");
                    let mut payload = json!({ "command": command });
                    if let Some(c) = cwd {
                        payload["cwd"] = Value::String(c.to_string());
                    }
                    if !env.is_empty() {
                        payload["envs"] = json!(env);
                    }
                    if let Some(t) = timeout_secs {
                        payload["timeout"] = json!(t);
                    }
                    let resp = self
                        .http
                        .post(&url)
                        .headers(self.auth_headers())
                        .json(&payload)
                        .send()
                        .await
                        .map_err(|e| ApiCallError::transport("exec", &e))?;
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    if !status.is_success() {
                        return Err(ApiCallError::http("exec", status, &text));
                    }
                    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let exit_code = parsed
                        .get("exitCode")
                        .and_then(Value::as_i64)
                        .map(|c| c as i32);
                    Ok(StepExecResult {
                        duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                        exit_code,
                        http_status: Some(status.as_u16()),
                        bytes_transferred: text.len(),
                    })
                }
            }
            ApiDialect::DaytonaV2 => {
                let wait_ms = timeout_secs.unwrap_or(30).saturating_mul(1000).min(60_000);
                let url = format!(
                    "{base}/api/v2/toolbox/{sandbox_id}/processes?waitMs={wait_ms}&logs=text"
                );
                let mut payload = json!({
                    "kind": "exec",
                    "shellCommand": command,
                });
                if let Some(sid) = session_id {
                    let remote = session_map.get(sid).map_or(sid, String::as_str);
                    payload["sessionId"] = Value::String(remote.to_string());
                }
                if let Some(c) = cwd {
                    payload["cwd"] = Value::String(c.to_string());
                }
                if !env.is_empty() {
                    payload["env"] = json!(env);
                }
                if let Some(t) = timeout_secs {
                    payload["timeoutMs"] = json!(t.saturating_mul(1000));
                }
                let resp = self
                    .http
                    .post(&url)
                    .headers(self.auth_headers())
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| ApiCallError::transport("exec", &e))?;
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    return Err(ApiCallError::http("exec", status, &text));
                }
                let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                let mut exit_code = parsed
                    .get("exitCode")
                    .and_then(Value::as_i64)
                    .map(|c| c as i32);

                // Poll `/wait` if the process is still running past HOLD_MAX.
                if exit_code.is_none()
                    && parsed.get("state").and_then(Value::as_str) == Some("running")
                {
                    if let Some(pid) = parsed.get("id").and_then(Value::as_str) {
                        let poll_deadline = Instant::now()
                            + Duration::from_secs(timeout_secs.unwrap_or(60).max(30));
                        while Instant::now() < poll_deadline {
                            let wait_url = format!(
                                "{base}/api/v2/toolbox/{sandbox_id}/processes/{}/wait?timeoutMs=30000",
                                percent_encode(pid)
                            );
                            let wresp = self
                                .http
                                .get(&wait_url)
                                .headers(self.auth_headers())
                                .send()
                                .await
                                .map_err(|e| ApiCallError::transport("exec", &e))?;
                            let wstatus = wresp.status();
                            let wtext = wresp.text().await.unwrap_or_default();
                            if !wstatus.is_success() {
                                return Err(ApiCallError::http("exec", wstatus, &wtext));
                            }
                            let wp: Value = serde_json::from_str(&wtext).unwrap_or(Value::Null);
                            if let Some(code) = wp.get("exitCode").and_then(Value::as_i64) {
                                exit_code = Some(code as i32);
                                break;
                            }
                        }
                    }
                }

                Ok(StepExecResult {
                    duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                    exit_code,
                    http_status: Some(status.as_u16()),
                    bytes_transferred: text.len(),
                })
            }
            ApiDialect::E2b => {
                let url = format!("{base}/sandboxes/{sandbox_id}/exec");
                let full_cmd = compose_e2b_shell_cmd(command, cwd, env);
                let mut payload = json!({ "cmd": full_cmd });
                if let Some(t) = timeout_secs {
                    payload["timeout_secs"] = json!(t);
                }
                let resp = self
                    .http
                    .post(&url)
                    .headers(self.auth_headers())
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| ApiCallError::transport("exec", &e))?;
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    return Err(ApiCallError::http("exec", status, &text));
                }
                let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                let exit_code = if parsed.get("timed_out").and_then(Value::as_bool) == Some(true) {
                    Some(124)
                } else {
                    parsed
                        .get("exit_code")
                        .and_then(Value::as_i64)
                        .map(|c| c as i32)
                };
                Ok(StepExecResult {
                    duration_ms: start.elapsed().as_secs_f64() * 1000.0,
                    exit_code,
                    http_status: Some(status.as_u16()),
                    bytes_transferred: text.len(),
                })
            }
        }
    }

    /// Delete a sandbox (`DELETE` endpoint matching the configured dialect).
    pub async fn delete_sandbox(
        &self,
        endpoint_index: usize,
        sandbox_id: &str,
    ) -> std::result::Result<f64, ApiCallError> {
        let base = self.endpoint(endpoint_index);
        let url = match self.api {
            ApiDialect::DaytonaV0 => format!("{base}/api/sandbox/{sandbox_id}"),
            ApiDialect::DaytonaV2 => format!("{base}/api/v2/sandboxes/{sandbox_id}"),
            ApiDialect::E2b => format!("{base}/sandboxes/{sandbox_id}"),
        };
        let start = Instant::now();
        let resp = self
            .http
            .delete(&url)
            .headers(self.auth_headers())
            .send()
            .await
            .map_err(|e| ApiCallError::transport("delete", &e))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            return Err(ApiCallError::http("delete", status, &text));
        }
        Ok(start.elapsed().as_secs_f64() * 1000.0)
    }

    /// Export a live IronHypervisor sandbox's command history (`GET /sandboxes/{id}` +
    /// `GET /sandboxes/{id}/commands`) into a replayable [`Episode`].
    pub async fn export_from_sandbox(&self, sandbox_id: &str) -> Result<Episode> {
        let base = self.endpoint(0);
        let headers = self.auth_headers();

        // Metadata is best-effort (some minimal nodes only serve history).
        let mut spec = SandboxSpec::default();
        let meta_url = format!("{base}/sandboxes/{sandbox_id}");
        if let Ok(resp) = self
            .http
            .get(&meta_url)
            .headers(headers.clone())
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(tpl) = v.get("templateID").and_then(Value::as_str) {
                        spec.template = tpl.to_string();
                    }
                    if let Some(cpus) = v.get("cpuCount").and_then(Value::as_u64) {
                        spec.cpus = (cpus as u32).max(1);
                    }
                    if let Some(mem) = v.get("memoryMB").and_then(Value::as_u64) {
                        spec.memory_mb = (mem as u32).max(1);
                    }
                    if let Some(meta) = v.get("metadata").and_then(Value::as_object) {
                        for (k, mv) in meta {
                            if let Some(s) = mv.as_str() {
                                spec.labels.insert(k.clone(), s.to_string());
                            }
                        }
                    }
                }
            }
        }

        let hist_url = format!("{base}/sandboxes/{sandbox_id}/commands");
        let resp = self
            .http
            .get(&hist_url)
            .headers(headers)
            .send()
            .await
            .with_context(|| format!("GET {hist_url}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "GET {hist_url} failed with HTTP {}: {}",
                status.as_u16(),
                truncate_str(&redact_text(&text), 200)
            );
        }
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| anyhow!("invalid JSON from {hist_url}: {e}"))?;
        let commands = parsed
            .get("commands")
            .and_then(Value::as_array)
            .or_else(|| parsed.as_array())
            .ok_or_else(|| anyhow!("history response missing commands array"))?;

        let mut steps = Vec::with_capacity(commands.len());
        let mut prev_started_ms: Option<u64> = None;
        for (idx, item) in commands.iter().enumerate() {
            let cmd = item.get("cmd").and_then(Value::as_str).unwrap_or_default();
            if cmd.is_empty() {
                continue;
            }
            let started = item.get("startedAt").and_then(Value::as_u64);
            let ended = item.get("endedAt").and_then(Value::as_u64);
            let delay_ms = match (prev_started_ms, started) {
                (Some(prev), Some(cur)) => cur.saturating_sub(prev),
                _ => 0,
            };
            if let Some(s) = started {
                prev_started_ms = Some(s);
            }
            let duration_ms = match (started, ended) {
                (Some(s), Some(e)) => Some(e.saturating_sub(s) as f64),
                _ => None,
            };
            let exit_code = item
                .get("exitCode")
                .and_then(Value::as_i64)
                .map(|c| c as i32);
            let cwd = item.get("cwd").and_then(Value::as_str).map(str::to_string);
            steps.push(Step {
                seq: (idx + 1) as u32,
                delay_ms,
                kind: StepKind::Exec {
                    command: redact_text(cmd),
                    session_id: None,
                    cwd,
                    env: BTreeMap::new(),
                    timeout_secs: Some(60),
                },
                recorded_exit_code: exit_code,
                recorded_duration_ms: duration_ms,
            });
        }
        spec.env = redact_env(&spec.env);

        Ok(Episode {
            schema_version: EPISODE_SCHEMA_VERSION,
            episode_id: format!("sandbox-{sandbox_id}"),
            recorded_at: Some(chrono::Utc::now().to_rfc3339()),
            source_api: self.api,
            sandbox: spec,
            steps,
        })
    }
}

struct MultipartPart<'a> {
    name: &'a str,
    filename: Option<&'a str>,
    content_type: Option<&'a str>,
    data: &'a [u8],
}

fn encode_multipart(parts: &[MultipartPart<'_>]) -> (String, Vec<u8>) {
    let boundary = format!("----hv2replay{}", uuid::Uuid::new_v4().simple());
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(b"--");
        out.extend_from_slice(boundary.as_bytes());
        out.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        out.extend_from_slice(part.name.as_bytes());
        out.push(b'"');
        if let Some(fname) = part.filename {
            out.extend_from_slice(b"; filename=\"");
            out.extend_from_slice(fname.as_bytes());
            out.push(b'"');
        }
        out.extend_from_slice(b"\r\n");
        if let Some(ct) = part.content_type {
            out.extend_from_slice(b"Content-Type: ");
            out.extend_from_slice(ct.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(part.data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"--\r\n");
    (format!("multipart/form-data; boundary={boundary}"), out)
}

fn compose_e2b_shell_cmd(
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
) -> String {
    let mut prefix = String::new();
    for (k, v) in env {
        if k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !k.is_empty() {
            prefix.push_str("export ");
            prefix.push_str(k);
            prefix.push('=');
            prefix.push_str(&sh_quote(v));
            prefix.push_str("; ");
        }
    }
    if let Some(dir) = cwd {
        prefix.push_str("cd ");
        prefix.push_str(&sh_quote(dir));
        prefix.push_str(" && ");
    }
    if prefix.is_empty() {
        command.to_string()
    } else {
        format!("{prefix}{command}")
    }
}

fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn percent_encode(input: &str) -> String {
    form_urlencoded::byte_serialize(input.as_bytes()).collect()
}

fn extract_sandbox_id(val: &Value) -> Option<String> {
    val.get("sandboxID")
        .or_else(|| val.get("id"))
        .or_else(|| val.get("sandbox_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_queue_ticket(headers: &HeaderMap, body: &str) -> Option<String> {
    if let Some(v) = headers
        .get(QUEUE_TICKET_HEADER)
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(v.to_string());
    }
    let parsed: Value = serde_json::from_str(body).ok()?;
    parsed
        .get("queueTicket")
        .or_else(|| parsed.get("queue_ticket"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|secs| secs.saturating_mul(1000))
}

fn truncate_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}
