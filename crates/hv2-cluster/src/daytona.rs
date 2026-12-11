//! Daytona's API, as the official `daytona` Python SDK speaks it: what a
//! node and the control plane share to serve it.
//!
//! The SDK has two protocols. 0.x (`DAYTONA_API_URL=<base>/api`) has a main
//! API under `/api/sandbox` and a per-sandbox toolbox under
//! `<toolboxProxyUrl>/<id>/...`; 2.x (`DAYTONA_V2_API_URL=<base>/api/v2`) has
//! `/api/v2/sandboxes`, `/api/v2/images`, and a toolbox with `/processes` and
//! `/files`. A Daytona sandbox is a HyperMachine sandbox: its labels are the
//! sandbox's metadata, its env vars the sandbox's `envVars` (applied to every
//! command by the guest agent), its "stop" a pause, which keeps processes as
//! well as files, and its "start" a resume.
//!
//! This module holds what does not need a guest: turning a create request
//! into a HyperMachine create, a [`SandboxRecord`] into each protocol's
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

/// Metadata key holding the name a create gave; hidden from labels.
pub const NAME_KEY: &str = "daytona.name";
/// Metadata key holding the image or snapshot a sandbox was made from.
pub const SOURCE_KEY: &str = "daytona.source";
/// Metadata keys a Daytona client never sees among its labels.
pub const HIDDEN_KEYS: [&str; 2] = [NAME_KEY, SOURCE_KEY];

/// Longest a sandbox lives: Daytona has no lifetime, so a Daytona sandbox
/// gets the node's longest, and pauses rather than ends when it runs out.
pub const LIFETIME_SECS: u64 = 24 * 60 * 60;
/// Daytona's default auto-stop, in minutes of inactivity.
pub const DEFAULT_AUTO_STOP_MINUTES: u64 = 15;
/// Where a session's shell state is kept in the guest.
pub const SESSION_DIR: &str = "/tmp/.hm-daytona/sessions";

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
            501 => "NOT_IMPLEMENTED",
            503 => "SERVICE_UNAVAILABLE",
            _ => "INTERNAL_SERVER_ERROR",
        };
        json!({ "code": code, "message": self.message, "source": "hypermachine" })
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
    /// A Dockerfile to build.
    Dockerfile(String),
    /// An image a 2.x client built through `POST /images` (`img_...`).
    Built(String),
}

/// A Daytona create, as a HyperMachine one.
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
                format!("{field} are not supported by HyperMachine's Daytona API"),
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

/// A 0.x `POST /api/sandbox` body as a HyperMachine create.
///
/// # Errors
///
/// A GPU, volumes, an image with local files (a build context), or no image
/// at all.
pub fn plan_v0(body: &Value) -> Result<CreatePlan, ApiError> {
    refuse_unsupported(body, &["gpu", "volumes"])?;
    let build = body.get("buildInfo").cloned().unwrap_or(Value::Null);
    if build
        .get("contextHashes")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return Err(ApiError::new(
            501,
            "images with local files (build contexts) are not supported: use a registry image, \
             or a Dockerfile with no local COPY or ADD",
        ));
    }
    let source = if let Some(dockerfile) = build
        .get("dockerfileContent")
        .and_then(Value::as_str)
        .filter(|d| !d.trim().is_empty())
    {
        Source::Dockerfile(dockerfile.to_string())
    } else if let Some(snapshot) = body
        .get("snapshot")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Source::Snapshot(snapshot.to_string())
    } else {
        return Err(ApiError::new(
            400,
            "give an image (buildInfo) or a snapshot: a template's name, or an image reference",
        ));
    };
    // autoStopInterval: minutes idle before it stops; 0 is never.
    let stop = int(body, "autoStopInterval").unwrap_or(DEFAULT_AUTO_STOP_MINUTES);
    let sandbox = new_sandbox(
        int(body, "cpu"),
        int(body, "memory").map(|gib| gib.saturating_mul(1024)),
        string_map(body, "env")?,
        string_map(body, "labels")?,
        body.get("name").and_then(Value::as_str),
        &source_text(&source),
        body.get("networkBlockAll")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        (stop > 0).then(|| stop.saturating_mul(60)),
    );
    Ok(CreatePlan { source, sandbox })
}

/// A 2.x `POST /api/v2/sandboxes` body as a HyperMachine create.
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
    let cpu = int(body, "cpu").or_else(|| int(body, "cores_max"));
    let block_all = body
        .get("network_policy")
        .and_then(|p| p.get("block_all"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let idle = body
        .get("lifecycle_policy")
        .and_then(|l| int(l, "idle_expiry_seconds"));
    let mut labels = string_map(body, "labels")?;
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
        Source::Dockerfile(d) => {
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
    use sha2::Digest;
    let digest = sha2::Sha256::digest(dockerfile.as_bytes());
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

/// What a Dockerfile asks to be built.
#[derive(Debug, Clone, PartialEq)]
pub enum Recipe {
    /// Only a `FROM`: the image, as it is.
    Image(String),
    /// A `FROM` and steps: the node build API's `fromImage` and `steps`.
    Steps { image: String, steps: Vec<Value> },
}

impl Recipe {
    /// The template it is built into: [`image_template_name`] of the image,
    /// or of the owner, the image and its steps, so one recipe is built once
    /// per owner. A build by steps is a snapshot its team owns, so two teams'
    /// builds of one Dockerfile must not share a name; `owner` is the team
    /// (`None` for an operator, and on a node used alone).
    #[must_use]
    pub fn template_name(&self, owner: Option<&str>) -> String {
        match self {
            Self::Image(image) => image_template_name(image),
            Self::Steps { image, steps } => image_template_name(&format!(
                "{}\n{image}\n{}",
                owner.unwrap_or_default(),
                Value::Array(steps.clone())
            )),
        }
    }
}

/// What a Dockerfile asks to be built, read by the same parser as
/// `hm build` (`hv2_dockerfile`).
///
/// # Errors
///
/// 400 for a Dockerfile the parser refuses; 501 for what a build with no
/// local files cannot do: several stages, and a `COPY` or `ADD` of local
/// files.
pub fn recipe(dockerfile: &str) -> Result<Recipe, ApiError> {
    let mut stages = hv2_dockerfile::parse_stages(dockerfile, &BTreeMap::new())
        .map_err(|e| ApiError::new(400, format!("Dockerfile: {e}")))?;
    if stages.len() != 1 {
        return Err(ApiError::new(
            501,
            "a multi-stage Dockerfile is not supported here: build it with `hm build` and \
             name the template as the snapshot",
        ));
    }
    let plan = stages.remove(0);
    if plan.copies_from_context() || plan.steps.iter().any(|s| s.from_stage.is_some()) {
        return Err(ApiError::new(
            501,
            "COPY and ADD of local files need a build context, which is not supported: use \
             RUN to fetch what the image needs, or build it with `hm build`",
        ));
    }
    if plan.steps.is_empty() {
        return Ok(Recipe::Image(plan.image));
    }
    Ok(Recipe::Steps {
        image: plan.image,
        steps: plan.steps.iter().map(|s| s.to_json(None)).collect(),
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
        "organizationId": record.team_id.as_ref().map_or("hypermachine", |t| t.as_str()),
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
        // The root filesystem is in the guest's memory: no disk of its own.
        "disk": 0,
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
        "daemonVersion": "hypermachine",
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
    let init = preamble(init_cwd, init_env).replace(" || exit 1", " 2>/dev/null");
    let merge = if merge_stderr { "exec 2>&1\n" } else { "" };
    format!(
        "__hm_d={dir}\n\
         mkdir -p \"$__hm_d\"\n\
         if [ -f \"$__hm_d/env\" ]; then . \"$__hm_d/env\" 2>/dev/null; cd -- \"$(cat \"$__hm_d/cwd\")\" 2>/dev/null\n\
         else\n{init}:\nfi\n\
         __hm_save() {{\n\
         __hm_rc=$?\n\
         {{ export -p | grep -v -E '^(declare -x|export) (PWD|OLDPWD|SHLVL|_)='; declare -f 2>/dev/null; :; }} > \"$__hm_d/env.tmp\" 2>/dev/null && mv -f \"$__hm_d/env.tmp\" \"$__hm_d/env\"\n\
         pwd > \"$__hm_d/cwd\"\n\
         exit $__hm_rc\n\
         }}\n\
         trap __hm_save EXIT\n\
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
            format!("; filename*=utf-8''{encoded}")
        });
        out.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{name}\"{file}\r\n\
                 Content-Type: {content_type}\r\n\r\n"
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
    fn a_0x_create_becomes_a_hypermachine_create() {
        let body = json!({
            "buildInfo": {"dockerfileContent": "FROM python:3.12-slim\nRUN pip install numpy\n"},
            "cpu": 2, "memory": 4, "disk": 10,
            "env": {"A": "1"}, "labels": {"task": "t1"}, "name": "n",
            "autoStopInterval": 0, "networkBlockAll": true,
        });
        let plan = plan_v0(&body).unwrap();
        assert!(matches!(plan.source, Source::Dockerfile(ref d) if d.contains("numpy")));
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
            json!({}),
        ] {
            assert_eq!(plan_v0(&refused).unwrap_err().status, 400, "{refused}");
        }
        let context = json!({"buildInfo": {"dockerfileContent": "FROM x", "contextHashes": ["h"]}});
        assert_eq!(plan_v0(&context).unwrap_err().status, 501);
    }

    #[test]
    fn a_2x_create_becomes_a_hypermachine_create() {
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
    fn a_dockerfile_reads_as_an_image_or_as_steps() {
        assert_eq!(
            recipe("# c\nFROM python:3.12-slim\n").unwrap(),
            Recipe::Image("python:3.12-slim".into())
        );
        let Recipe::Steps { image, steps } =
            recipe("FROM alpine:3\nENV A=b\nRUN apk add --no-cache curl\nWORKDIR /w\n").unwrap()
        else {
            panic!("steps expected");
        };
        assert_eq!(image, "alpine:3");
        let kinds: Vec<&str> = steps.iter().map(|s| s["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["ENV", "RUN", "WORKDIR"]);
        assert!(steps.iter().all(|s| s.get("filesHash").is_none()));
        // What needs a build context, or several stages, is refused by name.
        assert_eq!(recipe("FROM a\nCOPY . /app\n").unwrap_err().status, 501);
        assert_eq!(
            recipe("FROM a AS b\nRUN x\nFROM c\nCOPY --from=b /x /x\n")
                .unwrap_err()
                .status,
            501
        );
        assert_eq!(recipe("").unwrap_err().status, 400);
        // A recipe's template differs from its bare image's, and by its steps.
        let plain = recipe("FROM alpine:3\n").unwrap().template_name(None);
        let one = recipe("FROM alpine:3\nRUN true\n")
            .unwrap()
            .template_name(None);
        let other = recipe("FROM alpine:3\nRUN false\n")
            .unwrap()
            .template_name(None);
        assert_eq!(plain, image_template_name("alpine:3"));
        assert!(plain != one && one != other && one.starts_with("daytona-"));
        // Per owner: two teams' builds of one Dockerfile are two templates.
        let steps = recipe("FROM alpine:3\nRUN true\n").unwrap();
        assert_ne!(
            steps.template_name(Some("red")),
            steps.template_name(Some("green"))
        );
        let image = recipe("FROM alpine:3\n").unwrap();
        assert_eq!(image.template_name(Some("red")), image.template_name(None));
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
        assert!(read[1].filename.is_none(), "filename* is not filename");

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
                "cd \"$HM_T\" 2>/dev/null; export KEPT='a b'; LOCAL=1; f() { echo fn; }",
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

    #[cfg(unix)]
    fn tempfile_dir() -> String {
        let dir = std::env::temp_dir().join(format!(
            "hm-daytona-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The shell's own idea of the path, symlinks resolved.
        dir.canonicalize().unwrap().to_string_lossy().into_owned()
    }
}
