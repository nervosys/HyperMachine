//! Daytona's API on a node: the toolbox of each sandbox, and, for a node
//! used without a control plane, the main API too.
//!
//! The official `daytona` Python SDK works against this unmodified, with
//! `DAYTONA_API_URL=http://<node>/api` (0.x) or
//! `DAYTONA_V2_API_URL=http://<node>/api/v2` (2.x). What is shared with the
//! control plane, and where the mapping comes from, is in
//! [`ih2_cluster::daytona`]; this module runs it against guests.
//!
//! A command runs through the guest agent as one shell script. A session is
//! a series of such scripts that keep the shell's state in the guest between
//! them ([`dt::session_script`]), so it survives a pause, a resume on another
//! node and a restart of this daemon. What a command printed and how it ended
//! is kept here, in memory, for the SDK to read back: a restart loses the
//! records of finished commands, not their effects. A command started in the
//! background holds the sandbox active, as an exec does, so an idle pause
//! does not freeze it halfway.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, head, post};
use axum::{Json, Router};
use ih2_agent::AgentVM;
use ih2_cluster::daytona::{self as dt, ApiError, CreatePlan, Source, StageBase};
use ih2_cluster::daytona_contexts::{self, ContextStore, MAX_CONTEXT_BYTES};
use ih2_cluster::model::SandboxRecord;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::{ActivityGuard, AppState};

pub(crate) mod build_job;
mod pty;
mod tools;

/// Longest one request holds waiting for a command; the SDK asks again.
const HOLD_MAX: Duration = Duration::from_secs(25);
/// Guest file operations.
const FS_TIMEOUT: Duration = Duration::from_secs(60);
/// Reading or writing a whole file.
const FILE_TIMEOUT: Duration = Duration::from_secs(330);
/// Largest request body: an upload.
const BODY_LIMIT: usize = 512 * 1024 * 1024;
/// Largest build context upload body (plus framing margin).
const CONTEXT_BODY_LIMIT: usize = MAX_CONTEXT_BYTES + (1 << 20);
/// Largest file read back.
const READ_LIMIT: u64 = 512 * 1024 * 1024;
/// Command records kept, across all sandboxes; the oldest go first.
const RECORDS_MAX: usize = 20_000;

/// Build contexts uploaded to a standalone node (0.x `push-access` + 2.x `/api/v2/contexts`).
static CONTEXTS: LazyLock<ContextStore> = LazyLock::new(ContextStore::new);

/// Public routes mounted outside cluster-token auth: 0.x S3-compatible
/// context uploads authenticated by the short-lived `x-amz-security-token`
/// issued by `GET /api/object-storage/push-access`.
pub(crate) fn public_router() -> Router<Arc<AppState>> {
    Router::new().route(
        "/api/object-storage/s3/{bucket}/{*key}",
        head(s3_head)
            .put(s3_put)
            .layer(axum::extract::DefaultBodyLimit::max(CONTEXT_BODY_LIMIT)),
    )
}

/// The routes, under `/api` (0.x) and `/api/v2` (2.x).
pub(crate) fn router() -> Router<Arc<AppState>> {
    let main = Router::new()
        .route("/api/sandbox", post(create_v0).get(list_v0))
        .route("/api/sandbox/paginated", get(list_v0))
        .route("/api/sandbox/{id}", get(get_v0).delete(delete_v0))
        .route("/api/sandbox/{id}/{action}", any(action_v0))
        .route("/api/sandbox/{id}/{action}/{arg}", any(action_v0_arg))
        .route(
            "/api/object-storage/push-access",
            get(push_access).post(push_access),
        )
        .route("/api/snapshots", get(snapshots_v0))
        .route("/api/snapshots/{id}", get(snapshot_get_v0))
        .route("/api/volumes", get(volumes_v0).post(volume_create_v0))
        .route("/api/volumes/by-name/{name}", get(volume_by_name_v0))
        .route(
            "/api/volumes/{id}",
            get(volume_get_v0).delete(volume_delete_v0),
        )
        .route("/api/v2/sandboxes", post(create_v2).get(list_v2))
        .route("/api/v2/sandboxes/search", get(search_v2))
        .route("/api/v2/sandboxes/{id}", get(get_v2).delete(delete_v2))
        .route("/api/v2/sandboxes/{id}/{action}", any(action_v2))
        .route(
            "/api/v2/contexts",
            post(context_create_v2).layer(axum::extract::DefaultBodyLimit::max(CONTEXT_BODY_LIMIT)),
        )
        .route(
            "/api/v2/contexts/{id}",
            get(context_get_v2)
                .put(context_put_v2)
                .delete(context_delete_v2)
                .layer(axum::extract::DefaultBodyLimit::max(CONTEXT_BODY_LIMIT)),
        )
        .route("/api/v2/images", post(image_create_v2))
        .route("/api/v2/images/{id}", get(image_get_v2))
        .layer(axum::middleware::from_fn(no_team));
    Router::new()
        .merge(main)
        .route("/api/toolbox/{id}/{*rest}", any(toolbox_v0))
        .route("/api/v2/toolbox/{id}/{*rest}", any(toolbox_v2))
}

/// The team a request is made for, when the control plane made it for one.
fn request_team(headers: &HeaderMap) -> Option<String> {
    headers
        .get(ih2_cluster::ownership::TEAM_HEADER)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
}

/// The main API lists, creates and ends sandboxes of every tenant on the
/// node: it is for a node used alone. A request the control plane makes for
/// a team never reaches it; in a cluster the control plane serves the main
/// API itself.
async fn no_team(request: Request, next: axum::middleware::Next) -> Response {
    if request_team(request.headers()).is_some() {
        let e = ApiError::new(
            403,
            "a node's Daytona main API is for a node used alone: in a cluster, use the              control plane's",
        );
        return if request.uri().path().starts_with("/api/v2/") {
            v2_error(&e)
        } else {
            v0_error(&e)
        };
    }
    next.run(request).await
}

/// A toolbox request made for a team reaches only that team's sandboxes;
/// another's reads as absent.
fn team_may_use(state: &AppState, id: &str, headers: &HeaderMap) -> Result<(), ApiError> {
    let Some(team) = request_team(headers) else {
        return Ok(());
    };
    match record(state, id) {
        Some(r) if r.team_id.as_ref().is_some_and(|t| t.as_str() == team) => Ok(()),
        _ => Err(not_found(id)),
    }
}

// ------------------------------------------------------------ responses

fn ok(value: Value) -> Response {
    Json(value).into_response()
}

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn v0_error(e: &ApiError) -> Response {
    (status(e.status), Json(e.v0())).into_response()
}

fn v2_error(e: &ApiError) -> Response {
    (status(e.status), Json(e.v2())).into_response()
}

fn not_found(id: &str) -> ApiError {
    ApiError::new(404, format!("Sandbox with ID or name {id} not found"))
}

fn query_map(uri: &axum::http::Uri) -> HashMap<String, String> {
    uri.query()
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default()
}

fn truthy(value: Option<&String>) -> bool {
    matches!(value.map(String::as_str), Some("true" | "True" | "1"))
}

// ------------------------------------------------------------ sandboxes

fn record(state: &AppState, id: &str) -> Option<SandboxRecord> {
    let running = state
        .sandboxes
        .lock()
        .get(id)
        .map(|live| live.record.clone());
    running.or_else(|| state.paused.lock().get(id).map(|p| p.record.clone()))
}

fn records(state: &AppState) -> Vec<SandboxRecord> {
    let mut all: Vec<SandboxRecord> = state
        .sandboxes
        .lock()
        .values()
        .map(|live| live.record.clone())
        .chain(state.paused.lock().values().map(|p| p.record.clone()))
        .collect();
    all.sort_by(|a, b| (a.started_at_ms, &a.sandbox_id).cmp(&(b.started_at_ms, &b.sandbox_id)));
    all
}

/// A running sandbox's guest, held active while the handle lives.
fn guest(state: &AppState, id: &str) -> Result<(Arc<AgentVM>, ActivityGuard), ApiError> {
    if let Some(live) = state.sandboxes.lock().get(id) {
        return Ok((Arc::clone(&live.vm), ActivityGuard::enter(&live.activity)));
    }
    if state.paused.lock().contains_key(id) {
        return Err(ApiError::new(
            409,
            format!("sandbox {id} is stopped: start it first"),
        ));
    }
    Err(not_found(id))
}

/// Whether this node has a template of `name`: one built from an image, or
/// a snapshot (a build's, or `ih build`'s).
fn has_template(state: &AppState, name: &str) -> bool {
    state.initrds.read().contains_key(name) || crate::snapshots::lookup(state, name).is_some()
}

/// One build at a time per recipe: a second create of the same Dockerfile
/// waits for the first's build and uses it.
static RECIPE_BUILDS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The template a Daytona source names, built here if it has to be.
async fn template_for(
    state: &Arc<AppState>,
    source: &Source,
    log: Option<Arc<build_job::BuildLog>>,
) -> Result<String, ApiError> {
    let (recipe, contexts, context_digests) = match source {
        // A name this node has a template for is that template, whether
        // given as a 0.x snapshot or a 2.x image.
        Source::Snapshot(name) | Source::Image(name) if has_template(state, name) => {
            return Ok(name.clone())
        }
        Source::Snapshot(reference) | Source::Image(reference) => {
            (dt::Recipe::Image(reference.clone()), Vec::new(), Vec::new())
        }
        Source::Built(id) => {
            let img = IMAGES
                .lock()
                .get(id)
                .cloned()
                .ok_or_else(|| ApiError::new(404, format!("image {id} not found")))?;
            let digests = if img.contexts.is_empty() {
                Vec::new()
            } else {
                CONTEXTS.resolve_digests("", &img.contexts)?
            };
            let recipe = dt::recipe_with_contexts(&img.dockerfile, !img.contexts.is_empty())?;
            (recipe, img.contexts, digests)
        }
        Source::Dockerfile { content, contexts } => {
            let digests = if contexts.is_empty() {
                Vec::new()
            } else {
                CONTEXTS.resolve_digests("", contexts)?
            };
            let recipe = dt::recipe_with_contexts(content, !contexts.is_empty())?;
            (recipe, contexts.clone(), digests)
        }
    };
    let (stages, uses_context) = match &recipe {
        dt::Recipe::Image(image) if has_template(state, image) => {
            if let Some(log) = log {
                log.push(&format!("Using existing image {image}"));
            }
            return Ok(image.clone());
        }
        dt::Recipe::Image(image) => {
            if let Some(log) = &log {
                log.push(&format!("Pulling {image}"));
            }
            let built = match &log {
                Some(log) => {
                    tokio::select! {
                        result = image_template(state, image) => result?,
                        () = log.wait_canceled() => return Err(ApiError::new(499, "build canceled")),
                    }
                }
                None => image_template(state, image).await?,
            };
            if let Some(log) = log {
                log.push(&format!("Image {image} ready"));
            }
            return Ok(built);
        }
        dt::Recipe::Stages {
            stages,
            uses_context,
        } => (stages.clone(), *uses_context),
    };
    let name = recipe.template_name(None, &context_digests);
    let lock = Arc::clone(RECIPE_BUILDS.lock().entry(name.clone()).or_default());
    let state = Arc::clone(state);
    // Keep the recipe lock through publication and cleanup even if the
    // requester disconnects. A retry can then reuse the finished template.
    tokio::spawn(async move {
        let _building = lock.lock().await;
        if log.as_ref().is_some_and(|l| l.is_canceled()) {
            return Err(ApiError::new(499, "build canceled"));
        }
        if has_template(&state, &name) {
            if let Some(log) = log {
                log.push("Using the existing template");
            }
            return Ok(name);
        }
        let ctx_sha = if uses_context {
            let (tar_bytes, sha) = CONTEXTS.merge_contexts("", &contexts)?;
            crate::builds::store_context_tar(&state, "", &sha, &tar_bytes)
                .await
                .map_err(|e| ApiError::new(500, format!("storing build context: {e}")))?;
            Some(sha)
        } else {
            None
        };
        let last = stages.len() - 1;
        let run_id = uuid::Uuid::new_v4().simple().to_string();
        let mut built_templates: Vec<String> = Vec::with_capacity(stages.len());
        let mut temp_templates: Vec<String> = Vec::new();
        let outcome: Result<(), ApiError> = async {
            for (idx, stage) in stages.iter().enumerate() {
                if log.as_ref().is_some_and(|l| l.is_canceled()) {
                    return Err(ApiError::new(499, "build canceled"));
                }
                let is_last = idx == last;
                let stage_tpl = if is_last {
                    name.clone()
                } else {
                    format!(
                        "{}-s{idx}-{}",
                        &name[..name.len().min(24)],
                        &run_id[..6]
                    )
                };
                if stages.len() > 1 {
                    if let Some(log) = &log {
                        log.push(&format!("Building stage {}/{}", idx + 1, stages.len()));
                    }
                }
                let mut rendered_steps = Vec::with_capacity(stage.steps.len());
                for step in &stage.steps {
                    let stage_sha = match step.from_stage {
                        Some(prev) => {
                            let prev_tpl = &built_templates[prev];
                            let src = step.args.first().map(String::as_str).unwrap_or("");
                            if let Some(log) = &log {
                                log.push(&format!("Copying {src} from stage {}", prev + 1));
                            }
                            let extracted = match &log {
                                Some(log) => tokio::select! {
                                    res = crate::builds::extract_from_template(&state, prev_tpl, src, "") => res,
                                    () = log.wait_canceled() => return Err(ApiError::new(499, "build canceled")),
                                },
                                None => {
                                    crate::builds::extract_from_template(&state, prev_tpl, src, "")
                                        .await
                                }
                            }
                            .map_err(|e| ApiError::new(400, format!("building the Dockerfile: {e}")))?;
                            Some(extracted)
                        }
                        None => None,
                    };
                    rendered_steps.push(step.to_json(ctx_sha.as_deref(), stage_sha.as_deref()));
                }
                let (base, from_template) = match &stage.base {
                    StageBase::Stage(prev) => (built_templates[*prev].clone(), true),
                    StageBase::Image(img) => (img.clone(), has_template(&state, img)),
                };
                crate::builds::build_steps(
                    &state,
                    &stage_tpl,
                    &base,
                    from_template,
                    rendered_steps,
                    log.clone(),
                )
                .await
                .map_err(|error| ApiError::new(400, format!("building the Dockerfile: {error}")))?;
                built_templates.push(stage_tpl.clone());
                if !is_last {
                    temp_templates.push(stage_tpl);
                }
            }
            Ok(())
        }
        .await;
        for temp in temp_templates {
            crate::builds::remove_built_template(&state, &temp).await;
        }
        outcome?;
        Ok(name)
    })
    .await
    .map_err(|error| ApiError::new(500, format!("Dockerfile build task: {error}")))?
}

/// The template built from `image`, building it if this node has none.
async fn image_template(state: &Arc<AppState>, image: &str) -> Result<String, ApiError> {
    let name = dt::image_template_name(image);
    if state.initrds.read().contains_key(&name) {
        return Ok(name);
    }
    if state.process.is_none() && state.opts.guest_kit.is_none() {
        return Err(ApiError::new(
            400,
            format!(
                "no template {image}, and this node builds none from images (start it with \
                 --guest-kit DIR)"
            ),
        ));
    }
    let start = {
        let mut builds = state.builds.lock();
        match builds.get(&name) {
            Some(crate::TemplateBuild::Building { .. }) => false,
            _ => {
                builds.insert(
                    name.clone(),
                    crate::TemplateBuild::Building {
                        image: image.to_string(),
                    },
                );
                true
            }
        }
    };
    if start {
        // Guard against cancellation or client disconnect dropping this future
        // mid-build so `state.builds[name]` is never left permanently `Building`.
        struct BuildSlotGuard {
            state: Arc<AppState>,
            name: String,
            armed: bool,
        }
        impl Drop for BuildSlotGuard {
            fn drop(&mut self) {
                if self.armed {
                    self.state.builds.lock().remove(&self.name);
                }
            }
        }
        let mut guard = BuildSlotGuard {
            state: Arc::clone(state),
            name: name.clone(),
            armed: true,
        };
        let sizes = crate::Sizes::of(&state.opts);
        let outcome = crate::build_from_image(state, &name, image, None, sizes).await;
        let mut builds = state.builds.lock();
        guard.armed = false;
        match outcome {
            Ok(()) => {
                builds.remove(&name);
                return Ok(name);
            }
            Err(error) => {
                builds.insert(
                    name.clone(),
                    crate::TemplateBuild::Failed {
                        image: image.to_string(),
                        error: error.clone(),
                    },
                );
                return Err(ApiError::new(400, format!("building {image}: {error}")));
            }
        }
    }
    // Another create is building it: wait for that build.
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if state.initrds.read().contains_key(&name) {
            return Ok(name);
        }
        match state.builds.lock().get(&name) {
            Some(crate::TemplateBuild::Building { .. }) => {}
            Some(crate::TemplateBuild::Failed { error, .. }) => {
                return Err(ApiError::new(400, format!("building {image}: {error}")))
            }
            None if state.initrds.read().contains_key(&name) => return Ok(name),
            None => return Err(ApiError::new(500, format!("building {image} stopped"))),
        }
    }
}

/// Make the sandbox a plan describes.
async fn create(state: &Arc<AppState>, plan: CreatePlan) -> Result<SandboxRecord, ApiError> {
    create_with_log(state, plan, crate::new_sandbox_id(), None).await
}

async fn create_with_log(
    state: &Arc<AppState>,
    plan: CreatePlan,
    id: String,
    log: Option<Arc<build_job::BuildLog>>,
) -> Result<SandboxRecord, ApiError> {
    let template = template_for(state, &plan.source, log.clone()).await?;
    if log.as_ref().is_some_and(|l| l.is_canceled()) {
        return Err(ApiError::new(499, "build canceled"));
    }
    let mut body = plan.sandbox;
    body["templateID"] = Value::String(template);
    // A process sandbox's disk is what the node holds it to.
    let cap = state
        .process
        .as_ref()
        .filter(|p| p.wasm.is_none())
        .and_then(|p| p.disk_bytes);
    if let (Some(bytes), Some(metadata)) =
        (cap, body.get_mut("metadata").and_then(Value::as_object_mut))
    {
        metadata.insert(
            dt::DISK_KEY.to_string(),
            Value::String(bytes.div_ceil(1 << 30).to_string()),
        );
    }
    let req: crate::NewSandbox =
        serde_json::from_value(body).map_err(|e| ApiError::new(400, format!("create: {e}")))?;
    let response = crate::create_sandbox_with_id(
        Arc::clone(state),
        req,
        dt::LIFETIME_SECS,
        HeaderMap::new(),
        id,
    )
    .await;
    let code = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .map_err(|e| ApiError::new(500, format!("create: {e}")))?;
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if code != StatusCode::CREATED {
        let message = answer.get("message").and_then(Value::as_str).map_or_else(
            || String::from_utf8_lossy(&bytes).into_owned(),
            str::to_string,
        );
        return Err(ApiError::new(code.as_u16(), message));
    }
    let id = answer
        .get("sandboxID")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::new(500, "create answered with no sandboxID"))?;
    record(state, id).ok_or_else(|| ApiError::new(500, format!("sandbox {id} vanished")))
}

async fn stop(state: &Arc<AppState>, id: &str) -> Result<(), ApiError> {
    if state.paused.lock().contains_key(id) {
        return Ok(());
    }
    crate::pause_sandbox(state, id, false)
        .await
        .map_err(|(code, message)| ApiError::new(code.as_u16(), message))
}

async fn start(state: &Arc<AppState>, id: &str) -> Result<(), ApiError> {
    if state.sandboxes.lock().contains_key(id) {
        return Ok(());
    }
    crate::resume_sandbox(state, id, None, None, (None, None))
        .await
        .map(|_| ())
        .map_err(|(code, message)| ApiError::new(code.as_u16(), message))
}

async fn delete(state: &Arc<AppState>, id: &str) -> Result<SandboxRecord, ApiError> {
    let found = record(state, id).ok_or_else(|| not_found(id))?;
    crate::end_sandbox(state, id, "sandbox-deleted").await;
    forget_sandbox(id);
    Ok(found)
}

// ------------------------------------------------------------ 0.x main API

async fn create_v0(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let toolbox = format!("{}/api/toolbox", dt::base_url(&headers));
    let plan = match serde_json::from_slice::<Value>(&body)
        .map_err(|e| ApiError::new(400, format!("body: {e}")))
        .and_then(|b| dt::plan_v0(&b))
    {
        Ok(plan) => plan,
        Err(e) => return v0_error(&e),
    };
    if headers.contains_key("x-daytona-sdk-version") {
        if let Source::Dockerfile {
            ref content,
            ref contexts,
        } = plan.source
        {
            if !contexts.is_empty() {
                if let Err(e) = CONTEXTS.resolve_digests("", contexts) {
                    return v0_error(&e);
                }
            }
            if let Err(e) = dt::recipe_with_contexts(content, !contexts.is_empty()) {
                return v0_error(&e);
            }
            return match build_job::start(state, plan, &toolbox) {
                Ok(pending) => ok(pending),
                Err(error) => v0_error(&error),
            };
        }
    }
    match create(&state, plan).await {
        Ok(record) => ok(dt::sandbox_v0(&record, &toolbox, None)),
        Err(e) => v0_error(&e),
    }
}

async fn list_v0(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let toolbox = format!("{}/api/toolbox", dt::base_url(request.headers()));
    let query = query_map(request.uri());
    let wanted = match dt::labels_filter(query.get("labels").map(String::as_str)) {
        Ok(w) => w,
        Err(e) => return v0_error(&e),
    };
    let items: Vec<Value> = records(&state)
        .iter()
        .filter(|r| dt::has_labels(r, &wanted))
        .map(|r| dt::sandbox_v0(r, &toolbox, None))
        .collect();
    match dt::list_v0_body(
        items,
        request.uri().path().ends_with("/paginated"),
        request.uri().query(),
        request
            .headers()
            .get("x-daytona-sdk-version")
            .and_then(|v| v.to_str().ok()),
    ) {
        Ok(body) => ok(body),
        Err(e) => v0_error(&e),
    }
}

async fn get_v0(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let toolbox = format!("{}/api/toolbox", dt::base_url(&headers));
    match record(&state, &id) {
        Some(r) => ok(dt::sandbox_v0(&r, &toolbox, None)),
        None => build_job::descriptor(&id, &toolbox).map_or_else(|| v0_error(&not_found(&id)), ok),
    }
}

async fn delete_v0(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let toolbox = format!("{}/api/toolbox", dt::base_url(&headers));
    if let Some(response) = build_job::cancel(&id, &toolbox) {
        return ok(response);
    }
    match delete(&state, &id).await {
        Ok(r) => ok(dt::sandbox_v0(&r, &toolbox, Some("destroyed"))),
        Err(e) => v0_error(&e),
    }
}

async fn action_v0(
    State(state): State<Arc<AppState>>,
    Path((id, action)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let toolbox = format!("{}/api/toolbox", dt::base_url(&headers));
    let done = match (method.as_str(), action.as_str()) {
        ("GET", "build-logs-url") => {
            return if build_job::has_logs(&id) {
                ok(
                    json!({"url": format!("{}/api/sandbox/{id}/build-logs", dt::base_url(&headers))}),
                )
            } else {
                v0_error(&not_found(&id))
            };
        }
        ("GET", "build-logs") => return build_job::logs(&id),
        ("PUT", "labels") => {
            return match set_labels(&state, &id, &body) {
                Ok(labels) => ok(labels),
                Err(e) => v0_error(&e),
            }
        }
        ("POST", "stop") => stop(&state, &id).await,
        ("POST", "start") => start(&state, &id).await,
        ("GET", "toolbox-proxy-url") => {
            return match record(&state, &id) {
                Some(_) => ok(json!({ "url": toolbox })),
                None => v0_error(&not_found(&id)),
            }
        }
        _ => {
            return v0_error(&ApiError::new(
                501,
                format!("not supported by IronHypervisor: {method} /api/sandbox/{{id}}/{action}"),
            ))
        }
    };
    match done.and_then(|()| record(&state, &id).ok_or_else(|| not_found(&id))) {
        Ok(r) => ok(dt::sandbox_v0(&r, &toolbox, None)),
        Err(e) => v0_error(&e),
    }
}

/// Replace a sandbox's labels, running or paused.
fn set_labels(state: &AppState, id: &str, body: &[u8]) -> Result<Value, ApiError> {
    let body: Value =
        serde_json::from_slice(body).map_err(|e| ApiError::new(400, format!("body: {e}")))?;
    if let Some(live) = state.sandboxes.lock().get_mut(id) {
        return dt::replace_labels(&mut live.record, &body);
    }
    if let Some(paused) = state.paused.lock().get_mut(id) {
        return dt::replace_labels(&mut paused.record, &body);
    }
    Err(not_found(id))
}

// ------------------------------------------------- snapshots and volumes

/// The node's templates as Daytona snapshots: each one it can start, and
/// each build in progress or failed.
fn snapshots(state: &AppState) -> Vec<Value> {
    let mut all: Vec<Value> = state
        .initrds
        .read()
        .keys()
        .map(|name| {
            let sizes = crate::sizes_of(state, name);
            dt::snapshot_v0(name, Some((sizes.cpus, sizes.memory_mb)), false, None, 0)
        })
        .collect();
    for (name, build) in state.builds.lock().iter() {
        all.push(match build {
            crate::TemplateBuild::Building { .. } => dt::snapshot_v0(name, None, true, None, 0),
            crate::TemplateBuild::Failed { error, .. } => {
                dt::snapshot_v0(name, None, false, Some(error), 0)
            }
        });
    }
    all
}

async fn snapshots_v0(State(state): State<Arc<AppState>>, uri: axum::http::Uri) -> Response {
    match dt::snapshots_page(snapshots(&state), uri.query()) {
        Ok(page) => ok(page),
        Err(e) => v0_error(&e),
    }
}

async fn snapshot_get_v0(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    snapshots(&state)
        .into_iter()
        .find(|s| s["id"] == id.as_str())
        .map_or_else(
            || v0_error(&ApiError::new(404, format!("snapshot {id} not found"))),
            ok,
        )
}

async fn volumes_v0(State(state): State<Arc<AppState>>) -> Response {
    ok(Value::Array(crate::volumes::daytona_list(&state)))
}

async fn volume_create_v0(State(state): State<Arc<AppState>>, body: axum::body::Bytes) -> Response {
    let name = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|b| b.get("name").and_then(Value::as_str).map(str::to_string));
    let Some(name) = name else {
        return v0_error(&ApiError::new(400, "give a name"));
    };
    match crate::volumes::daytona_create(&state, &name).await {
        Ok(volume) => ok(volume),
        Err((code, message)) => v0_error(&ApiError::new(code, message)),
    }
}

async fn volume_by_name_v0(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    crate::volumes::daytona_get(&state, &name, true).map_or_else(
        || v0_error(&ApiError::new(404, format!("volume {name} not found"))),
        ok,
    )
}

async fn volume_get_v0(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    crate::volumes::daytona_get(&state, &id, false).map_or_else(
        || v0_error(&ApiError::new(404, format!("volume {id} not found"))),
        ok,
    )
}

async fn volume_delete_v0(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match crate::volumes::daytona_delete(&state, &id).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err((code, message)) => v0_error(&ApiError::new(code, message)),
    }
}

/// `autostop`, `autoarchive`, `autodelete`, `autopause` and `ttl` setters:
/// accepted, and not applied, as in open-daytona: the lifecycle is set at
/// create.
async fn action_v0_arg(
    State(state): State<Arc<AppState>>,
    Path((id, action, _arg)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let toolbox = format!("{}/api/toolbox", dt::base_url(&headers));
    if method == Method::POST
        && ["autostop", "autoarchive", "autodelete", "autopause", "ttl"].contains(&action.as_str())
    {
        return match record(&state, &id) {
            Some(r) => ok(dt::sandbox_v0(&r, &toolbox, None)),
            None => v0_error(&not_found(&id)),
        };
    }
    v0_error(&ApiError::new(
        501,
        format!("not supported by IronHypervisor: {method} /api/sandbox/{{id}}/{action}/..."),
    ))
}

async fn push_access(headers: HeaderMap) -> Response {
    ok(CONTEXTS.issue_push_access(&dt::base_url(&headers), "", "ironhypervisor"))
}

async fn s3_head(
    Path((bucket, key)): Path<(String, String)>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let (org, hash) = match daytona_contexts::parse_s3_key(&key) {
        Ok(pair) => pair,
        Err(e) => return v0_error(&e),
    };
    let team = match CONTEXTS.authenticate_s3(&headers, uri.query(), &bucket, org) {
        Ok(team) => team,
        Err(e) => return v0_error(&e),
    };
    match CONTEXTS.ready_meta(&team, hash) {
        Some((sha, size)) => (
            StatusCode::OK,
            [
                (header::ETAG, format!("\"{sha}\"")),
                (header::CONTENT_LENGTH, size.to_string()),
            ],
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn s3_put(
    Path((bucket, key)): Path<(String, String)>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (org, hash) = match daytona_contexts::parse_s3_key(&key) {
        Ok(pair) => pair,
        Err(e) => return v0_error(&e),
    };
    let team = match CONTEXTS.authenticate_s3(&headers, uri.query(), &bucket, org) {
        Ok(team) => team,
        Err(e) => return v0_error(&e),
    };
    match CONTEXTS.put_s3(&team, hash, &body, &headers) {
        Ok(sha) => (StatusCode::OK, [(header::ETAG, format!("\"{sha}\""))]).into_response(),
        Err(e) => v0_error(&e),
    }
}

// ------------------------------------------------------------ 2.x main API

async fn create_v2(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let toolbox = format!("{}/api/v2/toolbox", dt::base_url(&headers));
    let plan = match serde_json::from_slice::<Value>(&body)
        .map_err(|e| ApiError::new(400, format!("body: {e}")))
        .and_then(|b| dt::plan_v2(&b))
    {
        Ok(plan) => plan,
        Err(e) => return v2_error(&e),
    };
    match create(&state, plan).await {
        Ok(record) => ok(dt::sandbox_v2(&record, &toolbox)),
        Err(e) => v2_error(&e),
    }
}

fn listed_v2(state: &AppState, request: &Request) -> Result<Vec<Value>, ApiError> {
    let toolbox = format!("{}/api/v2/toolbox", dt::base_url(request.headers()));
    let query = query_map(request.uri());
    let wanted = dt::labels_filter(query.get("labels").map(String::as_str))?;
    Ok(records(state)
        .iter()
        .filter(|r| dt::has_labels(r, &wanted))
        .map(|r| dt::sandbox_v2(r, &toolbox))
        .collect())
}

async fn list_v2(State(state): State<Arc<AppState>>, request: Request) -> Response {
    match listed_v2(&state, &request) {
        Ok(items) => ok(json!({ "items": items, "next_cursor": null })),
        Err(e) => v2_error(&e),
    }
}

async fn search_v2(State(state): State<Arc<AppState>>, request: Request) -> Response {
    match listed_v2(&state, &request) {
        Ok(items) => {
            let total = items.len();
            ok(
                json!({ "sandboxes": items, "total": total, "total_relation": "eq", "next_cursor": null }),
            )
        }
        Err(e) => v2_error(&e),
    }
}

async fn get_v2(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let toolbox = format!("{}/api/v2/toolbox", dt::base_url(&headers));
    match record(&state, &id) {
        Some(r) => ok(dt::sandbox_v2(&r, &toolbox)),
        None => v2_error(&ApiError::new(404, format!("sandbox {id} not found"))),
    }
}

async fn delete_v2(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match delete(&state, &id).await {
        Ok(_) => ok(json!({ "id": id, "status": "deleted" })),
        Err(e) => v2_error(&e),
    }
}

async fn action_v2(
    State(state): State<Arc<AppState>>,
    Path((id, action)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let toolbox = format!("{}/api/v2/toolbox", dt::base_url(&headers));
    let done = match (method.as_str(), action.as_str()) {
        ("POST", "stop") => stop(&state, &id).await,
        ("POST", "start") => start(&state, &id).await,
        ("PATCH", "lifecycle-policy") => {
            if record(&state, &id).is_none() {
                return v2_error(&ApiError::new(404, format!("sandbox {id} not found")));
            }
            // Accepted and echoed, not applied: the lifecycle is set at create.
            let given: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let policy: serde_json::Map<String, Value> = given
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| {
                    [
                        "timeout_seconds",
                        "on_timeout",
                        "idle_expiry_seconds",
                        "on_idle_timeout",
                    ]
                    .contains(&k.as_str())
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            return ok(json!({ "id": id, "lifecycle_policy": policy }));
        }
        ("POST", "reset-idle-timer") => {
            if let Some(live) = state.sandboxes.lock().get(&id) {
                drop(ActivityGuard::enter(&live.activity));
            }
            return ok(json!({ "id": id, "lifecycle_policy": {} }));
        }
        _ => {
            return v2_error(&ApiError::new(
                501,
                format!("not supported by IronHypervisor: {method} /sandboxes/{{id}}/{action}"),
            ))
        }
    };
    match done.and_then(|()| record(&state, &id).ok_or_else(|| not_found(&id))) {
        Ok(r) => ok(dt::sandbox_v2(&r, &toolbox)),
        Err(e) => v2_error(&e),
    }
}

async fn context_create_v2(headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
    let result = if is_json || body.is_empty() {
        let parsed: Value = if body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => return v2_error(&ApiError::new(400, format!("body: {e}"))),
            }
        };
        let expected = match parsed.get("expected_sha256") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return v2_error(&ApiError::new(400, "expected_sha256 must be a string"));
            }
        };
        CONTEXTS.create_v2_pending(&dt::base_url(&headers), "", expected)
    } else {
        CONTEXTS.create_v2_direct("", &body, &headers)
    };
    match result {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn context_get_v2(Path(id): Path<String>) -> Response {
    match CONTEXTS.get_v2("", &id) {
        Ok(v) => ok(v),
        Err(e) => v2_error(&e),
    }
}

async fn context_put_v2(
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    match CONTEXTS.put_v2("", &id, &body, &headers) {
        Ok(v) => ok(v),
        Err(e) => v2_error(&e),
    }
}

async fn context_delete_v2(Path(id): Path<String>) -> Response {
    match CONTEXTS.delete_v2("", &id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => v2_error(&e),
    }
}

#[derive(Debug, Clone)]
struct BuiltImage {
    dockerfile: String,
    contexts: Vec<String>,
    created_ms: u64,
}

/// Images a 2.x client "built": the Dockerfile and optional context IDs, kept
/// until a sandbox uses it, by id.
static IMAGES: LazyLock<Mutex<BTreeMap<String, BuiltImage>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

async fn image_create_v2(body: axum::body::Bytes) -> Response {
    let given: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let contexts = match daytona_contexts::extract_v2_image_contexts(&given) {
        Ok(c) => c,
        Err(e) => return v2_error(&e),
    };
    let dockerfile = given
        .get("dockerfile")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            given
                .get("source")
                .and_then(|s| s.get("ref"))
                .and_then(Value::as_str)
                .map(dt::image_dockerfile)
        });
    let Some(dockerfile) = dockerfile else {
        return v2_error(&ApiError::new(
            400,
            "give a dockerfile or a registry source",
        ));
    };
    let digests = if contexts.is_empty() {
        Vec::new()
    } else {
        match CONTEXTS.resolve_digests("", &contexts) {
            Ok(d) => d,
            Err(e) => return v2_error(&e),
        }
    };
    // Refused now, rather than when a create first builds it.
    if let Err(e) = dt::recipe_with_contexts(&dockerfile, !contexts.is_empty()) {
        return v2_error(&e);
    }
    let id = dt::image_id_with_contexts(&dockerfile, &digests);
    {
        let mut images = IMAGES.lock();
        images.insert(
            id.clone(),
            BuiltImage {
                dockerfile,
                contexts,
                created_ms: crate::now_ms(),
            },
        );
        while images.len() > 10_000 {
            images.pop_first();
        }
    }
    ok(json!({ "id": id, "status": "ready" }))
}

async fn image_get_v2(Path(id): Path<String>) -> Response {
    match IMAGES.lock().get(&id) {
        Some(img) => ok(dt::image_v2(&id, img.created_ms)),
        None => v2_error(&ApiError::new(404, format!("image {id} not found"))),
    }
}

// ------------------------------------------------------------ the guest

/// What a sandbox's guest is like, read once.
#[derive(Debug, Clone)]
struct Facts {
    /// Where a command starts: the template's working directory.
    workdir: String,
    home: String,
    /// bash if the guest has it: sessions keep functions only under bash.
    shell: String,
}

static FACTS: LazyLock<Mutex<HashMap<String, Facts>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

async fn facts(vm: &AgentVM, id: &str) -> Result<Facts, ApiError> {
    if let Some(f) = FACTS.lock().get(id) {
        return Ok(f.clone());
    }
    let script = "printf '%s\\n%s\\n' \"$PWD\" \"$HOME\"; command -v bash || echo";
    let ran = vm
        .exec_in_guest_as(
            "/bin/sh",
            &["-c".to_string(), script.to_string()],
            None,
            FS_TIMEOUT,
        )
        .await
        .map_err(|e| ApiError::new(502, format!("the guest did not answer: {e}")))?;
    let mut lines = ran.stdout.lines();
    let workdir = lines.next().filter(|l| l.starts_with('/')).unwrap_or("/");
    let home = lines
        .next()
        .filter(|l| l.starts_with('/'))
        .unwrap_or("/root");
    let shell = lines
        .next()
        .filter(|l| l.starts_with('/'))
        .unwrap_or("/bin/sh");
    let found = Facts {
        workdir: workdir.to_string(),
        home: home.to_string(),
        shell: shell.to_string(),
    };
    let mut all = FACTS.lock();
    if all.len() > 10_000 {
        all.clear();
    }
    all.insert(id.to_string(), found.clone());
    Ok(found)
}

/// A path from a client, absolute in the guest.
fn guest_path(facts: &Facts, path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else if path.is_empty() || path == "." {
        facts.workdir.clone()
    } else {
        format!("{}/{}", facts.workdir.trim_end_matches('/'), path)
    }
}

fn guest_error(what: &str, e: &impl std::fmt::Display) -> ApiError {
    let text = e.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("no such file") || lower.contains("not found") || lower.contains("enoent") {
        ApiError::new(404, format!("{what}: not found"))
    } else {
        ApiError::new(400, format!("{what}: {text}"))
    }
}

/// How a command ended.
#[derive(Debug, Clone)]
struct Ran {
    exit_code: i32,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

async fn run(
    vm: &AgentVM,
    facts: &Facts,
    script: String,
    timeout: Duration,
) -> Result<Ran, ApiError> {
    let ran = vm
        .exec_in_guest_as(&facts.shell, &["-c".to_string(), script], None, timeout)
        .await
        .map_err(|e| ApiError::new(502, format!("running the command: {e}")))?;
    let exit_code = if ran.timed_out {
        124
    } else {
        ran.exit_code
            .unwrap_or_else(|| 128 + ran.signal.unwrap_or(9))
    };
    Ok(Ran {
        exit_code,
        stdout: ran.stdout,
        stderr: ran.stderr,
        timed_out: ran.timed_out,
    })
}

fn command_timeout(seconds: Option<u64>) -> Duration {
    Duration::from_secs(
        seconds
            .filter(|s| *s > 0)
            .unwrap_or(crate::MAX_TIMEOUT_SECS)
            .min(crate::MAX_TIMEOUT_SECS),
    )
}

// ------------------------------------------------------------ commands

/// A command, as the SDK reads it back.
#[derive(Debug, Clone)]
struct Record {
    command: String,
    session: Option<String>,
    cwd: Option<String>,
    started_ms: u64,
    ended_ms: Option<u64>,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    timeout_ms: u64,
    done: watch::Receiver<bool>,
}

#[derive(Default)]
struct Records {
    by_key: HashMap<(String, String), Record>,
    order: VecDeque<(String, String)>,
}

static RECORDS: LazyLock<Mutex<Records>> = LazyLock::new(|| Mutex::new(Records::default()));

fn remember(sandbox: &str, id: &str, record: Record) {
    let mut records = RECORDS.lock();
    let key = (sandbox.to_string(), id.to_string());
    if records.by_key.insert(key.clone(), record).is_none() {
        records.order.push_back(key);
    }
    while records.order.len() > RECORDS_MAX {
        if let Some(old) = records.order.pop_front() {
            records.by_key.remove(&old);
        }
    }
}

fn recall(sandbox: &str, id: &str) -> Option<Record> {
    RECORDS
        .lock()
        .by_key
        .get(&(sandbox.to_string(), id.to_string()))
        .cloned()
}

fn forget(sandbox: &str, id: &str) {
    let mut records = RECORDS.lock();
    let key = (sandbox.to_string(), id.to_string());
    records.by_key.remove(&key);
    records.order.retain(|k| *k != key);
}

/// Drop what is kept about a sandbox that has ended.
fn forget_sandbox(sandbox: &str) {
    {
        let mut records = RECORDS.lock();
        records.by_key.retain(|(s, _), _| s != sandbox);
        records.order.retain(|(s, _)| s != sandbox);
    }
    FACTS.lock().remove(sandbox);
    pty::forget(sandbox);
    SESSIONS_V0.lock().remove(sandbox);
    SESSIONS_V2.lock().retain(|(s, _), _| s != sandbox);
}

/// Start `script` in the background as command `id`; its record is kept.
#[allow(clippy::too_many_arguments)]
fn start_command(
    vm: Arc<AgentVM>,
    active: ActivityGuard,
    facts: Facts,
    sandbox: &str,
    id: &str,
    command: &str,
    session: Option<String>,
    cwd: Option<String>,
    script: String,
    timeout: Duration,
) {
    let hist_n = crate::history::begin(
        sandbox,
        crate::history::Begun {
            source: "daytona",
            cmd: command.to_string(),
            cwd: cwd.as_deref(),
            user: None,
            tag: session.as_deref(),
            pid: None,
            pty: false,
        },
    );
    let (tx, rx) = watch::channel(false);
    remember(
        sandbox,
        id,
        Record {
            command: command.to_string(),
            session,
            cwd,
            started_ms: crate::now_ms(),
            ended_ms: None,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            done: rx,
        },
    );
    let (sandbox, id) = (sandbox.to_string(), id.to_string());
    tokio::spawn(async move {
        let _active = active;
        let ran = run(&vm, &facts, script, timeout).await;
        match &ran {
            Ok(ran) => {
                crate::history::printed(&sandbox, hist_n, &ran.stdout, &ran.stderr, (0, 0));
                let timed_out = ran
                    .timed_out
                    .then_some("it ran past its timeout and was killed");
                crate::history::ended(&sandbox, hist_n, Some(ran.exit_code), None, timed_out);
            }
            Err(e) => crate::history::ended(&sandbox, hist_n, None, None, Some(&e.message)),
        }
        {
            let mut records = RECORDS.lock();
            if let Some(r) = records.by_key.get_mut(&(sandbox.clone(), id.clone())) {
                r.ended_ms = Some(crate::now_ms());
                match ran {
                    Ok(ran) => {
                        r.exit_code = Some(ran.exit_code);
                        r.stdout = ran.stdout;
                        r.stderr = ran.stderr;
                        r.timed_out = ran.timed_out;
                    }
                    Err(e) => {
                        r.exit_code = Some(-1);
                        r.stderr = e.message;
                    }
                }
            }
        }
        let _ = tx.send(true);
    });
}

/// Command `id`'s record, once it has ended or `hold` has passed.
async fn hold(sandbox: &str, id: &str, hold: Duration) -> Option<Record> {
    let mut done = recall(sandbox, id)?.done;
    let _ = tokio::time::timeout(hold.min(HOLD_MAX), done.wait_for(|d| *d)).await;
    recall(sandbox, id)
}

/// Command `id`'s record once it has ended, however long that takes.
async fn finished(sandbox: &str, id: &str) -> Option<Record> {
    let mut done = recall(sandbox, id)?.done;
    let _ = done.wait_for(|d| *d).await;
    recall(sandbox, id)
}

/// Sessions of the 0.x protocol: by sandbox, the commands of each.
static SESSIONS_V0: LazyLock<Mutex<HashMap<String, BTreeMap<String, Vec<String>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A 2.x session: a process of kind "session" that commands name.
#[derive(Debug, Clone)]
struct SessionV2 {
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    created_ms: u64,
}

static SESSIONS_V2: LazyLock<Mutex<HashMap<(String, String), SessionV2>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Remove a session's saved state from the guest.
async fn drop_session_state(vm: &AgentVM, session: &str) {
    let _ = vm
        .remove_in_guest(&dt::session_dir(session), true, true, FS_TIMEOUT)
        .await;
}

// ------------------------------------------------------------ files

fn permissions_text(kind: ih2_guest_agent::DirEntryKind, mode: u32) -> String {
    use ih2_guest_agent::DirEntryKind;
    let mut out = String::with_capacity(10);
    out.push(match kind {
        DirEntryKind::Dir => 'd',
        DirEntryKind::Symlink => 'l',
        _ => '-',
    });
    for shift in [6u32, 3, 0] {
        let bits = (mode >> shift) & 7;
        out.push(if bits & 4 != 0 { 'r' } else { '-' });
        out.push(if bits & 2 != 0 { 'w' } else { '-' });
        out.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    out
}

fn file_time(secs: i64) -> String {
    dt::v0_time(u64::try_from(secs).unwrap_or(0).saturating_mul(1000))
}

/// A file, as 0.x describes one.
fn file_v0(path: &str, entry: &ih2_guest_agent::DirEntry) -> Value {
    let mode = entry.mode & 0o7777;
    json!({
        "name": entry.name,
        "path": path,
        "isDir": entry.kind == ih2_guest_agent::DirEntryKind::Dir,
        "size": entry.size,
        "modTime": file_time(entry.mtime_secs),
        "modifiedAt": file_time(entry.mtime_secs),
        "mode": permissions_text(entry.kind, mode),
        "permissions": format!("{mode:o}"),
        "owner": entry.uid.to_string(),
        "group": entry.gid.to_string(),
    })
}

/// A file, as 2.x describes one.
fn file_v2(path: &str, entry: &ih2_guest_agent::DirEntry) -> Value {
    let mode = entry.mode & 0o7777;
    let mut out = file_v0(path, entry);
    out["permissions"] = Value::String(format!("{mode:04o}"));
    out
}

fn named(mut entry: ih2_guest_agent::DirEntry, path: &str) -> ih2_guest_agent::DirEntry {
    if entry.name.is_empty() || entry.name.contains('/') {
        entry.name = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or("/")
            .to_string();
    }
    entry
}

async fn stat(vm: &AgentVM, path: &str) -> Result<ih2_guest_agent::DirEntry, ApiError> {
    vm.stat_in_guest(path, true, FS_TIMEOUT)
        .await
        .map(|e| named(e, path))
        .map_err(|e| guest_error(&format!("path {path}"), &e))
}

async fn list(
    vm: &AgentVM,
    dir: &str,
) -> Result<Vec<(String, ih2_guest_agent::DirEntry)>, ApiError> {
    let (entries, _truncated) = vm
        .list_dir_in_guest(dir, 10_000, FS_TIMEOUT)
        .await
        .map_err(|e| guest_error(&format!("directory {dir}"), &e))?;
    Ok(entries
        .into_iter()
        .map(|e| {
            let path = format!("{}/{}", dir.trim_end_matches('/'), e.name);
            (path, e)
        })
        .collect())
}

fn parse_mode(text: Option<&String>, default: u32) -> Result<u32, ApiError> {
    match text {
        None => Ok(default),
        Some(t) => u32::from_str_radix(t.trim_start_matches("0o"), 8)
            .ok()
            .filter(|m| *m <= 0o7777)
            .ok_or_else(|| ApiError::new(400, format!("mode {t} is not octal"))),
    }
}

// ------------------------------------------------------------ toolbox

/// A toolbox call, taken apart.
struct Call {
    method: Method,
    parts: Vec<String>,
    query: HashMap<String, String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
    upgrade: Option<WebSocketUpgrade>,
}

async fn take_apart(rest: &str, request: Request) -> Result<Call, ApiError> {
    let (mut head, body) = request.into_parts();
    let query = query_map(&head.uri);
    let upgrade = if head
        .headers
        .get(header::UPGRADE)
        .is_some_and(|u| u.as_bytes().eq_ignore_ascii_case(b"websocket"))
    {
        WebSocketUpgrade::from_request_parts(&mut head, &())
            .await
            .ok()
    } else {
        None
    };
    let body = axum::body::to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|e| ApiError::new(413, format!("request body: {e}")))?;
    Ok(Call {
        method: head.method,
        parts: rest
            .split('/')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
        query,
        headers: head.headers,
        body,
        upgrade,
    })
}

fn json_body(call: &Call) -> Result<Value, ApiError> {
    if call.body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&call.body).map_err(|e| ApiError::new(400, format!("body: {e}")))
}

fn env_of(value: Option<&Value>) -> BTreeMap<String, String> {
    value
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str().map_or_else(|| v.to_string(), str::to_string),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn toolbox_v0(
    State(state): State<Arc<AppState>>,
    Path((id, rest)): Path<(String, String)>,
    request: Request,
) -> Response {
    let call = match take_apart(&rest, request).await {
        Ok(call) => call,
        Err(e) => return v0_error(&e),
    };
    if let Err(e) = team_may_use(&state, &id, &call.headers) {
        return v0_error(&e);
    }
    match toolbox_v0_call(&state, &id, call).await {
        Ok(response) => response,
        Err(e) => v0_error(&e),
    }
}

#[allow(clippy::too_many_lines)]
async fn toolbox_v0_call(state: &AppState, id: &str, call: Call) -> Result<Response, ApiError> {
    let parts: Vec<&str> = call.parts.iter().map(String::as_str).collect();
    let method = call.method.as_str();
    // Calls that need no guest.
    match (method, parts.as_slice()) {
        (_, ["version"]) => return Ok(ok(json!({ "version": "ironhypervisor" }))),
        ("POST", ["process", "session"]) => {
            record(state, id).ok_or_else(|| not_found(id))?;
            let body = json_body(&call)?;
            let session = body
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::new(400, "give a sessionId"))?
                .to_string();
            let mut sessions = SESSIONS_V0.lock();
            let mine = sessions.entry(id.to_string()).or_default();
            if mine.contains_key(&session) {
                return Err(ApiError::new(409, "session already exists"));
            }
            mine.insert(session, Vec::new());
            return Ok((StatusCode::CREATED, Json(json!({}))).into_response());
        }
        ("GET", ["process", "session"]) => {
            let sessions = SESSIONS_V0.lock().get(id).cloned().unwrap_or_default();
            let out: Vec<Value> = sessions
                .iter()
                .map(|(name, ids)| {
                    json!({ "sessionId": name, "commands": ids.iter().map(|c| command_v0(id, c)).collect::<Vec<_>>() })
                })
                .collect();
            return Ok(ok(Value::Array(out)));
        }
        _ => {}
    }
    if parts.first() == Some(&"process") && parts.get(1) == Some(&"session") && parts.len() >= 3 {
        let session = parts[2].to_string();
        let known = SESSIONS_V0
            .lock()
            .get(id)
            .is_some_and(|s| s.contains_key(&session));
        if !known {
            return Err(ApiError::new(404, format!("session {session} not found")));
        }
        let rest = &parts[3..];
        match (method, rest) {
            ("GET", []) => {
                let ids = SESSIONS_V0
                    .lock()
                    .get(id)
                    .and_then(|s| s.get(&session).cloned())
                    .unwrap_or_default();
                return Ok(ok(json!({
                    "sessionId": session,
                    "commands": ids.iter().map(|c| command_v0(id, c)).collect::<Vec<_>>(),
                })));
            }
            ("DELETE", []) => {
                if let Some(s) = SESSIONS_V0.lock().get_mut(id) {
                    s.remove(&session);
                }
                if let Ok((vm, _active)) = guest(state, id) {
                    drop_session_state(&vm, &format!("v0-{session}")).await;
                }
                return Ok(ok(json!({})));
            }
            ("POST", ["exec"]) => {
                let body = json_body(&call)?;
                let command = body
                    .get("command")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ApiError::new(400, "give a command"))?
                    .to_string();
                let background = body
                    .get("runAsync")
                    .or_else(|| body.get("async"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let (vm, active) = guest(state, id)?;
                let facts = facts(&vm, id).await?;
                let cid = new_id();
                let script = dt::session_script(
                    &command,
                    &format!("v0-{session}"),
                    None,
                    &BTreeMap::new(),
                    false,
                );
                if let Some(s) = SESSIONS_V0.lock().get_mut(id) {
                    s.entry(session.clone()).or_default().push(cid.clone());
                }
                start_command(
                    vm,
                    active,
                    facts,
                    id,
                    &cid,
                    &command,
                    Some(session),
                    None,
                    script,
                    command_timeout(None),
                );
                if background {
                    return Ok(ok(json!({ "cmdId": cid })));
                }
                let done = finished(id, &cid)
                    .await
                    .ok_or_else(|| ApiError::new(500, "the command's record is gone"))?;
                return Ok(ok(json!({
                    "cmdId": cid,
                    "exitCode": done.exit_code,
                    "output": format!("{}{}", done.stdout, done.stderr),
                    "stdout": done.stdout,
                    "stderr": done.stderr,
                })));
            }
            (_, ["command", cid, more @ ..]) => {
                let cid = (*cid).to_string();
                let found = recall(id, &cid)
                    .ok_or_else(|| ApiError::new(404, format!("command {cid} not found")))?;
                match (method, more) {
                    ("GET", []) => {
                        return Ok(ok(json!({
                            "id": cid, "command": found.command, "exitCode": found.exit_code,
                        })))
                    }
                    ("GET", ["logs"]) if truthy(call.query.get("follow")) => {
                        let Some(upgrade) = call.upgrade else {
                            return Err(ApiError::new(400, "WebSocket upgrade required"));
                        };
                        let sandbox = id.to_string();
                        return Ok(
                            upgrade.on_upgrade(move |socket| stream_logs_v0(socket, sandbox, cid))
                        );
                    }
                    ("GET", ["logs"]) => {
                        let found = hold(id, &cid, Duration::ZERO).await.unwrap_or(found);
                        return Ok(ok(json!({
                            "output": format!("{}{}", found.stdout, found.stderr),
                            "stdout": found.stdout,
                            "stderr": found.stderr,
                        })));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        return Err(unsupported_v0(&call));
    }

    let (vm, active) = guest(state, id)?;
    let facts = facts(&vm, id).await?;
    if parts.starts_with(&["process", "pty"]) {
        return pty::route(id, vm, active, &facts, call).await;
    }
    match (method, parts.as_slice()) {
        ("GET", ["process", "interpreter", "execute"]) => {
            let upgrade = call
                .upgrade
                .ok_or_else(|| ApiError::new(400, "WebSocket upgrade required"))?;
            Ok(upgrade.on_upgrade(move |socket| {
                dt::interpreter_socket(socket, move |body| async move {
                    let _active = active;
                    tools::interpreter(&vm, &facts, "execute", body).await
                })
            }))
        }
        ("POST", ["process", "execute"]) => {
            let body = json_body(&call)?;
            let command = body
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::new(400, "give a command"))?;
            let cwd = body.get("cwd").and_then(Value::as_str);
            let env = env_of(body.get("envs"));
            let timeout = command_timeout(body.get("timeout").and_then(Value::as_u64));
            let script = dt::oneoff_script(command, cwd, &env, true);
            let hist_n = crate::history::begin(
                id,
                crate::history::Begun {
                    source: "daytona",
                    cmd: command.to_string(),
                    cwd,
                    user: None,
                    tag: None,
                    pid: None,
                    pty: false,
                },
            );
            let ran = match run(&vm, &facts, script, timeout).await {
                Ok(ran) => {
                    crate::history::printed(id, hist_n, &ran.stdout, &ran.stderr, (0, 0));
                    let timed_out = ran
                        .timed_out
                        .then_some("it ran past its timeout and was killed");
                    crate::history::ended(id, hist_n, Some(ran.exit_code), None, timed_out);
                    ran
                }
                Err(e) => {
                    crate::history::ended(id, hist_n, None, None, Some(&e.message));
                    return Err(e);
                }
            };
            drop(active);
            Ok(ok(
                json!({ "exitCode": ran.exit_code, "result": ran.stdout }),
            ))
        }
        ("POST", ["files", "bulk-upload"]) => {
            let content_type = call
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .unwrap_or_default();
            let parts = dt::multipart_parts(content_type, &call.body)?;
            let field = |name: &str| parts.iter().find(|p| p.name == name);
            let mut i = 0;
            while let Some(path) = field(&format!("files[{i}].path")) {
                let path = guest_path(&facts, &String::from_utf8_lossy(&path.data));
                let data = field(&format!("files[{i}].file"))
                    .map(|p| p.data.clone())
                    .unwrap_or_default();
                vm.write_file_in_guest(&path, data, FILE_TIMEOUT)
                    .await
                    .map_err(|e| guest_error(&format!("writing {path}"), &e))?;
                i += 1;
            }
            Ok(ok(json!({})))
        }
        ("POST", ["files", "bulk-download"]) => {
            const MAX_BULK_DOWNLOAD_PATHS: usize = 256;
            let body = json_body(&call)?;
            let paths: Vec<&str> = body
                .get("paths")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if paths.len() > MAX_BULK_DOWNLOAD_PATHS {
                return Err(ApiError::new(
                    400,
                    format!("bulk-download accepts at most {MAX_BULK_DOWNLOAD_PATHS} paths"),
                ));
            }
            let mut out = Vec::with_capacity(paths.len());
            let mut total_bytes: u64 = 0;
            for path in paths {
                let remaining = READ_LIMIT.saturating_sub(total_bytes);
                if remaining == 0 {
                    return Err(ApiError::new(
                        413,
                        format!("bulk-download exceeds {READ_LIMIT} byte total limit"),
                    ));
                }
                let full = guest_path(&facts, path);
                match vm.read_file_in_guest(&full, remaining, FILE_TIMEOUT).await {
                    Ok(data) => {
                        total_bytes = total_bytes.saturating_add(data.len() as u64);
                        out.push((
                            "file".to_string(),
                            Some(path.to_string()),
                            "application/octet-stream".to_string(),
                            data,
                        ));
                    }
                    Err(_) => out.push((
                        "error".to_string(),
                        Some(path.to_string()),
                        "application/json".to_string(),
                        json!({ "message": format!("file not found: {path}"), "statusCode": 404, "code": "FILE_NOT_FOUND" })
                            .to_string()
                            .into_bytes(),
                    )),
                }
            }
            let (content_type, body) = dt::multipart_body(&out);
            Ok(([(header::CONTENT_TYPE, content_type)], body).into_response())
        }
        ("GET", ["files", "download"]) => {
            let path = guest_path(&facts, call.query.get("path").map_or("", String::as_str));
            let data = vm
                .read_file_in_guest(&path, READ_LIMIT, FILE_TIMEOUT)
                .await
                .map_err(|_| ApiError::new(404, "file not found"))?;
            Ok(([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response())
        }
        ("GET", ["files", "info"]) => {
            let path = guest_path(&facts, call.query.get("path").map_or("", String::as_str));
            let entry = stat(&vm, &path).await?;
            let mut info = file_v0(&path, &entry);
            if let Some(o) = info.as_object_mut() {
                o.remove("path");
            }
            Ok(ok(info))
        }
        ("GET", ["files"]) => {
            let path = guest_path(&facts, call.query.get("path").map_or("", String::as_str));
            let entries = list(&vm, &path).await?;
            Ok(ok(Value::Array(
                entries
                    .iter()
                    .map(|(p, e)| {
                        let mut info = file_v0(p, e);
                        if let Some(o) = info.as_object_mut() {
                            o.remove("path");
                        }
                        info
                    })
                    .collect(),
            )))
        }
        ("POST", ["files", "folder"]) => {
            let path = guest_path(&facts, call.query.get("path").map_or("", String::as_str));
            let mode = parse_mode(call.query.get("mode"), 0o755)?;
            vm.make_dir_in_guest(&path, true, None, Some(mode), FS_TIMEOUT)
                .await
                .map_err(|e| guest_error(&format!("creating {path}"), &e))?;
            Ok(ok(json!({})))
        }
        ("DELETE", ["files"]) => {
            let path = guest_path(&facts, call.query.get("path").map_or("", String::as_str));
            stat(&vm, &path).await?;
            vm.remove_in_guest(
                &path,
                truthy(call.query.get("recursive")),
                false,
                FS_TIMEOUT,
            )
            .await
            .map_err(|e| guest_error(&format!("removing {path}"), &e))?;
            Ok(ok(json!({})))
        }
        ("GET", ["work-dir"]) => Ok(ok(json!({ "dir": facts.workdir }))),
        ("GET", ["user-home-dir"]) => Ok(ok(json!({ "dir": facts.home }))),
        (method, parts) if tools::handles(method, parts) => {
            tools::call_v0(&vm, &facts, &call).await
        }
        _ => Err(unsupported_v0(&call)),
    }
}

fn unsupported_v0(call: &Call) -> ApiError {
    ApiError::new(
        501,
        format!(
            "not supported by IronHypervisor: toolbox {} /{}",
            call.method,
            call.parts.join("/")
        ),
    )
}

fn command_v0(sandbox: &str, cid: &str) -> Value {
    match recall(sandbox, cid) {
        Some(r) => json!({ "id": cid, "command": r.command, "exitCode": r.exit_code }),
        None => json!({ "id": cid, "command": "" }),
    }
}

/// The 0.x log WebSocket: stdout and stderr frames, sent once the command
/// has ended, then a close.
async fn stream_logs_v0(mut socket: WebSocket, sandbox: String, cid: String) {
    let Some(done) = finished(&sandbox, &cid).await else {
        let _ = socket.send(Message::Close(None)).await;
        return;
    };
    for (prefix, text) in [
        (b"\x01\x01\x01", &done.stdout),
        (b"\x02\x02\x02", &done.stderr),
    ] {
        if text.is_empty() {
            continue;
        }
        let mut frame = prefix.to_vec();
        frame.extend_from_slice(text.as_bytes());
        if socket.send(Message::Binary(frame.into())).await.is_err() {
            return;
        }
    }
    let _ = socket
        .send(Message::Close(Some(axum::extract::ws::CloseFrame {
            code: 1000,
            reason: "".into(),
        })))
        .await;
}

async fn toolbox_v2(
    State(state): State<Arc<AppState>>,
    Path((id, rest)): Path<(String, String)>,
    request: Request,
) -> Response {
    let call = match take_apart(&rest, request).await {
        Ok(call) => call,
        Err(e) => return v2_error(&e),
    };
    if let Err(e) = team_may_use(&state, &id, &call.headers) {
        return v2_error(&e);
    }
    match toolbox_v2_call(&state, &id, call).await {
        Ok(response) => response,
        Err(e) => v2_error(&e),
    }
}

/// A command as 2.x's ProcessDto.
fn process_v2(id: &str, r: &Record) -> Value {
    let done = r.exit_code.is_some();
    let mut out = json!({
        "id": id,
        "kind": "exec",
        "state": if done { "terminal" } else { "running" },
        "createdAt": dt::v2_time(r.started_ms),
        "cwd": r.cwd.clone().unwrap_or_else(|| "/".into()),
        "keepLogs": "on_exit_ttl",
        "stdin": "closed",
        "truncatedHead": false,
        "shellCommand": r.command,
    });
    if let Some(s) = &r.session {
        out["sessionId"] = Value::String(s.clone());
    }
    if r.timeout_ms > 0 && r.timeout_ms < crate::MAX_TIMEOUT_SECS * 1000 {
        out["timeoutMs"] = json!(r.timeout_ms);
    }
    if let Some(code) = r.exit_code {
        out["exitCode"] = json!(code);
        out["exitedAt"] = Value::String(dt::v2_time(r.ended_ms.unwrap_or_else(crate::now_ms)));
        out["reason"] = Value::String(if r.timed_out { "timed_out" } else { "exited" }.into());
        out["lastCursor"] = Value::String(frames_v2(r).len().to_string());
    }
    out
}

fn frames_v2(r: &Record) -> Vec<Value> {
    let at = r.ended_ms.unwrap_or_else(crate::now_ms);
    let mut frames = Vec::new();
    for (channel, data) in [("stdout", &r.stdout), ("stderr", &r.stderr)] {
        if !data.is_empty() {
            frames.push(json!({
                "channel": channel, "cursor": (frames.len() + 1).to_string(),
                "data": data, "timestamp": at,
            }));
        }
    }
    frames
}

fn logs_page_v2(r: &Record, cursor: u64) -> Value {
    let done = r.exit_code.is_some();
    let frames: Vec<Value> = if done {
        frames_v2(r)
            .into_iter()
            .filter(|f| {
                f["cursor"]
                    .as_str()
                    .and_then(|c| c.parse::<u64>().ok())
                    .is_some_and(|c| c > cursor)
            })
            .collect()
    } else {
        Vec::new()
    };
    let next = frames
        .last()
        .and_then(|f| f["cursor"].as_str().map(str::to_string))
        .unwrap_or_else(|| cursor.to_string());
    json!({ "eof": done, "frames": frames, "nextCursor": next, "truncatedHead": false })
}

fn session_process_v2(id: &str, s: &SessionV2) -> Value {
    json!({
        "id": id, "kind": "session", "state": "running", "createdAt": dt::v2_time(s.created_ms),
        "cwd": s.cwd.clone().unwrap_or_else(|| "/".into()), "keepLogs": "on_exit_ttl",
        "stdin": "closed", "truncatedHead": false,
    })
}

fn wait_ms(query: &HashMap<String, String>, key: &str) -> Option<u64> {
    query.get(key).and_then(|v| v.parse().ok())
}

#[allow(clippy::too_many_lines)]
async fn toolbox_v2_call(state: &AppState, id: &str, call: Call) -> Result<Response, ApiError> {
    let parts: Vec<&str> = call.parts.iter().map(String::as_str).collect();
    let method = call.method.as_str();
    if parts.first() == Some(&"processes") {
        if let (Some(pid), "POST" | "GET" | "DELETE") = (parts.get(1), method) {
            let pid = (*pid).to_string();
            let session = SESSIONS_V2
                .lock()
                .get(&(id.to_string(), pid.clone()))
                .cloned();
            if let Some(session) = session {
                return match (method, &parts[2..]) {
                    ("GET", []) => Ok(ok(session_process_v2(&pid, &session))),
                    ("DELETE", []) => {
                        SESSIONS_V2.lock().remove(&(id.to_string(), pid.clone()));
                        if let Ok((vm, _active)) = guest(state, id) {
                            drop_session_state(&vm, &format!("v2-{pid}")).await;
                        }
                        Ok(ok(json!({})))
                    }
                    _ => Err(ApiError::new(
                        501,
                        format!(
                            "not supported for a session process: {}",
                            parts[2..].join("/")
                        ),
                    )),
                };
            }
            let found = recall(id, &pid)
                .ok_or_else(|| ApiError::new(404, format!("process {pid} not found")))?;
            return match (method, &parts[2..]) {
                ("GET", []) => {
                    let r = hold(id, &pid, Duration::from_millis(1))
                        .await
                        .unwrap_or(found);
                    Ok(ok(process_v2(&pid, &r)))
                }
                ("DELETE", []) => {
                    forget(id, &pid);
                    Ok(ok(json!({})))
                }
                ("GET", ["wait"]) => {
                    let wait = wait_ms(&call.query, "timeoutMs")
                        .filter(|w| *w > 0)
                        .map_or(HOLD_MAX, Duration::from_millis);
                    let r = hold(id, &pid, wait).await.unwrap_or(found);
                    Ok(ok(match r.exit_code {
                        None => json!({ "reason": "timed_out" }),
                        Some(code) => json!({
                            "exitCode": code,
                            "reason": if r.timed_out { "timed_out" } else { "exited" },
                        }),
                    }))
                }
                ("GET", ["logs"]) if truthy(call.query.get("follow")) => {
                    let r = finished(id, &pid).await.unwrap_or(found);
                    let cursor = wait_ms(&call.query, "cursor").unwrap_or(0);
                    let mut events = String::new();
                    let frames = frames_v2(&r);
                    let last = frames.len().to_string();
                    for f in frames.into_iter().filter(|f| {
                        f["cursor"]
                            .as_str()
                            .and_then(|c| c.parse::<u64>().ok())
                            .is_some_and(|c| c > cursor)
                    }) {
                        events.push_str(&format!("event: log\ndata: {f}\n\n"));
                    }
                    let mut state_event = process_v2(&pid, &r);
                    state_event["cursor"] = Value::String(last.clone());
                    events.push_str(&format!("event: state\ndata: {state_event}\n\n"));
                    events.push_str(&format!(
                        "event: eof\ndata: {}\n\n",
                        json!({ "cursor": last })
                    ));
                    Ok(([(header::CONTENT_TYPE, "text/event-stream")], events).into_response())
                }
                ("GET", ["logs"]) => {
                    let r = hold(id, &pid, Duration::from_millis(1))
                        .await
                        .unwrap_or(found);
                    let cursor = wait_ms(&call.query, "cursor").unwrap_or(0);
                    Ok(ok(logs_page_v2(&r, cursor)))
                }
                _ => Err(unsupported_v2(&call)),
            };
        }
        if method == "POST" && parts.len() == 1 {
            return start_process_v2(state, id, &call).await;
        }
    }
    if parts.first() == Some(&"files") {
        let (vm, _active) = guest(state, id)?;
        let facts = facts(&vm, id).await?;
        let path = guest_path(&facts, call.query.get("path").map_or("", String::as_str));
        return match (method, parts.as_slice()) {
            ("GET", ["files", "download"]) => {
                let data = vm
                    .read_file_in_guest(&path, READ_LIMIT, FILE_TIMEOUT)
                    .await
                    .map_err(|_| ApiError::new(404, format!("file not found: {path}")))?;
                Ok(([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response())
            }
            ("POST", ["files", "upload"]) => {
                let content_type = call
                    .headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or_default();
                let data = dt::multipart_parts(content_type, &call.body)?
                    .into_iter()
                    .find(|p| p.name == "file")
                    .map(|p| p.data)
                    .unwrap_or_default();
                let size = data.len();
                vm.write_file_in_guest(&path, data, FILE_TIMEOUT)
                    .await
                    .map_err(|e| guest_error(&format!("writing {path}"), &e))?;
                Ok(ok(json!({ "path": path, "size": size })))
            }
            ("GET", ["files", "info"]) => {
                let entry = stat(&vm, &path).await?;
                Ok(ok(file_v2(&path, &entry)))
            }
            ("GET", ["files"]) => {
                let entries = list(&vm, &path).await?;
                Ok(ok(json!({
                    "items": entries.iter().map(|(p, e)| file_v2(p, e)).collect::<Vec<_>>(),
                    "next_cursor": null,
                })))
            }
            ("POST", ["files", "folder"]) => {
                let mode = parse_mode(call.query.get("mode"), 0o755)?;
                vm.make_dir_in_guest(&path, true, None, Some(mode), FS_TIMEOUT)
                    .await
                    .map_err(|e| guest_error(&format!("creating {path}"), &e))?;
                Ok(ok(json!({})))
            }
            ("DELETE", ["files"]) => {
                stat(&vm, &path).await?;
                vm.remove_in_guest(
                    &path,
                    truthy(call.query.get("recursive")),
                    false,
                    FS_TIMEOUT,
                )
                .await
                .map_err(|e| guest_error(&format!("removing {path}"), &e))?;
                Ok(ok(json!({})))
            }
            _ => Err(unsupported_v2(&call)),
        };
    }
    Err(unsupported_v2(&call))
}

async fn start_process_v2(state: &AppState, id: &str, call: &Call) -> Result<Response, ApiError> {
    let body = json_body(call)?;
    let kind = body.get("kind").and_then(Value::as_str).unwrap_or("exec");
    record(state, id).ok_or_else(|| not_found(id))?;
    if kind == "session" {
        let pid = format!("ses_{}", &new_id()[..20]);
        let session = SessionV2 {
            cwd: body.get("cwd").and_then(Value::as_str).map(str::to_string),
            env: env_of(body.get("env")),
            created_ms: crate::now_ms(),
        };
        let out = session_process_v2(&pid, &session);
        SESSIONS_V2.lock().insert((id.to_string(), pid), session);
        return Ok(ok(out));
    }
    if kind != "exec" {
        return Err(ApiError::new(
            501,
            format!("process kind {kind} is not supported"),
        ));
    }
    if body.get("stdin").and_then(Value::as_str) == Some("open") {
        return Err(ApiError::new(501, "stdin=open is not supported"));
    }
    let command = match (
        body.get("shellCommand").and_then(Value::as_str),
        body.get("argv").and_then(Value::as_array),
    ) {
        (Some(c), _) => c.to_string(),
        (None, Some(argv)) => argv
            .iter()
            .map(|a| dt::sh_quote(a.as_str().unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(" "),
        (None, None) => return Err(ApiError::new(400, "give shellCommand or argv")),
    };
    let env = env_of(body.get("env"));
    let cwd = body.get("cwd").and_then(Value::as_str).map(str::to_string);
    let timeout_ms = body.get("timeoutMs").and_then(Value::as_u64).unwrap_or(0);
    let timeout = command_timeout((timeout_ms > 0).then(|| timeout_ms.div_ceil(1000)));
    let session_id = body
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let script = match &session_id {
        Some(ses) => {
            let session = SESSIONS_V2
                .lock()
                .get(&(id.to_string(), ses.clone()))
                .cloned()
                .ok_or_else(|| ApiError::new(404, format!("session {ses} not found")))?;
            // The command's own env is set before the session's state.
            format!(
                "{}{}",
                dt::preamble(None, &env),
                dt::session_script(
                    &command,
                    &format!("v2-{ses}"),
                    session.cwd.as_deref(),
                    &session.env,
                    false
                )
            )
        }
        None => dt::oneoff_script(&command, cwd.as_deref(), &env, false),
    };
    let (vm, active) = guest(state, id)?;
    let facts = facts(&vm, id).await?;
    let pid = new_id();
    start_command(
        vm, active, facts, id, &pid, &command, session_id, cwd, script, timeout,
    );
    let record = match wait_ms(&call.query, "waitMs") {
        Some(wait) => hold(id, &pid, Duration::from_millis(wait.max(1))).await,
        None => recall(id, &pid),
    }
    .ok_or_else(|| ApiError::new(500, "the command's record is gone"))?;
    let mut out = process_v2(&pid, &record);
    if call.query.get("logs").map(String::as_str) == Some("text") && record.exit_code.is_some() {
        out["logs"] = logs_page_v2(&record, 0);
    }
    Ok(ok(out))
}

fn unsupported_v2(call: &Call) -> ApiError {
    ApiError::new(
        501,
        format!(
            "not supported by IronHypervisor: toolbox {} /{}",
            call.method,
            call.parts.join("/")
        ),
    )
}

/// Forget a sandbox's records when it ends; called from where sandboxes
/// end.
pub(crate) fn sandbox_ended(sandbox: &str) {
    forget_sandbox(sandbox);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_read_as_ls_would_show_them() {
        use ih2_guest_agent::{DirEntry, DirEntryKind};
        let e = DirEntry {
            name: "a.txt".into(),
            kind: DirEntryKind::File,
            size: 3,
            mode: 0o100_644,
            uid: 0,
            gid: 0,
            mtime_secs: 1_700_000_000,
        };
        let v0 = file_v0("/w/a.txt", &e);
        assert_eq!(v0["mode"], "-rw-r--r--");
        assert_eq!(v0["permissions"], "644");
        assert_eq!(v0["isDir"], false);
        assert_eq!(v0["modTime"], "2023-11-14T22:13:20.000Z");
        assert_eq!(file_v2("/w/a.txt", &e)["permissions"], "0644");
        assert_eq!(permissions_text(DirEntryKind::Dir, 0o755), "drwxr-xr-x");
        assert_eq!(parse_mode(Some(&"0755".to_string()), 0).unwrap(), 0o755);
        assert!(parse_mode(Some(&"9".to_string()), 0).is_err());
    }

    #[test]
    fn a_relative_path_is_the_working_directorys() {
        let f = Facts {
            workdir: "/app".into(),
            home: "/root".into(),
            shell: "/bin/sh".into(),
        };
        assert_eq!(guest_path(&f, "x/y"), "/app/x/y");
        assert_eq!(guest_path(&f, "/x"), "/x");
        assert_eq!(guest_path(&f, ""), "/app");
    }

    #[tokio::test]
    async fn a_held_command_answers_when_it_ends_or_when_the_hold_does() {
        let (tx, rx) = watch::channel(false);
        remember(
            "s-test",
            "c1",
            Record {
                command: "x".into(),
                session: None,
                cwd: None,
                started_ms: 1,
                ended_ms: None,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                timeout_ms: 0,
                done: rx,
            },
        );
        let r = hold("s-test", "c1", Duration::from_millis(20))
            .await
            .unwrap();
        assert!(r.exit_code.is_none());
        let waiter = tokio::spawn(async { finished("s-test", "c1").await });
        {
            let mut records = RECORDS.lock();
            let r = records
                .by_key
                .get_mut(&("s-test".to_string(), "c1".to_string()))
                .unwrap();
            r.exit_code = Some(3);
            r.stdout = "out".into();
        }
        tx.send(true).unwrap();
        let r = waiter.await.unwrap().unwrap();
        assert_eq!(r.exit_code, Some(3));
        let page = logs_page_v2(&r, 0);
        assert_eq!(page["eof"], true);
        assert_eq!(page["frames"][0]["data"], "out");
        assert_eq!(process_v2("c1", &r)["state"], "terminal");
        forget_sandbox("s-test");
        assert!(recall("s-test", "c1").is_none());
    }
}
