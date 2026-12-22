//! Daytona's API, as the official `daytona` Python SDK speaks it: what a
//! node and the control plane share to serve it.
//!
//! The SDK has two protocols. 0.x (`DAYTONA_API_URL=<base>/api`) has a main
//! API under `/api/sandbox` and a per-sandbox toolbox under
//! `<toolboxProxyUrl>/<id>/...`; 2.x (`DAYTONA_V2_API_URL=<base>/api/v2`) has
//! `/api/v2/sandboxes`, `/api/v2/images`, and a toolbox with `/processes` and
//! `/files`. A Daytona sandbox is an IronHypervisor sandbox: its labels are the
//! sandbox's metadata, its env vars the sandbox's `envVars` (applied to every
//! command by the guest agent), its "stop" a pause, which keeps processes as
//! well as files, and its "start" a resume.
//!
//! This module holds what does not need a guest: turning a create request
//! into an IronHypervisor create, a [`SandboxRecord`] into each protocol's
//! sandbox, the two error envelopes, the shell wrapper that makes separate
//! commands behave as one persistent shell ([`session_script`]), and the
//! multipart bodies the file calls use.
//!
//! The protocol mapping follows open-daytona's compatibility layers
//! (`gateway/daytona_compat.py`, `gateway/daytona_v2.py`, Copyright 2026
//! Zhifei Li, Apache License 2.0, <https://github.com/andylizf/open-daytona>),
//! whose responses were checked against the unmodified SDK 0.234.0 and
//! 2.3.0. See `THIRD_PARTY_NOTICES.md`. Not affiliated with or endorsed by
//! Daytona Platforms, Inc.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::model::SandboxRecord;

/// Forward UTF-8 terminal input and return the guest agent's merged PTY stream.
pub async fn pty_socket<F>(
    mut socket: axum::extract::ws::WebSocket,
    mut exchange: impl FnMut(String) -> F,
) where
    F: std::future::Future<Output = Result<Value, ApiError>>,
{
    use axum::extract::ws::{CloseFrame, Message};
    let mut connected = false;
    let mut input = String::new();
    let (code, reason) = loop {
        let output = match exchange(input).await {
            Ok(value) => value,
            Err(e) => {
                break (
                    1011,
                    json!({"error": e.message.chars().take(16).collect::<String>()}),
                )
            }
        };
        if !connected {
            let ready = json!({"type":"control","status":"connected"});
            if socket
                .send(Message::Text(ready.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
            connected = true;
        }
        if let Some(text) = output["output"].as_str().filter(|s| !s.is_empty()) {
            if socket
                .send(Message::Binary(text.as_bytes().to_vec().into()))
                .await
                .is_err()
            {
                return;
            }
        }
        if let Some(exit) = output["exitCode"].as_i64() {
            break (1000, json!({"exitCode":exit}));
        }
        input = match tokio::time::timeout(std::time::Duration::from_millis(100), socket.recv())
            .await
        {
            Err(_) | Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => String::new(),
            Ok(Some(Ok(Message::Binary(bytes)))) => match String::from_utf8(bytes.to_vec()) {
                Ok(text) => text,
                Err(_) => break (1007, json!({"error":"expected UTF-8"})),
            },
            Ok(Some(Ok(Message::Text(text)))) => text.to_string(),
            _ => return,
        };
    };
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.to_string().into(),
        })))
        .await;
}

/// Serve one SDK interpreter request. The node executes it directly and
/// the control plane relays the same JSON to the sandbox's node.
pub async fn interpreter_socket<F>(
    mut socket: axum::extract::ws::WebSocket,
    execute: impl FnOnce(Value) -> F,
) where
    F: std::future::Future<Output = Result<Value, ApiError>>,
{
    use axum::extract::ws::{CloseFrame, Message};
    let Ok(Some(Ok(frame))) =
        tokio::time::timeout(std::time::Duration::from_secs(30), socket.recv()).await
    else {
        return;
    };
    let result = match serde_json::from_slice::<Value>(&frame.into_data()) {
        Ok(body) if body["code"].is_string() => execute(body).await,
        _ => Err(ApiError::new(400, "expected a code string")),
    };
    let (code, reason) = match result {
        Ok(Value::Array(frames)) => {
            for frame in frames {
                if socket
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            (1000, String::new())
        }
        Err(e) => (
            if e.status == 408 { 4008 } else { 1011 },
            e.message.chars().take(30).collect(),
        ),
        _ => (1011, "invalid interpreter response".into()),
    };
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

/// Metadata key holding the name a create gave; hidden from labels.
pub const NAME_KEY: &str = "daytona.name";
/// Metadata key holding the image or snapshot a sandbox was made from.
pub const SOURCE_KEY: &str = "daytona.source";
/// Metadata key holding the disk a sandbox may write, in GiB, where its
/// node holds it to one; without it a sandbox reports no disk, its root
/// file system being in the guest's memory.
pub const DISK_KEY: &str = "daytona.disk";
/// Metadata keys a Daytona client never sees among its labels.
pub const HIDDEN_KEYS: [&str; 3] = [NAME_KEY, SOURCE_KEY, DISK_KEY];

/// Longest a sandbox lives: Daytona has no lifetime, so a Daytona sandbox
/// gets the node's longest, and pauses rather than ends when it runs out.
pub const LIFETIME_SECS: u64 = 24 * 60 * 60;
/// Daytona's default auto-stop, in minutes of inactivity.
pub const DEFAULT_AUTO_STOP_MINUTES: u64 = 15;
/// Where a session's shell state is kept in the guest.
pub const SESSION_DIR: &str = "/tmp/.ih-daytona/sessions";

/// A refusal, with the HTTP status and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    /// The 0.x envelope.
    #[must_use]
    pub fn v0(&self) -> Value {
        json!({ "statusCode": self.status, "message": self.message, "error": self.message })
    }

    /// The 2.x envelope.
    #[must_use]
    pub fn v2(&self) -> Value {
        let code = match self.status {
            400 => "BAD_REQUEST",
            401 => "UNAUTHORIZED",
            403 => "FORBIDDEN",
            404 => "NOT_FOUND",
            409 => "CONFLICT",
            413 => "PAYLOAD_TOO_LARGE",
            422 => "UNPROCESSABLE_ENTITY",
            501 => "NOT_IMPLEMENTED",
            503 => "SERVICE_UNAVAILABLE",
            507 => "INSUFFICIENT_STORAGE",
            _ => "INTERNAL_SERVER_ERROR",
        };
        json!({ "code": code, "message": self.message, "source": "ironhypervisor" })
    }
}

/// What a sandbox is made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A snapshot name: a template here if one has that id or alias, else
    /// taken as an image reference.
    Snapshot(String),
    /// A registry image reference.
    Image(String),
    /// A Dockerfile to build, with optional uploaded context IDs/hashes.
    Dockerfile {
        content: String,
        contexts: Vec<String>,
    },
    /// An image a 2.x client built through `POST /images` (`img_...`).
    Built(String),
}

/// A Daytona create, as an IronHypervisor one.
#[derive(Debug, Clone, PartialEq)]
pub struct CreatePlan {
    pub source: Source,
    /// E2B's `NewSandbox`, without `templateID`, which the caller fills in
    /// once `source` is a template.
    pub sandbox: Value,
}

fn int(body: &Value, key: &str) -> Option<u64> {
    match body.get(key)? {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f.ceil() as u64)),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Strictly parse an optional positive CPU count so negative, zero, fractional,
/// or wrong-type values return `400` instead of silently falling back to defaults.
fn optional_positive_cpu(body: &Value, key: &str) -> Result<Option<u64>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let valid = n.as_u64().or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f > 0.0 && *f <= 1024.0)
                    .map(|f| f.ceil() as u64)
            });
            match valid {
                Some(v) if v > 0 => Ok(Some(v)),
                _ => Err(ApiError::new(
                    400,
                    format!("{key} must be a positive number"),
                )),
            }
        }
        Some(Value::String(s)) => match s.trim().parse::<u64>() {
            Ok(v) if v > 0 => Ok(Some(v)),
            _ => Err(ApiError::new(
                400,
                format!("{key} must be a positive number"),
            )),
        },
        Some(_) => Err(ApiError::new(
            400,
            format!("{key} must be a positive number"),
        )),
    }
}

fn string_map(body: &Value, key: &str) -> Result<BTreeMap<String, String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| match v {
                Value::String(s) => Ok((k.clone(), s.clone())),
                other => Ok((k.clone(), other.to_string())),
            })
            .collect(),
        Some(_) => Err(ApiError::new(400, format!("{key} must be an object"))),
    }
}

fn create_labels(body: &Value) -> Result<BTreeMap<String, String>, ApiError> {
    let labels = string_map(body, "labels")?;
    if let Some(key) = labels.keys().find(|key| key.starts_with("daytona.")) {
        return Err(ApiError::new(
            400,
            format!("label {key}: daytona.* is reserved"),
        ));
    }
    Ok(labels)
}

fn refuse_unsupported(body: &Value, fields: &[&str]) -> Result<(), ApiError> {
    for field in fields {
        let given = match body.get(*field) {
            None | Some(Value::Null) => false,
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(o)) => !o.is_empty(),
            Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f > 0.0),
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => !s.is_empty(),
        };
        if given {
            return Err(ApiError::new(
                400,
                format!("{field} are not supported by IronHypervisor's Daytona API"),
            ));
        }
    }
    Ok(())
}

/// The E2B create both protocols share.
fn new_sandbox(
    cpu: Option<u64>,
    memory_mb: Option<u64>,
    env: BTreeMap<String, String>,
    mut labels: BTreeMap<String, String>,
    name: Option<&str>,
    source: &str,
    block_all: bool,
    idle_secs: Option<u64>,
) -> Value {
    if let Some(name) = name.filter(|n| !n.is_empty()) {
        labels.insert(NAME_KEY.into(), name.into());
    }
    labels.insert(SOURCE_KEY.into(), source.into());
    let mut sandbox = json!({
        "timeout": LIFETIME_SECS,
        // A Daytona sandbox stopped by time keeps its files: here it pauses,
        // which keeps its processes too.
        "autoPause": true,
        "metadata": labels,
        "envVars": env,
    });
    let object = sandbox.as_object_mut().expect("an object");
    if block_all {
        // Otherwise the node's own egress policy decides, as for any
        // sandbox; asking for the internet on a node with no network
        // would be refused.
        object.insert("allow_internet_access".into(), json!(false));
    }
    if let Some(cpu) = cpu {
        object.insert("cpuCount".into(), json!(cpu.max(1)));
    }
    if let Some(mb) = memory_mb {
        object.insert("memoryMB".into(), json!(mb.max(128)));
    }
    if let Some(idle) = idle_secs {
        object.insert("idleTimeout".into(), json!(idle));
    }
    sandbox
}

/// The template a 0.x create that names neither an image nor a snapshot
/// gets, as Daytona gives its default snapshot: the one an E2B create with
/// no `templateID` gets too. `CreateSandboxFromSnapshotParams(language=...)`,
/// the SDK's commonest create, sends no snapshot.
pub const DEFAULT_SNAPSHOT: &str = "base";

/// Most build context hashes one 0.x create may attach.
const MAX_CREATE_CONTEXTS: usize = 64;

/// A 0.x `POST /api/sandbox` body as an IronHypervisor create.
///
/// # Errors
///
/// A GPU, volumes, invalid `buildInfo.contextHashes`, or `contextHashes`
/// without `dockerfileContent`.
pub fn plan_v0(body: &Value) -> Result<CreatePlan, ApiError> {
    refuse_unsupported(body, &["gpu", "volumes"])?;
    let build = body.get("buildInfo").cloned().unwrap_or(Value::Null);
    let contexts: Vec<String> = match build.get("contextHashes") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > MAX_CREATE_CONTEXTS {
                return Err(ApiError::new(
                    400,
                    format!("at most {MAX_CREATE_CONTEXTS} build contextHashes are supported"),
                ));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let hash = item
                    .as_str()
                    .ok_or_else(|| ApiError::new(400, "buildInfo.contextHashes must be strings"))?;
                crate::daytona_contexts::validate_context_id(hash)?;
                out.push(hash.to_string());
            }
            out
        }
        Some(_) => {
            return Err(ApiError::new(
                400,
                "buildInfo.contextHashes must be an array of strings",
            ))
        }
    };
    let source = if let Some(dockerfile) = build
        .get("dockerfileContent")
        .and_then(Value::as_str)
        .filter(|d| !d.trim().is_empty())
    {
        Source::Dockerfile {
            content: dockerfile.to_string(),
            contexts,
        }
    } else if !contexts.is_empty() {
        return Err(ApiError::new(
            400,
            "buildInfo.contextHashes requires buildInfo.dockerfileContent",
        ));
    } else if let Some(snapshot) = body
        .get("snapshot")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Source::Snapshot(snapshot.to_string())
    } else {
        Source::Snapshot(DEFAULT_SNAPSHOT.to_string())
    };
    // autoStopInterval: minutes idle before it stops; 0 is never.
    let stop = int(body, "autoStopInterval").unwrap_or(DEFAULT_AUTO_STOP_MINUTES);
    let cpu = optional_positive_cpu(body, "cpu")?;
    let sandbox = new_sandbox(
        cpu,
        int(body, "memory").map(|gib| gib.saturating_mul(1024)),
        string_map(body, "env")?,
        create_labels(body)?,
        body.get("name").and_then(Value::as_str),
        &source_text(&source),
        body.get("networkBlockAll")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        (stop > 0).then(|| stop.saturating_mul(60)),
    );
    Ok(CreatePlan { source, sandbox })
}

/// A 2.x `POST /api/v2/sandboxes` body as an IronHypervisor create.
///
/// # Errors
///
/// Ports, volumes or secrets.
pub fn plan_v2(body: &Value) -> Result<CreatePlan, ApiError> {
    refuse_unsupported(body, &["ports", "volumes", "secrets"])?;
    let image = body
        .get("image")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("debian:bookworm-slim");
    let source = if image.starts_with("img_") {
        Source::Built(image.to_string())
    } else {
        Source::Image(image.to_string())
    };
    let memory_mib = int(body, "memory_mib").or_else(|| int(body, "memory_max_mib"));
    let cpu = match optional_positive_cpu(body, "cpu")? {
        Some(v) => Some(v),
        None => optional_positive_cpu(body, "cores_max")?,
    };
    let block_all = body
        .get("network_policy")
        .and_then(|p| p.get("block_all"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let idle = body
        .get("lifecycle_policy")
        .and_then(|l| int(l, "idle_expiry_seconds"));
    let mut labels = create_labels(body)?;
    let name = body.get("name").and_then(Value::as_str).map(str::to_string);
    if let Some(n) = &name {
        // 2.x shows a sandbox's name among its labels.
        labels.insert("name".into(), n.clone());
    }
    let sandbox = new_sandbox(
        cpu,
        memory_mib,
        string_map(body, "env")?,
        labels,
        name.as_deref(),
        &source_text(&source),
        block_all,
        idle,
    );
    Ok(CreatePlan { source, sandbox })
}

fn source_text(source: &Source) -> String {
    match source {
        Source::Snapshot(s) | Source::Image(s) | Source::Built(s) => s.clone(),
        Source::Dockerfile { content: d, .. } => {
            // The first FROM names it well enough for a listing.
            d.lines()
                .map(str::trim)
                .find_map(|l| {
                    let mut words = l.split_whitespace();
                    words
                        .next()
                        .filter(|w| w.eq_ignore_ascii_case("FROM"))
                        .and_then(|_| words.find(|w| !w.starts_with("--")))
                })
                .unwrap_or("dockerfile")
                .to_string()
        }
    }
}

/// The Dockerfile a source builds, if it is an image reference: one `FROM`.
#[must_use]
pub fn image_dockerfile(reference: &str) -> String {
    format!("FROM {reference}\n")
}

/// The id a 2.x `POST /images` gives a Dockerfile: the same text, the same id.
#[must_use]
pub fn image_id(dockerfile: &str) -> String {
    image_id_with_contexts(dockerfile, &[])
}

/// The id a 2.x `POST /images` gives a Dockerfile and its uploaded context
/// content digests: changing any local context file changes the id.
#[must_use]
pub fn image_id_with_contexts(dockerfile: &str, context_digests: &[String]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(dockerfile.as_bytes());
    for digest in context_digests {
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("img_{hex}")
}

fn labels_of(record: &SandboxRecord) -> Map<String, Value> {
    record
        .metadata
        .iter()
        .filter(|(k, _)| !HIDDEN_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect()
}

/// Whether a sandbox has every label in `wanted`.
#[must_use]
pub fn has_labels(record: &SandboxRecord, wanted: &BTreeMap<String, String>) -> bool {
    wanted
        .iter()
        .all(|(k, v)| record.metadata.get(k).is_some_and(|have| have == v))
}

/// The first 0.x SDK whose `list` reads a page with a cursor,
/// `{items, nextCursor}`, from `GET /api/sandbox` rather than an array.
const CURSOR_LIST_SDK: [u64; 3] = [0, 180, 0];

/// The most sandboxes one cursor page holds.
const CURSOR_PAGE_MAX: usize = 1000;

/// A 0.x `GET /api/sandbox` (or `/api/sandbox/paginated`) answer over
/// `items`, each a [`sandbox_v0`].
///
/// Three shapes, by who asks: `/paginated`, a page by number; a request
/// with `cursor` or `limit`, or from an SDK at 0.180.0 or later (its
/// `X-Daytona-SDK-Version`), a cursor page, the sandboxes in id order after
/// `cursor`, `limit` of them (100 by default), and `nextCursor` naming the
/// last one while more follow; anything else, an array of them all, as
/// older SDKs read it.
///
/// # Errors
///
/// A `limit` that is not a positive number.
pub fn list_v0_body(
    mut items: Vec<Value>,
    paginated_path: bool,
    query: Option<&str>,
    sdk_version: Option<&str>,
) -> Result<Value, ApiError> {
    if paginated_path {
        let total = items.len();
        return Ok(json!({ "items": items, "total": total, "page": 1, "totalPages": 1 }));
    }
    let params: BTreeMap<String, String> = query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    let cursor = params.get("cursor").filter(|c| !c.is_empty());
    let limit = params.get("limit");
    let paged = cursor.is_some()
        || limit.is_some()
        || sdk_version.is_some_and(|v| version_parts(v) >= CURSOR_LIST_SDK);
    if !paged {
        return Ok(Value::Array(items));
    }
    let limit = match limit {
        None => 100,
        Some(text) => text
            .parse::<usize>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or_else(|| ApiError::new(400, "limit must be a positive integer"))?
            .min(CURSOR_PAGE_MAX),
    };
    let id = |v: &Value| {
        v.get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    items.sort_by_key(|v| id(v));
    let after: Vec<Value> = items
        .into_iter()
        .filter(|v| cursor.is_none_or(|c| id(v).as_str() > c.as_str()))
        .collect();
    let more = after.len() > limit;
    let page: Vec<Value> = after.into_iter().take(limit).collect();
    let next = if more { page.last().map(id) } else { None };
    Ok(json!({ "items": page, "nextCursor": next }))
}

/// `"0.190.0"`, `"0.180.0-rc.1"` as `[0, 190, 0]`, `[0, 180, 0]`; a part that
/// is not a number counts as 0.
fn version_parts(version: &str) -> [u64; 3] {
    let mut out = [0; 3];
    for (slot, part) in out
        .iter_mut()
        .zip(version.trim().trim_start_matches('v').split('.'))
    {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        *slot = digits.parse().unwrap_or(0);
    }
    out
}

/// `PUT /api/sandbox/{id}/labels`: `{"labels": {...}}` replaces every
/// label `record` has, as Daytona's does; the answer is Daytona's
/// `SandboxLabels`. The keys it keeps for itself are not a client's to set.
///
/// # Errors
///
/// A body without a `labels` object of strings, or one naming a key under
/// `daytona.`.
pub fn replace_labels(record: &mut SandboxRecord, body: &Value) -> Result<Value, ApiError> {
    let labels = body
        .get("labels")
        .and_then(Value::as_object)
        .ok_or_else(|| ApiError::new(400, "give labels, an object of strings"))?;
    let mut new = BTreeMap::new();
    for (key, value) in labels {
        let value = value
            .as_str()
            .ok_or_else(|| ApiError::new(400, format!("label {key}: not a string")))?;
        if key.starts_with("daytona.") {
            return Err(ApiError::new(
                400,
                format!("label {key}: daytona.* is reserved"),
            ));
        }
        new.insert(key.clone(), value.to_string());
    }
    record
        .metadata
        .retain(|k, _| HIDDEN_KEYS.contains(&k.as_str()));
    record.metadata.extend(new);
    Ok(json!({ "labels": labels_of(record) }))
}

/// A template as Daytona's `SnapshotDto`: `cpu` cores and `memory_mb`, or
/// none for one still building or failed (`error`).
#[must_use]
pub fn snapshot_v0(
    name: &str,
    sizes: Option<(u32, u64)>,
    building: bool,
    error: Option<&str>,
    created_ms: u64,
) -> Value {
    let state = match (building, error) {
        (_, Some(_)) => "build_failed",
        (true, None) => "building",
        (false, None) => "active",
    };
    let (cpu, mem) = sizes.map_or((0, 0), |(c, m)| (c, m.div_ceil(1024)));
    json!({
        "id": name,
        "organizationId": "ironhypervisor",
        "general": true,
        "name": name,
        "imageName": name,
        "state": state,
        "size": Value::Null,
        "entrypoint": Value::Null,
        "cpu": cpu,
        "gpu": 0,
        "mem": mem,
        "disk": 0,
        "errorReason": error,
        "createdAt": v0_time(created_ms),
        "updatedAt": v0_time(created_ms),
        "lastUsedAt": Value::Null,
    })
}

/// A `GET /api/snapshots` page over `items` (each a [`snapshot_v0`]):
/// those whose name holds the `name` parameter, by name, page `page` (from
/// 1) of `limit` (100 by default).
///
/// # Errors
///
/// A `page` or `limit` that is not a positive number.
pub fn snapshots_page(mut items: Vec<Value>, query: Option<&str>) -> Result<Value, ApiError> {
    let params: BTreeMap<String, String> = query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    let positive = |key: &str, default: usize| -> Result<usize, ApiError> {
        params.get(key).map_or(Ok(default), |v| {
            v.parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| ApiError::new(400, format!("{key} must be a positive integer")))
        })
    };
    let page = positive("page", 1)?;
    let limit = positive("limit", 100)?.min(CURSOR_PAGE_MAX);
    if let Some(name) = params.get("name").filter(|n| !n.is_empty()) {
        items.retain(|i| {
            i["name"]
                .as_str()
                .is_some_and(|n| n.contains(name.as_str()))
        });
    }
    let key = |v: &Value| v["name"].as_str().unwrap_or_default().to_string();
    items.sort_by_key(key);
    let total = items.len();
    let pages = total.div_ceil(limit).max(1);
    let shown: Vec<Value> = items
        .into_iter()
        .skip((page - 1).saturating_mul(limit))
        .take(limit)
        .collect();
    Ok(json!({ "items": shown, "total": total, "page": page, "totalPages": pages }))
}

/// A volume as Daytona's `VolumeDto`.
#[must_use]
pub fn volume_v0(id: &str, name: &str, team: Option<&str>, created_ms: u64) -> Value {
    json!({
        "id": id,
        "name": name,
        "organizationId": team.unwrap_or("ironhypervisor"),
        "state": "ready",
        "createdAt": v0_time(created_ms),
        "updatedAt": v0_time(created_ms),
        "lastUsedAt": Value::Null,
        "errorReason": Value::Null,
    })
}

/// The `labels` query parameter (JSON), as a filter.
///
/// # Errors
///
/// If it is not a JSON object of strings.
pub fn labels_filter(query: Option<&str>) -> Result<BTreeMap<String, String>, ApiError> {
    match query.filter(|q| !q.is_empty()) {
        None => Ok(BTreeMap::new()),
        Some(text) => serde_json::from_str(text)
            .map_err(|_| ApiError::new(400, "labels must be a JSON object of strings")),
    }
}

/// The URL a client reached this server at, from the request: `Host`, or
/// a proxy's `X-Forwarded-Host` and `X-Forwarded-Proto`.
#[must_use]
pub fn base_url(headers: &axum::http::HeaderMap) -> String {
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(axum::http::header::HOST))
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("http");
    format!("{scheme}://{host}")
}

/// What a stage's `FROM` starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageBase {
    /// A registry image reference or an existing template name.
    Image(String),
    /// An earlier stage in [`Recipe::Stages::stages`], by compact index.
    Stage(usize),
}

/// One step in a compiled [`StagePlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageStep {
    pub kind: String,
    pub args: Vec<String>,
    /// Reads from the merged uploaded build context archive.
    pub from_context: bool,
    /// Reads from an earlier stage in [`Recipe::Stages::stages`] (`COPY --from`).
    pub from_stage: Option<usize>,
}

impl StageStep {
    /// Render this step into the node's build API JSON shape, attaching the
    /// appropriate `filesHash` and normalizing `COPY --from` source paths.
    #[must_use]
    pub fn to_json(&self, context_hash: Option<&str>, stage_hash: Option<&str>) -> Value {
        let mut args = self.args.clone();
        if stage_hash.is_some() {
            if let Some(source) = args.first_mut() {
                *source = source.trim_start_matches('/').to_string();
            }
        }
        let mut step = json!({ "type": self.kind, "args": args });
        if let Some(hash) = stage_hash {
            step["filesHash"] = json!(hash);
        } else if self.from_context {
            if let Some(hash) = context_hash {
                step["filesHash"] = json!(hash);
            }
        }
        step
    }
}

/// One reachable stage of a Dockerfile recipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagePlan {
    pub base: StageBase,
    pub steps: Vec<StageStep>,
}

/// What a Dockerfile asks to be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recipe {
    /// Only a `FROM`: the image, as it is.
    Image(String),
    /// One or more reachable stages (the last stage is the output image).
    Stages {
        stages: Vec<StagePlan>,
        uses_context: bool,
    },
}

impl Recipe {
    /// The template it is built into: [`image_template_name`] of the image,
    /// or of the owner, context digests, resolved stage bases, and steps, so
    /// one recipe is built once per owner and invalidated whenever local files
    /// in the build context change.
    #[must_use]
    pub fn template_name(&self, owner: Option<&str>, context_digests: &[String]) -> String {
        match self {
            Self::Image(image) => image_template_name(image),
            Self::Stages {
                stages,
                uses_context,
            } => {
                let mut key = format!("{}\n", owner.unwrap_or_default());
                if *uses_context {
                    key.push_str("ctx:");
                    for digest in context_digests {
                        key.push_str(digest);
                        key.push(',');
                    }
                    key.push('\n');
                }
                for (idx, stage) in stages.iter().enumerate() {
                    match &stage.base {
                        StageBase::Image(img) => {
                            key.push_str(&format!("stage {idx} from img:{img}\n"));
                        }
                        StageBase::Stage(prev) => {
                            key.push_str(&format!("stage {idx} from stage:{prev}\n"));
                        }
                    }
                    for step in &stage.steps {
                        key.push_str(&format!(
                            "{}:{:?}:ctx={}:from={:?}\n",
                            step.kind, step.args, step.from_context, step.from_stage
                        ));
                    }
                }
                image_template_name(&key)
            }
        }
    }

    /// A short human description of the recipe for logs and error messages.
    #[must_use]
    pub fn description(&self) -> String {
        match self {
            Self::Image(image) => image.clone(),
            Self::Stages { stages, .. } => {
                let first = stages.first().map_or("dockerfile", |s| match &s.base {
                    StageBase::Image(img) => img.as_str(),
                    StageBase::Stage(_) => "stage",
                });
                if stages.len() == 1 {
                    format!("the Dockerfile on {first}")
                } else {
                    format!("the {}-stage Dockerfile on {first}", stages.len())
                }
            }
        }
    }
}

/// What a Dockerfile asks to be built, without any uploaded build context.
///
/// # Errors
///
/// 400 for a Dockerfile the parser refuses, an invalid `COPY --from` stage
/// reference, or local `COPY`/`ADD` without an uploaded context.
pub fn recipe(dockerfile: &str) -> Result<Recipe, ApiError> {
    recipe_with_contexts(dockerfile, false)
}

/// What a Dockerfile asks to be built, read by the same parser as
/// `ih build` (`ih2_dockerfile`), resolving multi-stage `FROM` / `COPY --from`
/// references and pruning unreachable stages.
///
/// # Errors
///
/// 400 for a Dockerfile the parser refuses, an invalid `COPY --from` stage
/// reference, or local `COPY`/`ADD` when `has_contexts` is false.
/// Maximum Dockerfile size and stage count accepted by Daytona builds so
/// adversarial multi-stage inputs cannot cause quadratic parsing allocations.
pub const MAX_DOCKERFILE_BYTES: usize = 256 * 1024;
const MAX_DOCKERFILE_STAGES: usize = 64;

pub fn recipe_with_contexts(dockerfile: &str, has_contexts: bool) -> Result<Recipe, ApiError> {
    if dockerfile.len() > MAX_DOCKERFILE_BYTES {
        return Err(ApiError::new(
            400,
            format!("Dockerfile exceeds {MAX_DOCKERFILE_BYTES} byte limit"),
        ));
    }
    let from_count = dockerfile
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.len() >= 5
                && trimmed[..4].eq_ignore_ascii_case("FROM")
                && trimmed.as_bytes()[4].is_ascii_whitespace()
        })
        .count();
    if from_count > MAX_DOCKERFILE_STAGES {
        return Err(ApiError::new(
            400,
            format!("Dockerfile exceeds maximum of {MAX_DOCKERFILE_STAGES} stages"),
        ));
    }
    let plans = ih2_dockerfile::parse_stages(dockerfile, &BTreeMap::new())
        .map_err(|e| ApiError::new(400, format!("Dockerfile: {e}")))?;
    let last = plans.len() - 1;
    let mut reads: Vec<Vec<Option<usize>>> = Vec::with_capacity(plans.len());
    for (index, plan) in plans.iter().enumerate() {
        let mut row = Vec::with_capacity(plan.steps.len());
        for step in &plan.steps {
            let resolved = match &step.from_stage {
                Some(name) => {
                    let found = plans[..index]
                        .iter()
                        .position(|p| {
                            p.name
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(name))
                        })
                        .or_else(|| name.parse::<usize>().ok().filter(|n| *n < index));
                    let Some(stage_idx) = found else {
                        return Err(ApiError::new(
                            400,
                            format!(
                                "Dockerfile: COPY --from={name}: not an earlier stage \
                                 (copying from an external image is not supported)"
                            ),
                        ));
                    };
                    Some(stage_idx)
                }
                None => None,
            };
            row.push(resolved);
        }
        reads.push(row);
    }
    let bases: Vec<Option<usize>> = plans
        .iter()
        .enumerate()
        .map(|(index, plan)| {
            plans[..index].iter().rposition(|p| {
                p.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&plan.image))
            })
        })
        .collect();
    let mut needed = vec![false; plans.len()];
    needed[last] = true;
    for index in (0..plans.len()).rev() {
        if needed[index] {
            for source in reads[index].iter().flatten() {
                needed[*source] = true;
            }
            if let Some(base) = bases[index] {
                needed[base] = true;
            }
        }
    }
    let mut remap: Vec<Option<usize>> = vec![None; plans.len()];
    let mut kept = Vec::new();
    let mut uses_context = false;
    for (index, plan) in plans.into_iter().enumerate() {
        if !needed[index] {
            continue;
        }
        let compact_idx = kept.len();
        remap[index] = Some(compact_idx);
        let base = match bases[index] {
            Some(prev) => StageBase::Stage(remap[prev].expect("earlier needed stage remapped")),
            None => StageBase::Image(plan.image),
        };
        let mut steps = Vec::with_capacity(plan.steps.len());
        for (step, source) in plan.steps.into_iter().zip(&reads[index]) {
            if step.from_context {
                uses_context = true;
            }
            let from_stage = source.map(|prev| remap[prev].expect("earlier needed stage remapped"));
            steps.push(StageStep {
                kind: step.kind.to_string(),
                args: step.args,
                from_context: step.from_context,
                from_stage,
            });
        }
        kept.push(StagePlan { base, steps });
    }
    if uses_context && !has_contexts {
        return Err(ApiError::new(
            400,
            "Dockerfile uses COPY/ADD from local files, but no build context was uploaded",
        ));
    }
    if kept.len() == 1 && kept[0].steps.is_empty() {
        if let StageBase::Image(image) = kept.remove(0).base {
            return Ok(Recipe::Image(image));
        }
    }
    Ok(Recipe::Stages {
        stages: kept,
        uses_context,
    })
}

/// The template a registry image is built into: `daytona-` and 16 hex
/// digits of the reference's SHA-256, so one image is built once.
#[must_use]
pub fn image_template_name(image: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(image.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("daytona-{hex}")
}

/// A time as 0.x writes one: milliseconds, `Z`.
#[must_use]
pub fn v0_time(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// A time as 2.x writes one: seconds, `Z`.
#[must_use]
pub fn v2_time(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// A sandbox's state in 0.x words.
#[must_use]
pub fn state_v0(record: &SandboxRecord) -> &'static str {
    if record.paused {
        "stopped"
    } else {
        "started"
    }
}

/// A sandbox, as 0.x describes one. `state` overrides its state (a delete
/// answers `destroyed`).
#[must_use]
pub fn sandbox_v0(record: &SandboxRecord, toolbox_url: &str, state: Option<&str>) -> Value {
    let state = state.unwrap_or_else(|| state_v0(record));
    let name = record
        .metadata
        .get(NAME_KEY)
        .cloned()
        .unwrap_or_else(|| record.sandbox_id.clone());
    json!({
        "id": record.sandbox_id,
        "organizationId": record.team_id.as_ref().map_or("ironhypervisor", |t| t.as_str()),
        "name": name,
        "snapshot": record.metadata.get(SOURCE_KEY).cloned().unwrap_or_else(|| record.template_id.clone()),
        "user": "root",
        // Write-only, as E2B's envVars: never returned.
        "env": {},
        "labels": labels_of(record),
        "public": false,
        "networkBlockAll": false,
        "kvm": false,
        "target": record.node_id,
        "cpu": record.cpu_count,
        "gpu": 0,
        "memory": record.memory_mb.div_ceil(1024).max(1),
        // What its node holds it to, or none: a root file system in the
        // guest's memory has no disk of its own.
        "disk": record.metadata.get(DISK_KEY).and_then(|d| d.parse::<u64>().ok()).unwrap_or(0),
        "state": state,
        "desiredState": state,
        "errorReason": Value::Null,
        "recoverable": false,
        "createdAt": v0_time(record.started_at_ms),
        "updatedAt": v0_time(record.started_at_ms),
        "lastActivityAt": v0_time(record.started_at_ms),
        "autoStopInterval": 0,
        "autoArchiveInterval": 0,
        "autoDeleteInterval": -1,
        "toolboxProxyUrl": toolbox_url,
        "daemonVersion": "ironhypervisor",
        "volumes": [],
        "spot": false,
    })
}

/// A sandbox, as 2.x describes one.
#[must_use]
pub fn sandbox_v2(record: &SandboxRecord, toolbox_url: &str) -> Value {
    let name = record
        .metadata
        .get(NAME_KEY)
        .cloned()
        .unwrap_or_else(|| record.sandbox_id.clone());
    let mut out = json!({
        "id": record.sandbox_id,
        "class": "linux",
        "name": name,
        "status": if record.paused { "stopped" } else { "running" },
        "cpu": f64::from(record.cpu_count),
        "cores_max": f64::from(record.cpu_count),
        "memory_mib": record.memory_mb,
        "disk_mib": 0,
        "labels": labels_of(record),
        "port_map": [],
        "region_id": record.node_id,
        "persistent": true,
        "user": "root",
        "created_at": v2_time(record.started_at_ms),
        "updated_at": v2_time(record.started_at_ms),
        "last_activity_at": v2_time(record.started_at_ms),
        "toolbox_proxy_url": toolbox_url,
    });
    if let Some(source) = record.metadata.get(SOURCE_KEY) {
        out["image_ref"] = Value::String(source.clone());
    }
    out
}

/// A 2.x image record, for `GET /images/{id}`.
#[must_use]
pub fn image_v2(id: &str, created_ms: u64) -> Value {
    json!({
        "id": id, "anonymous": true, "class": "linux", "default": false, "deprecated": false,
        "format_outdated": false, "format_version": 2, "origin": "build", "platform": false,
        "region_id": "local", "region_ids": ["local"], "retention": "idle", "status": "ready",
        "created_at": v2_time(created_ms), "updated_at": v2_time(created_ms),
    })
}

/// `text` quoted for a POSIX shell.
#[must_use]
pub fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Whether `name` may be an environment variable's name in a shell.
#[must_use]
pub fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A session's directory in the guest, from its name.
#[must_use]
pub fn session_dir(session: &str) -> String {
    let safe: String = session
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{SESSION_DIR}/{safe}")
}

/// The lines that set `env` and enter `cwd`, for the head of a script.
#[must_use]
pub fn preamble(cwd: Option<&str>, env: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (k, v) in env.iter().filter(|(k, _)| valid_env_name(k)) {
        out.push_str(&format!("export {k}={}\n", sh_quote(v)));
    }
    if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
        out.push_str(&format!("cd -- {} || exit 1\n", sh_quote(cwd)));
    }
    out
}

/// `command` as the next command of the persistent shell `session`.
///
/// Before it, the session's saved state is put back: its exported variables
/// and functions, then its working directory; on its first command,
/// `init_cwd` and `init_env` instead. The command then runs in this shell,
/// so `cd`, `export` and function definitions take effect, and an `EXIT`
/// trap saves the state again however the command ends (`exit` included),
/// keeping the command's own exit status. With `merge_stderr`, its standard
/// error goes to standard output (0.x's `execute` returns one stream).
///
/// Not kept, as in open-daytona: unexported variables, aliases, shell
/// options and background jobs; and two commands of one session run at once
/// race on the saved state. Functions are kept only under bash.
#[must_use]
pub fn session_script(
    command: &str,
    session: &str,
    init_cwd: Option<&str>,
    init_env: &BTreeMap<String, String>,
    merge_stderr: bool,
) -> String {
    let dir = sh_quote(&session_dir(session));
    let mut init = preamble(None, init_env);
    if let Some(cwd) = init_cwd.filter(|c| !c.is_empty()) {
        init.push_str(&format!("cd -- {} 2>/dev/null\n", sh_quote(cwd)));
    }
    let merge = if merge_stderr { "exec 2>&1\n" } else { "" };
    format!(
        "__ih_d={dir}\n\
         mkdir -p \"$__ih_d\"\n\
         if [ -f \"$__ih_d/env\" ]; then . \"$__ih_d/env\" 2>/dev/null; cd -- \"$(cat \"$__ih_d/cwd\")\" 2>/dev/null\n\
         else\n{init}:\nfi\n\
         __ih_save() {{\n\
         __ih_rc=$?\n\
         {{ export -p | grep -v -E '^(declare -x|export) (PWD|OLDPWD|SHLVL|_)='; declare -f 2>/dev/null; :; }} > \"$__ih_d/env.tmp\" 2>/dev/null && mv -f \"$__ih_d/env.tmp\" \"$__ih_d/env\"\n\
         pwd > \"$__ih_d/cwd\"\n\
         exit $__ih_rc\n\
         }}\n\
         trap __ih_save EXIT\n\
         {merge}{command}\n"
    )
}

/// A one-off command in `cwd` with `env`, through a shell.
#[must_use]
pub fn oneoff_script(
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    merge_stderr: bool,
) -> String {
    let merge = if merge_stderr { "exec 2>&1\n" } else { "" };
    format!("{}{merge}{command}\n", preamble(cwd, env))
}

/// One part of a multipart body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub name: String,
    pub filename: Option<String>,
    pub data: Vec<u8>,
}

/// The parts of a `multipart/form-data` body.
///
/// # Errors
///
/// If `content_type` names no boundary, or the body is not made of parts.
pub fn multipart_parts(content_type: &str, body: &[u8]) -> Result<Vec<Part>, ApiError> {
    let boundary = content_type
        .split(';')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("boundary="))
        .map(|b| b.trim_matches('"'))
        .filter(|b| !b.is_empty())
        .ok_or_else(|| ApiError::new(400, "a multipart body needs a boundary"))?;
    let delimiter = format!("--{boundary}").into_bytes();
    let find = |hay: &[u8], needle: &[u8], from: usize| -> Option<usize> {
        hay.get(from..)?
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|i| i + from)
    };
    let bad = || ApiError::new(400, "malformed multipart body");
    let mut parts = Vec::new();
    let mut at = find(body, &delimiter, 0).ok_or_else(bad)? + delimiter.len();
    loop {
        if body.get(at..at + 2) == Some(b"--") {
            return Ok(parts);
        }
        // Past the delimiter's line end.
        at = find(body, b"\r\n", at).ok_or_else(bad)? + 2;
        let head_end = find(body, b"\r\n\r\n", at).ok_or_else(bad)?;
        let head = String::from_utf8_lossy(&body[at..head_end]).into_owned();
        let data_start = head_end + 4;
        let mut closing = b"\r\n".to_vec();
        closing.extend_from_slice(&delimiter);
        let data_end = find(body, &closing, data_start).ok_or_else(bad)?;
        let mut name = None;
        let mut filename = None;
        for line in head.split("\r\n") {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            if !key.trim().eq_ignore_ascii_case("content-disposition") {
                continue;
            }
            for param in value.split(';').map(str::trim) {
                if let Some(v) = param.strip_prefix("name=") {
                    name = Some(v.trim_matches('"').to_string());
                } else if let Some(v) = param.strip_prefix("filename=") {
                    filename = Some(v.trim_matches('"').to_string());
                }
            }
        }
        parts.push(Part {
            name: name.ok_or_else(bad)?,
            filename,
            data: body[data_start..data_end].to_vec(),
        });
        at = data_end + closing.len();
    }
}

/// A `multipart/form-data` body of `parts`, and its content type.
#[must_use]
pub fn multipart_body(parts: &[(String, Option<String>, String, Vec<u8>)]) -> (String, Vec<u8>) {
    let boundary = uuid::Uuid::new_v4().simple().to_string();
    let mut out = Vec::new();
    for (name, filename, content_type, data) in parts {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        let file = filename.as_deref().map_or(String::new(), |f| {
            let encoded: String = f
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect();
            // Both forms: `filename*` keeps any name exactly, and a plain
            // `filename`, quoted as Go's multipart writer quotes it (as
            // Daytona's own toolbox does), is the one the Python SDK reads;
            // without it the SDK refuses the part ("No source path found").
            // A line break would end the header, so it is percent-encoded.
            let quoted = f
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\r', "%0D")
                .replace('\n', "%0A");
            format!("; filename=\"{quoted}\"; filename*=utf-8''{encoded}")
        });
        // Each part's own length: the SDK reports a download's progress
        // against it.
        out.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{name}\"{file}\r\n\
                 Content-Type: {content_type}\r\n\
                 Content-Length: {}\r\n\r\n",
                data.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(paused: bool) -> SandboxRecord {
        let mut metadata = BTreeMap::new();
        metadata.insert("team".to_string(), "rl".to_string());
        metadata.insert(NAME_KEY.to_string(), "episode-7".to_string());
        metadata.insert(SOURCE_KEY.to_string(), "python:3.12-slim".to_string());
        SandboxRecord {
            sandbox_id: "sbx1".into(),
            owner_id: None,
            team_id: None,
            node_id: "n1".into(),
            template_id: "tpl".into(),
            started_at_ms: 1_700_000_000_000,
            end_at_ms: 1_700_000_100_000,
            cpu_count: 2,
            memory_mb: 1536,
            metadata,
            envd_version: "0.6.3".into(),
            descriptor: Value::Null,
            paused,
            portable: false,
            volume_mounts: Vec::new(),
            wasm: false,
        }
    }

    #[test]
    fn a_0x_create_becomes_a_ironhypervisor_create() {
        let body = json!({
            "buildInfo": {"dockerfileContent": "FROM python:3.12-slim\nRUN pip install numpy\n"},
            "cpu": 2, "memory": 4, "disk": 10,
            "env": {"A": "1"}, "labels": {"task": "t1"}, "name": "n",
            "autoStopInterval": 0, "networkBlockAll": true,
        });
        let plan = plan_v0(&body).unwrap();
        assert!(matches!(
            plan.source,
            Source::Dockerfile {
                ref content,
                ref contexts
            } if content.contains("numpy") && contexts.is_empty()
        ));
        let s = &plan.sandbox;
        assert_eq!(s["cpuCount"], 2);
        assert_eq!(s["memoryMB"], 4096);
        assert_eq!(s["envVars"]["A"], "1");
        assert_eq!(s["metadata"]["task"], "t1");
        assert_eq!(s["metadata"][NAME_KEY], "n");
        assert_eq!(s["metadata"][SOURCE_KEY], "python:3.12-slim");
        assert_eq!(s["allow_internet_access"], false);
        assert!(
            s.get("idleTimeout").is_none(),
            "autoStopInterval 0 is never"
        );
        assert!(
            plan_v0(&json!({"snapshot": "py"}))
                .unwrap()
                .sandbox
                .get("allow_internet_access")
                .is_none(),
            "the node's policy decides"
        );
        assert_eq!(
            plan_v0(&json!({"snapshot": "py"})).unwrap().sandbox["idleTimeout"],
            900
        );

        for refused in [
            json!({"snapshot": "x", "gpu": 1}),
            json!({"snapshot": "x", "volumes": [{"volumeId": "v"}]}),
        ] {
            assert_eq!(plan_v0(&refused).unwrap_err().status, 400, "{refused}");
        }
        // Neither an image nor a snapshot: the default template, as an E2B
        // create with no templateID gets.
        let plan = plan_v0(&json!({"labels": {"code-toolbox-language": "python"}})).unwrap();
        assert!(
            matches!(&plan.source, Source::Snapshot(s) if s == DEFAULT_SNAPSHOT),
            "{:?}",
            source_text(&plan.source)
        );
        let context = json!({"buildInfo": {"dockerfileContent": "FROM x\nCOPY a /a\n", "contextHashes": ["abc123"]}});
        let with_ctx = plan_v0(&context).unwrap();
        assert_eq!(
            with_ctx.source,
            Source::Dockerfile {
                content: "FROM x\nCOPY a /a\n".into(),
                contexts: vec!["abc123".into()],
            }
        );
        // Context hashes without dockerfileContent or with invalid chars are refused.
        assert_eq!(
            plan_v0(&json!({"buildInfo": {"contextHashes": ["abc123"]}}))
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            plan_v0(
                &json!({"buildInfo": {"dockerfileContent": "FROM x", "contextHashes": ["../bad"]}})
            )
            .unwrap_err()
            .status,
            400
        );
    }

    #[test]
    fn labels_are_replaced_whole_and_the_reserved_keys_kept() {
        let mut r = record(false);
        let answer = replace_labels(
            &mut r,
            &json!({"labels": {"e2e": "true", "suite": "python"}}),
        )
        .unwrap();
        assert_eq!(
            answer,
            json!({"labels": {"e2e": "true", "suite": "python"}})
        );
        // `team` was a label and is gone; the name and source stay.
        assert!(!r.metadata.contains_key("team"));
        assert_eq!(r.metadata[NAME_KEY], "episode-7");
        assert_eq!(r.metadata[SOURCE_KEY], "python:3.12-slim");
        for refused in [
            json!({}),
            json!({"labels": {"n": 1}}),
            json!({"labels": {DISK_KEY: "999"}}),
        ] {
            let before = r.metadata.clone();
            assert_eq!(replace_labels(&mut r, &refused).unwrap_err().status, 400);
            assert_eq!(
                r.metadata, before,
                "a refused body changed nothing: {refused}"
            );
        }
    }

    #[test]
    fn a_disk_the_node_holds_is_reported_and_none_otherwise() {
        let forged = json!({"labels": {DISK_KEY: "999"}});
        assert_eq!(plan_v0(&forged).unwrap_err().status, 400);
        assert_eq!(plan_v2(&forged).unwrap_err().status, 400);
        let mut r = record(false);
        assert_eq!(sandbox_v0(&r, "t", None)["disk"], 0);
        r.metadata.insert(DISK_KEY.into(), "3".into());
        let s = sandbox_v0(&r, "t", None);
        assert_eq!(s["disk"], 3);
        assert!(s["labels"].get(DISK_KEY).is_none());
    }

    #[test]
    fn snapshots_are_paged_by_name_as_the_sdk_asks() {
        let items: Vec<Value> = ["c", "a", "b"]
            .iter()
            .map(|n| snapshot_v0(n, Some((2, 1536)), false, None, 0))
            .collect();
        assert_eq!(items[0]["mem"], 2);
        assert_eq!(items[0]["state"], "active");
        let all = snapshots_page(items.clone(), None).unwrap();
        assert_eq!(all["total"], 3);
        assert_eq!(all["items"][0]["name"], "a");
        let second = snapshots_page(items.clone(), Some("page=2&limit=2")).unwrap();
        assert_eq!(second["page"], 2);
        assert_eq!(second["totalPages"], 2);
        assert_eq!(second["items"].as_array().unwrap().len(), 1);
        assert_eq!(second["items"][0]["name"], "c");
        let named = snapshots_page(items.clone(), Some("name=b")).unwrap();
        assert_eq!(named["total"], 1);
        assert_eq!(
            snapshots_page(items, Some("limit=0")).unwrap_err().status,
            400
        );
        assert_eq!(
            snapshot_v0("x", None, false, Some("bad"), 0)["state"],
            "build_failed"
        );
    }

    #[test]
    fn a_0x_list_answers_in_the_shape_its_sdk_reads() {
        let items: Vec<Value> = ["c", "a", "b"].iter().map(|i| json!({ "id": i })).collect();
        let ids = |v: &Value| -> Vec<String> {
            v["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["id"].as_str().unwrap().to_string())
                .collect()
        };
        // An older SDK, or no SDK: an array.
        assert!(list_v0_body(items.clone(), false, None, None)
            .unwrap()
            .is_array());
        assert!(list_v0_body(items.clone(), false, None, Some("0.179.2"))
            .unwrap()
            .is_array());
        // /paginated: a numbered page.
        assert_eq!(
            list_v0_body(items.clone(), true, None, None).unwrap()["total"],
            3
        );
        // 0.180.0 and later: a cursor page, all of it here.
        let page = list_v0_body(items.clone(), false, None, Some("0.190.0")).unwrap();
        assert_eq!(ids(&page), ["a", "b", "c"]);
        assert!(page["nextCursor"].is_null());
        // Walked a page at a time, every sandbox once, in order.
        let first = list_v0_body(items.clone(), false, Some("limit=2"), None).unwrap();
        assert_eq!(ids(&first), ["a", "b"]);
        assert_eq!(first["nextCursor"], "b");
        let rest = list_v0_body(items.clone(), false, Some("limit=2&cursor=b"), None).unwrap();
        assert_eq!(ids(&rest), ["c"]);
        assert!(rest["nextCursor"].is_null());
        assert_eq!(
            list_v0_body(items, false, Some("limit=0"), None)
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(version_parts("v0.180.0-rc.1"), [0, 180, 0]);
    }

    #[test]
    fn a_2x_create_becomes_a_ironhypervisor_create() {
        let body = json!({
            "image": "img_abc", "cpu": 1.5, "memory_mib": 2048, "name": "w",
            "network_policy": {"block_all": false},
            "lifecycle_policy": {"idle_expiry_seconds": 120},
        });
        let plan = plan_v2(&body).unwrap();
        assert_eq!(plan.source, Source::Built("img_abc".into()));
        assert_eq!(plan.sandbox["cpuCount"], 2);
        assert_eq!(plan.sandbox["memoryMB"], 2048);
        assert_eq!(plan.sandbox["idleTimeout"], 120);
        assert_eq!(plan.sandbox["metadata"]["name"], "w");
        assert_eq!(
            plan_v2(&json!({})).unwrap().source,
            Source::Image("debian:bookworm-slim".into())
        );
        assert_eq!(plan_v2(&json!({"ports": [8080]})).unwrap_err().status, 400);
    }

    #[test]
    fn a_sandbox_reads_as_each_protocol_describes_it() {
        let v0 = sandbox_v0(&record(false), "http://h/api/toolbox", None);
        assert_eq!(v0["state"], "started");
        assert_eq!(v0["name"], "episode-7");
        assert_eq!(v0["snapshot"], "python:3.12-slim");
        assert_eq!(v0["memory"], 2);
        assert_eq!(
            v0["labels"],
            json!({"team": "rl"}),
            "hidden keys stay hidden"
        );
        assert_eq!(v0["createdAt"], "2023-11-14T22:13:20.000Z");
        assert_eq!(sandbox_v0(&record(true), "", None)["state"], "stopped");
        assert_eq!(
            sandbox_v0(&record(false), "", Some("destroyed"))["state"],
            "destroyed"
        );

        let v2 = sandbox_v2(&record(true), "http://h/api/v2/toolbox");
        assert_eq!(v2["status"], "stopped");
        assert_eq!(v2["memory_mib"], 1536);
        assert_eq!(v2["image_ref"], "python:3.12-slim");
        assert_eq!(v2["created_at"], "2023-11-14T22:13:20Z");

        let mut want = BTreeMap::new();
        want.insert("team".to_string(), "rl".to_string());
        assert!(has_labels(&record(false), &want));
        want.insert("team".to_string(), "other".to_string());
        assert!(!has_labels(&record(false), &want));
        assert!(labels_filter(Some("{\"a\":\"b\"}")).is_ok());
        assert_eq!(labels_filter(Some("nope")).unwrap_err().status, 400);
    }

    #[test]
    fn errors_wear_each_protocols_envelope() {
        let e = ApiError::new(404, "no sandbox x");
        assert_eq!(e.v0()["statusCode"], 404);
        assert_eq!(e.v0()["message"], "no sandbox x");
        assert_eq!(e.v2()["code"], "NOT_FOUND");
        assert_eq!(
            ApiError::new(418, "x").v2()["code"],
            "INTERNAL_SERVER_ERROR"
        );
    }

    #[test]
    fn a_dockerfile_reads_as_an_image_or_as_stages() {
        assert_eq!(
            recipe("# c\nFROM python:3.12-slim\n").unwrap(),
            Recipe::Image("python:3.12-slim".into())
        );
        let Recipe::Stages {
            stages,
            uses_context,
        } = recipe("FROM alpine:3\nENV A=b\nRUN apk add --no-cache curl\nWORKDIR /w\n").unwrap()
        else {
            panic!("stages expected");
        };
        assert!(!uses_context);
        assert_eq!(stages.len(), 1);
        assert_eq!(stages[0].base, StageBase::Image("alpine:3".into()));
        let kinds: Vec<&str> = stages[0].steps.iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(kinds, ["ENV", "RUN", "WORKDIR"]);
        assert!(stages[0]
            .steps
            .iter()
            .all(|s| s.to_json(None, None).get("filesHash").is_none()));

        // Local COPY without uploaded contexts is refused with 400; with contexts it succeeds.
        assert_eq!(recipe("FROM a\nCOPY . /app\n").unwrap_err().status, 400);
        let with_ctx = recipe_with_contexts("FROM a\nCOPY app.txt /app/app.txt\n", true).unwrap();
        assert!(matches!(
            &with_ctx,
            Recipe::Stages {
                uses_context: true,
                ..
            }
        ));
        // Cache key changes when uploaded context content digest changes.
        assert_ne!(
            with_ctx.template_name(None, &["aaa".into()]),
            with_ctx.template_name(None, &["bbb".into()])
        );
        assert_eq!(
            with_ctx.template_name(None, &["aaa".into()]),
            with_ctx.template_name(None, &["aaa".into()])
        );

        // Multi-stage build resolves COPY --from, prunes unreachable stages, and rejects bad refs.
        let multi = recipe_with_contexts(
            "FROM alpine:3 AS unused\nRUN echo skip\n\
             FROM alpine:3 AS builder\nRUN echo built > /out.txt\n\
             FROM alpine:3\nCOPY --from=builder /out.txt /app/out.txt\n",
            false,
        )
        .unwrap();
        let Recipe::Stages {
            stages: mstages,
            uses_context: mctx,
        } = &multi
        else {
            panic!("multi-stage expected");
        };
        assert!(!mctx);
        assert_eq!(mstages.len(), 2, "unreachable stage pruned");
        assert_eq!(mstages[1].steps[0].from_stage, Some(0));
        let rendered = mstages[1].steps[0].to_json(None, Some("deadbeef"));
        assert_eq!(rendered["filesHash"], "deadbeef");
        assert_eq!(rendered["args"][0], "out.txt");

        // Stage inheriting FROM earlier stage works too.
        let inherited =
            recipe("FROM alpine:3 AS base\nRUN echo hi\nFROM base\nRUN echo bye\n").unwrap();
        let Recipe::Stages {
            stages: istages, ..
        } = inherited
        else {
            panic!("inherited stages expected");
        };
        assert_eq!(istages.len(), 2);
        assert_eq!(istages[1].base, StageBase::Stage(0));

        // Unknown / forward stage ref is rejected with 400.
        assert_eq!(
            recipe("FROM a\nCOPY --from=missing /x /x\n")
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(recipe("").unwrap_err().status, 400);

        // A recipe's template differs from its bare image's, and by its steps.
        let plain = recipe("FROM alpine:3\n").unwrap().template_name(None, &[]);
        let one = recipe("FROM alpine:3\nRUN true\n")
            .unwrap()
            .template_name(None, &[]);
        let other = recipe("FROM alpine:3\nRUN false\n")
            .unwrap()
            .template_name(None, &[]);
        assert_eq!(plain, image_template_name("alpine:3"));
        assert!(plain != one && one != other && one.starts_with("daytona-"));
        // Per owner: two teams' builds of one Dockerfile are two templates.
        let steps = recipe("FROM alpine:3\nRUN true\n").unwrap();
        assert_ne!(
            steps.template_name(Some("red"), &[]),
            steps.template_name(Some("green"), &[])
        );
        let image = recipe("FROM alpine:3\n").unwrap();
        assert_eq!(
            image.template_name(Some("red"), &[]),
            image.template_name(None, &[])
        );
        assert_ne!(
            image_id_with_contexts("FROM a\nCOPY f /f\n", &["d1".into()]),
            image_id_with_contexts("FROM a\nCOPY f /f\n", &["d2".into()])
        );
        let name = image_template_name("alpine:3");
        assert!(name.starts_with("daytona-") && name.len() == 24, "{name}");
        assert_eq!(name, image_template_name("alpine:3"));
    }

    #[test]
    fn multipart_round_trips() {
        let parts = vec![
            (
                "files[0].path".to_string(),
                None,
                "text/plain".to_string(),
                b"/tmp/a b".to_vec(),
            ),
            (
                "files[0].file".to_string(),
                Some("a b".to_string()),
                "application/octet-stream".to_string(),
                b"line\r\n--not a boundary\r\n\x00\xff".to_vec(),
            ),
        ];
        let (content_type, body) = multipart_body(&parts);
        let read = multipart_parts(&content_type, &body).unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].name, "files[0].path");
        assert_eq!(read[0].data, b"/tmp/a b");
        assert_eq!(read[1].data, parts[1].3);
        assert_eq!(read[1].filename.as_deref(), Some("a b"));
        // A quote, a backslash and a line break stay inside the header.
        let odd = vec![(
            "file".to_string(),
            Some("a\"b\\c\nd".to_string()),
            "application/octet-stream".to_string(),
            b"x".to_vec(),
        )];
        let (content_type, body) = multipart_body(&odd);
        let head = String::from_utf8_lossy(&body);
        assert!(
            head.contains("filename=\"a\\\"b\\\\c%0Ad\"; filename*=utf-8''a%22b%5Cc%0Ad"),
            "{head}"
        );
        assert_eq!(multipart_parts(&content_type, &body).unwrap()[0].data, b"x");

        // As Python's requests writes one: quoted boundary, filename=.
        let body =
            b"--XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"f.txt\"\r\n\
Content-Type: application/octet-stream\r\n\r\nhello\r\n--XyZ--\r\n";
        let read = multipart_parts("multipart/form-data; boundary=\"XyZ\"", body).unwrap();
        assert_eq!(read[0].name, "file");
        assert_eq!(read[0].filename.as_deref(), Some("f.txt"));
        assert_eq!(read[0].data, b"hello");
        assert!(multipart_parts("multipart/form-data", body).is_err());
        assert!(multipart_parts("multipart/form-data; boundary=XyZ", b"junk").is_err());
    }

    #[test]
    fn names_and_quotes_are_safe_for_a_shell() {
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert!(valid_env_name("_A1"));
        assert!(!valid_env_name("1A"));
        assert!(!valid_env_name("A-B"));
        assert!(!valid_env_name(""));
        assert_eq!(session_dir("../x y"), format!("{SESSION_DIR}/.._x_y"));
        assert_eq!(image_id("FROM a\n"), image_id("FROM a\n"));
        assert_ne!(image_id("FROM a\n"), image_id("FROM b\n"));
        assert!(image_id("x").starts_with("img_"));
        let pre = preamble(
            Some("/w d"),
            &BTreeMap::from([
                ("OK".to_string(), "a'b".to_string()),
                ("BAD NAME".to_string(), "x".to_string()),
            ]),
        );
        assert_eq!(pre, "export OK='a'\\''b'\ncd -- '/w d' || exit 1\n");
    }

    /// The session wrapper, run by a real shell: what one command does to
    /// the shell, the next one sees, and a command's own exit status comes
    /// back. Run under sh and, where there is one, bash (which also keeps
    /// functions).
    #[cfg(unix)]
    #[test]
    fn a_session_is_one_shell_across_commands() {
        let shells: Vec<&str> = ["/bin/sh", "/bin/bash"]
            .into_iter()
            .filter(|s| std::path::Path::new(s).exists())
            .collect();
        assert!(!shells.is_empty());
        for shell in shells {
            let home = tempfile_dir();
            let session = format!("test-{}-{}", std::process::id(), shell.replace('/', "_"));
            let run = |command: &str, cwd: Option<&str>| {
                let script = session_script(
                    command,
                    &session,
                    cwd,
                    &BTreeMap::from([("FIRST".to_string(), "1".to_string())]),
                    false,
                );
                let out = std::process::Command::new(shell)
                    .args(["-c", &script])
                    .output()
                    .unwrap();
                (
                    out.status.code(),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                )
            };
            let (rc, _, err) = run(
                "cd \"$IH_T\" 2>/dev/null; export KEPT='a b'; LOCAL=1; f() { echo fn; }",
                Some(home.as_str()),
            );
            assert_eq!(rc, Some(0), "{shell}: {err}");
            let (rc, out, _) = run(
                "echo \"$FIRST|$KEPT|$LOCAL|$(pwd)\"; echo oops >&2; exit 3",
                None,
            );
            assert_eq!(rc, Some(3), "{shell}");
            assert_eq!(out.trim(), format!("1|a b||{home}"), "{shell}");
            let (_, out, _) = run("f", None);
            if shell.ends_with("bash") {
                assert_eq!(out.trim(), "fn");
            }
            let _ = std::fs::remove_dir_all(session_dir(&session));
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    #[test]
    fn snapshots_page_handles_huge_page_without_overflow() {
        let query = format!("page={}&limit=10", usize::MAX);
        let page = snapshots_page(vec![json!({ "name": "base" })], Some(&query)).unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 0);
        assert_eq!(page["total"], 1);
    }

    #[test]
    fn create_plans_reject_invalid_cpu_and_oversized_dockerfiles() {
        assert_eq!(plan_v0(&json!({ "cpu": -2 })).unwrap_err().status, 400);
        assert_eq!(plan_v0(&json!({ "cpu": 0 })).unwrap_err().status, 400);
        assert_eq!(plan_v0(&json!({ "cpu": "abc" })).unwrap_err().status, 400);
        assert_eq!(plan_v2(&json!({ "cpu": -1 })).unwrap_err().status, 400);
        assert_eq!(plan_v2(&json!({ "cores_max": 0 })).unwrap_err().status, 400);
        let many_stages = "FROM alpine\n".repeat(65);
        assert_eq!(
            recipe_with_contexts(&many_stages, false)
                .unwrap_err()
                .status,
            400
        );
    }

    #[test]
    fn session_script_preserves_env_values_containing_or_exit() {
        let mut env = BTreeMap::new();
        env.insert("CMD_TEXT".to_string(), "foo || exit 1".to_string());
        let script = session_script("echo ok", "s1", Some("/tmp"), &env, false);
        assert!(script.contains("'foo || exit 1'"), "{script}");
        assert!(script.contains("cd -- '/tmp' 2>/dev/null"), "{script}");
    }

    #[cfg(unix)]
    fn tempfile_dir() -> String {
        let dir = std::env::temp_dir().join(format!(
            "ih-daytona-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The shell's own idea of the path, symlinks resolved.
        dir.canonicalize().unwrap().to_string_lossy().into_owned()
    }
}
