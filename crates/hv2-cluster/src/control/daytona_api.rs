//! Daytona's API on the control plane: the 0.x main API under `/api`, the
//! 2.x one under `/api/v2`, and each sandbox's toolbox under both, relayed
//! to the sandbox's node. The official `daytona` SDKs work against it with
//! a HyperMachine API key, which they send as `Authorization: Bearer`.
//!
//! What is shared with the node is in [`crate::daytona`]. Here every request
//! has been through the key check: a sandbox is made through the same
//! placement as an E2B create, owned by the caller's team, and a caller sees
//! and reaches only the sandboxes it may (another's reads as absent). A
//! create from a registry image builds it into a template on every node
//! first, which needs the `templates` scope as well.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Extension, Json, Router};
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::key_api::KeyCaller;
use super::{ControlPlane, CreatorPrincipal, CreatorTeam, SandboxAccess, CLUSTER_TOKEN_HEADER};
use crate::daytona::{self as dt, ApiError, CreatePlan, Source};
use crate::model::SandboxRecord;
use crate::ownership::RequestTeam;

/// Longest a create waits for its image to be built on the nodes.
const BUILD_WAIT: Duration = Duration::from_secs(30 * 60);
/// Largest toolbox request body: an upload.
const BODY_LIMIT: usize = 512 * 1024 * 1024;

/// The routes, inside the key check.
pub(super) fn router() -> Router<Arc<ControlPlane>> {
    Router::new()
        .route("/api/sandbox", post(create_v0).get(list_v0))
        .route("/api/sandbox/paginated", get(list_v0))
        .route("/api/sandbox/{id}", get(get_v0).delete(delete_v0))
        .route("/api/sandbox/{id}/{action}", any(action_v0))
        .route("/api/sandbox/{id}/{action}/{arg}", any(action_v0_arg))
        .route("/api/object-storage/push-access", any(push_access))
        .route(
            "/api/toolbox/{id}/{*rest}",
            any(toolbox_v0).layer(axum::extract::DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route("/api/v2/sandboxes", post(create_v2).get(list_v2))
        .route("/api/v2/sandboxes/search", get(search_v2))
        .route("/api/v2/sandboxes/{id}", get(get_v2).delete(delete_v2))
        .route("/api/v2/sandboxes/{id}/{action}", any(action_v2))
        .route("/api/v2/images", post(image_create_v2))
        .route("/api/v2/images/{id}", get(image_get_v2))
        .route(
            "/api/v2/toolbox/{id}/{*rest}",
            any(toolbox_v2).layer(axum::extract::DefaultBodyLimit::max(BODY_LIMIT)),
        )
}

/// The SDKs send their key as `Authorization: Bearer <key>`; the key check
/// reads `x-api-key`. On Daytona's paths, a bearer that is not a session
/// (`hms1.`, which the key check reads itself) becomes the key, unless one
/// was sent as well.
pub(super) async fn bearer_as_key(mut request: Request, next: Next) -> Response {
    if let Some(key) = key_from_bearer(request.uri().path(), request.headers()) {
        request.headers_mut().insert("x-api-key", key);
        request.headers_mut().remove(header::AUTHORIZATION);
    }
    next.run(request).await
}

/// The key a request to `path` carries as a bearer, for [`bearer_as_key`].
fn key_from_bearer(path: &str, headers: &HeaderMap) -> Option<HeaderValue> {
    if !(path == "/api" || path.starts_with("/api/")) || headers.contains_key("x-api-key") {
        return None;
    }
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let session = crate::sso::SESSION_BEARER_PREFIX;
    if value
        .get(..session.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(session))
    {
        return None;
    }
    let (scheme, key) = value.split_once(' ')?;
    let key = key.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || key.is_empty() {
        return None;
    }
    HeaderValue::from_str(key).ok()
}

// ------------------------------------------------------------ helpers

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

fn unavailable(e: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %e, "Daytona API: the cluster store failed");
    ApiError::new(503, "the cluster store is unavailable")
}

/// What the key check says about the caller.
#[derive(Clone)]
struct Caller {
    access: SandboxAccess,
    principal: Option<crate::ownership::OwnerId>,
    team: Option<crate::ownership::TeamId>,
    may_build: bool,
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let missing = || {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the key check did not run",
            )
                .into_response()
        };
        let access = parts
            .extensions
            .get::<SandboxAccess>()
            .cloned()
            .ok_or_else(missing)?;
        let principal = parts
            .extensions
            .get::<CreatorPrincipal>()
            .and_then(|p| p.0.clone());
        let team = parts
            .extensions
            .get::<CreatorTeam>()
            .and_then(|t| t.0.clone());
        let may_build = parts
            .extensions
            .get::<KeyCaller>()
            .is_some_and(KeyCaller::may_build_templates);
        Ok(Self {
            access,
            principal,
            team,
            may_build,
        })
    }
}

/// A sandbox the caller may see.
async fn visible(
    control: &ControlPlane,
    caller: &Caller,
    id: &str,
) -> Result<SandboxRecord, ApiError> {
    match control.store.sandbox(id).await {
        Ok(Some(record)) if caller.access.allows(&record) => Ok(record),
        Ok(_) => Err(not_found(id)),
        Err(e) => Err(unavailable(e)),
    }
}

/// Every sandbox the caller may see that carries `labels`, oldest first.
async fn visible_all(
    control: &ControlPlane,
    caller: &Caller,
    labels: Option<&str>,
) -> Result<Vec<SandboxRecord>, ApiError> {
    let wanted = dt::labels_filter(labels)?;
    let mut records: Vec<SandboxRecord> = control
        .store
        .sandboxes()
        .await
        .map_err(unavailable)?
        .into_iter()
        .filter(|r| caller.access.allows(r) && dt::has_labels(r, &wanted))
        .collect();
    records.sort_by(|a, b| (a.started_at_ms, &a.sandbox_id).cmp(&(b.started_at_ms, &b.sandbox_id)));
    Ok(records)
}

fn labels_of(uri: &Uri) -> Option<String> {
    uri.query().and_then(|q| {
        form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "labels")
            .map(|(_, v)| v.into_owned())
    })
}

/// A request to the sandbox's node, through [`super::forward`]: the same
/// node choice, cluster token and store clean-up as an E2B route.
async fn relay(
    control: &Arc<ControlPlane>,
    caller: &Caller,
    id: &str,
    method: Method,
    path_and_query: &str,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut parameters = BTreeMap::new();
    parameters.insert("id".to_string(), id.to_string());
    let Ok(uri) = path_and_query.parse::<Uri>() else {
        return v0_error(&ApiError::new(400, "invalid request path"));
    };
    super::forward(
        State(Arc::clone(control)),
        Extension(caller.access.clone()),
        Path(parameters),
        method,
        uri,
        headers,
        body,
    )
    .await
}

async fn relay_json(
    control: &Arc<ControlPlane>,
    caller: &Caller,
    id: &str,
    method: Method,
    path: &str,
    body: &'static str,
) -> Result<Value, ApiError> {
    let mut headers = HeaderMap::new();
    if !body.is_empty() {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    let response = relay(
        control,
        caller,
        id,
        method,
        path,
        headers,
        Bytes::from_static(body.as_bytes()),
    )
    .await;
    let code = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 << 20)
        .await
        .map_err(|e| ApiError::new(502, format!("the node's answer: {e}")))?;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if code.is_success() {
        Ok(value)
    } else {
        let message = value.get("message").and_then(Value::as_str).map_or_else(
            || String::from_utf8_lossy(&bytes).into_owned(),
            str::to_string,
        );
        Err(ApiError::new(code.as_u16(), message))
    }
}

// ------------------------------------------------------------ create

/// Images a 2.x client registered, by id: kept by this control plane, in
/// memory.
static IMAGES: LazyLock<Mutex<BTreeMap<String, (String, u64)>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// The template a Daytona source names, built on the nodes if it has to be.
async fn template_for(
    control: &ControlPlane,
    caller: &Caller,
    source: &Source,
) -> Result<String, ApiError> {
    let requester = RequestTeam(caller.team.clone());
    // Offered to this caller: an operator's template, or its team's own
    // (or one shared with it), never another team's of the same name.
    let offered = |nodes: &[crate::model::NodeInfo], name: &str| {
        requester
            .resolve_template(name, |n| {
                nodes.iter().any(|node| node.offers_to(n, &requester))
            })
            .filter(|resolved| {
                nodes
                    .iter()
                    .any(|node| node.offers_to(resolved, &requester))
            })
    };
    let nodes = control.store.nodes().await.map_err(unavailable)?;
    let recipe = match source {
        Source::Snapshot(name) | Source::Image(name) if offered(&nodes, name).is_some() => {
            return Ok(name.clone())
        }
        Source::Snapshot(reference) | Source::Image(reference) => {
            dt::Recipe::Image(reference.clone())
        }
        Source::Built(id) => {
            let dockerfile = IMAGES
                .lock()
                .get(id)
                .map(|(d, _)| d.clone())
                .ok_or_else(|| ApiError::new(404, format!("image {id} not found")))?;
            dt::recipe(&dockerfile)?
        }
        Source::Dockerfile(dockerfile) => dt::recipe(dockerfile)?,
    };
    // `FROM <a template>` with nothing after it is that template.
    if let dt::Recipe::Image(image) = &recipe {
        if offered(&nodes, image).is_some() {
            return Ok(image.clone());
        }
    }
    let name = recipe.template_name(caller.team.as_ref().map(crate::ownership::TeamId::as_str));
    if offered(&nodes, &name).is_some() {
        return Ok(name);
    }
    let what = match &recipe {
        dt::Recipe::Image(image) => image.clone(),
        dt::Recipe::Steps { image, .. } => format!("the Dockerfile on {image}"),
    };
    if !caller.may_build {
        return Err(ApiError::new(
            403,
            format!(
                "no template for {what}, and building one needs the `templates` scope as well \
                 as `sandboxes`"
            ),
        ));
    }
    let full = requester
        .build_template_name(&name)
        .ok_or_else(|| ApiError::new(403, "that template name is reserved"))?;
    let deadline = tokio::time::Instant::now() + BUILD_WAIT;
    match &recipe {
        dt::Recipe::Image(image) => build_on_nodes(control, &nodes, &full, image).await?,
        dt::Recipe::Steps { image, steps } => {
            // Steps start from a template of that name, if the caller has one
            // (`FROM base`), and otherwise from the image.
            let base = offered(&nodes, image);
            build_steps_on_a_node(control, caller, &nodes, &full, image, base, steps, deadline)
                .await?;
        }
    }
    loop {
        // Built: offered once the node's next heartbeat lists it.
        let nodes = control.store.nodes().await.map_err(unavailable)?;
        if offered(&nodes, &name).is_some() {
            return Ok(name);
        }
        if matches!(recipe, dt::Recipe::Image(_)) {
            if let Some(error) = build_failed(control, &nodes, &full).await {
                return Err(ApiError::new(400, format!("building {what}: {error}")));
            }
        }
        if tokio::time::Instant::now() > deadline {
            return Err(ApiError::new(
                504,
                format!(
                    "building {what} took longer than {} minutes",
                    BUILD_WAIT.as_secs() / 60
                ),
            ));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// One call to a node's build API, as the caller's team: its status and
/// JSON answer.
async fn build_call(
    control: &ControlPlane,
    caller: &Caller,
    node: &crate::model::NodeInfo,
    method: reqwest::Method,
    segments: &[&str],
    body: Option<Value>,
) -> Result<(u16, Value), ApiError> {
    let url = super::node_url(&node.api, segments).map_err(|e| ApiError::new(502, e))?;
    let mut request = control
        .http
        .request(method, url)
        .timeout(Duration::from_secs(60));
    if let Some(body) = body {
        request = request.json(&body);
    }
    if let Some(team) = &caller.team {
        request = request.header(crate::ownership::TEAM_HEADER, team.as_str());
    }
    if let Some(token) = &control.config.cluster_token {
        request = request.header(CLUSTER_TOKEN_HEADER, token);
    }
    let response = request
        .send()
        .await
        .map_err(|e| ApiError::new(502, format!("{}: {e}", node.id)))?;
    let status = response.status().as_u16();
    Ok((status, response.json().await.unwrap_or(Value::Null)))
}

/// Build the template `full` from `image` (or the template `base`) and
/// `steps`, through one node's E2B build API, and wait for the build to end.
/// The node is one that has `base`, or else the template's build node, as
/// for an E2B build.
#[allow(clippy::too_many_arguments)]
async fn build_steps_on_a_node(
    control: &ControlPlane,
    caller: &Caller,
    nodes: &[crate::model::NodeInfo],
    full: &str,
    image: &str,
    base: Option<String>,
    steps: &[Value],
    deadline: tokio::time::Instant,
) -> Result<(), ApiError> {
    let node = match base
        .as_deref()
        .and_then(|base| nodes.iter().find(|node| node.offers(base)))
    {
        Some(node) => node.clone(),
        None => super::builder(control, full)
            .await
            .map_err(|(status, message)| ApiError::new(status.as_u16(), message))?,
    };
    let refused = |what: &str, status: u16, answer: &Value| {
        let message = answer["message"].as_str().unwrap_or("no reason given");
        ApiError::new(
            if status == 501 { 502 } else { status.max(400) },
            format!("{} would not {what}: {message}", node.id),
        )
    };
    let (status, made) = build_call(
        control,
        caller,
        &node,
        reqwest::Method::POST,
        &["v3", "templates"],
        Some(json!({ "name": full })),
    )
    .await?;
    if status != 202 {
        return Err(refused("start a build", status, &made));
    }
    let (Some(template), Some(build)) = (made["templateID"].as_str(), made["buildID"].as_str())
    else {
        return Err(ApiError::new(
            502,
            format!("{}: no build was made", node.id),
        ));
    };
    let start = match &base {
        Some(base) => json!({ "fromTemplate": base, "steps": steps }),
        None => json!({ "fromImage": image, "steps": steps }),
    };
    let (status, answer) = build_call(
        control,
        caller,
        &node,
        reqwest::Method::POST,
        &["v2", "templates", template, "builds", build],
        Some(start),
    )
    .await?;
    if status != 202 {
        return Err(refused("run the build", status, &answer));
    }
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (status, answer) = build_call(
            control,
            caller,
            &node,
            reqwest::Method::GET,
            &["templates", template, "builds", build, "status"],
            None,
        )
        .await?;
        if status != 200 {
            return Err(refused("report the build", status, &answer));
        }
        match answer["status"].as_str() {
            Some("ready") => return Ok(()),
            Some("error") => {
                let reason = &answer["reason"];
                return Err(ApiError::new(
                    400,
                    format!(
                        "building the Dockerfile, step {}: {}",
                        reason["step"].as_str().unwrap_or("?"),
                        reason["message"].as_str().unwrap_or("failed")
                    ),
                ));
            }
            _ if tokio::time::Instant::now() > deadline => {
                return Err(ApiError::new(
                    504,
                    format!(
                        "building the Dockerfile took longer than {} minutes",
                        BUILD_WAIT.as_secs() / 60
                    ),
                ))
            }
            _ => {}
        }
    }
}

/// Ask every node to build `image` into the template `full`.
async fn build_on_nodes(
    control: &ControlPlane,
    nodes: &[crate::model::NodeInfo],
    full: &str,
    image: &str,
) -> Result<(), ApiError> {
    let body = json!({ "templateID": full, "image": image }).to_string();
    let mut started = false;
    let mut refusals = Vec::new();
    for node in nodes {
        let mut request = control
            .http
            .post(format!("{}/templates", node.api))
            .header("content-type", "application/json")
            .body(body.clone());
        if let Some(token) = &control.config.cluster_token {
            request = request.header(CLUSTER_TOKEN_HEADER, token);
        }
        match request.send().await {
            // Accepted, or already building or built there.
            Ok(r) if r.status().as_u16() == 202 || r.status().as_u16() == 409 => started = true,
            Ok(r) => refusals.push(format!("{}: {}", node.id, r.status())),
            Err(e) => refusals.push(format!("{}: {e}", node.id)),
        }
    }
    if started {
        Ok(())
    } else {
        Err(ApiError::new(
            502,
            format!(
                "no node would build {image} (a node builds images only with --guest-kit): {}",
                refusals.join("; ")
            ),
        ))
    }
}

/// The error a build of `full` ended in, when no node is building it any
/// more and none has it.
async fn build_failed(
    control: &ControlPlane,
    nodes: &[crate::model::NodeInfo],
    full: &str,
) -> Option<String> {
    let mut error = None;
    for node in nodes {
        let mut request = control
            .http
            .get(format!("{}/templates", node.api))
            .timeout(Duration::from_secs(10));
        if let Some(token) = &control.config.cluster_token {
            request = request.header(CLUSTER_TOKEN_HEADER, token);
        }
        let Ok(response) = request.send().await else {
            continue;
        };
        let listed: Vec<Value> = response.json().await.unwrap_or_default();
        for t in listed.iter().filter(|t| t["templateID"] == full) {
            match t["buildStatus"].as_str() {
                Some("error") => {
                    error = t["detail"].as_str().map(str::to_string);
                }
                // Still going, or done (the next heartbeat says so).
                _ => return None,
            }
        }
    }
    error
}

/// Make the sandbox a plan describes, through the E2B create.
async fn create(
    control: &ControlPlane,
    caller: &Caller,
    plan: CreatePlan,
) -> Result<SandboxRecord, ApiError> {
    let template = template_for(control, caller, &plan.source).await?;
    let mut body = plan.sandbox;
    body["templateID"] = Value::String(template);
    let response = super::create(
        control,
        "/sandboxes",
        Bytes::from(body.to_string()),
        caller.principal.as_ref(),
        caller.team.as_ref(),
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
        .ok_or_else(|| ApiError::new(500, "create answered with no sandboxID"))?
        .to_string();
    // The node registers it before it answers.
    match control.store.sandbox(&id).await {
        Ok(Some(record)) => Ok(record),
        Ok(None) => Err(ApiError::new(
            500,
            format!("sandbox {id} is not in the store"),
        )),
        Err(e) => Err(unavailable(e)),
    }
}

// ------------------------------------------------------------ 0.x main API

fn toolbox_v0_url(headers: &HeaderMap) -> String {
    format!("{}/api/toolbox", dt::base_url(headers))
}

fn toolbox_v2_url(headers: &HeaderMap) -> String {
    format!("{}/api/v2/toolbox", dt::base_url(headers))
}

async fn create_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let plan = match serde_json::from_slice::<Value>(&body)
        .map_err(|e| ApiError::new(400, format!("body: {e}")))
        .and_then(|b| dt::plan_v0(&b))
    {
        Ok(plan) => plan,
        Err(e) => return v0_error(&e),
    };
    match create(&control, &caller, plan).await {
        Ok(record) => {
            Json(dt::sandbox_v0(&record, &toolbox_v0_url(&headers), None)).into_response()
        }
        Err(e) => v0_error(&e),
    }
}

async fn list_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let records = match visible_all(&control, &caller, labels_of(&uri).as_deref()).await {
        Ok(r) => r,
        Err(e) => return v0_error(&e),
    };
    let toolbox = toolbox_v0_url(&headers);
    let items: Vec<Value> = records
        .iter()
        .map(|r| dt::sandbox_v0(r, &toolbox, None))
        .collect();
    if uri.path().ends_with("/paginated") {
        let total = items.len();
        return Json(json!({ "items": items, "total": total, "page": 1, "totalPages": 1 }))
            .into_response();
    }
    Json(Value::Array(items)).into_response()
}

async fn get_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match visible(&control, &caller, &id).await {
        Ok(r) => Json(dt::sandbox_v0(&r, &toolbox_v0_url(&headers), None)).into_response(),
        Err(e) => v0_error(&e),
    }
}

async fn delete(
    control: &Arc<ControlPlane>,
    caller: &Caller,
    id: &str,
) -> Result<SandboxRecord, ApiError> {
    let record = visible(control, caller, id).await?;
    relay_json(
        control,
        caller,
        id,
        Method::DELETE,
        &format!("/sandboxes/{id}"),
        "",
    )
    .await?;
    Ok(record)
}

async fn delete_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match delete(&control, &caller, &id).await {
        Ok(r) => Json(dt::sandbox_v0(
            &r,
            &toolbox_v0_url(&headers),
            Some("destroyed"),
        ))
        .into_response(),
        Err(e) => v0_error(&e),
    }
}

/// Pause (`stop`) or resume (`start`) a sandbox; already so is a no-op.
async fn stop_or_start(
    control: &Arc<ControlPlane>,
    caller: &Caller,
    id: &str,
    stop: bool,
) -> Result<SandboxRecord, ApiError> {
    let mut record = visible(control, caller, id).await?;
    if record.paused != stop {
        let (path, body) = if stop {
            (format!("/sandboxes/{id}/pause"), "")
        } else {
            (format!("/sandboxes/{id}/resume"), "{}")
        };
        relay_json(control, caller, id, Method::POST, &path, body).await?;
        if let Ok(Some(now)) = control.store.sandbox(id).await {
            record = now;
        }
        record.paused = stop;
    }
    Ok(record)
}

async fn action_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path((id, action)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let toolbox = toolbox_v0_url(&headers);
    let done = match (method.as_str(), action.as_str()) {
        ("POST", "stop") => stop_or_start(&control, &caller, &id, true).await,
        ("POST", "start") => stop_or_start(&control, &caller, &id, false).await,
        ("GET", "toolbox-proxy-url") => {
            return match visible(&control, &caller, &id).await {
                Ok(_) => Json(json!({ "url": toolbox })).into_response(),
                Err(e) => v0_error(&e),
            }
        }
        _ => {
            return v0_error(&ApiError::new(
                501,
                format!("not supported by HyperMachine: {method} /api/sandbox/{{id}}/{action}"),
            ))
        }
    };
    match done {
        Ok(r) => Json(dt::sandbox_v0(&r, &toolbox, None)).into_response(),
        Err(e) => v0_error(&e),
    }
}

/// Lifecycle setters: accepted and not applied, as on a node.
async fn action_v0_arg(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path((id, action, _arg)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if method == Method::POST
        && ["autostop", "autoarchive", "autodelete", "autopause", "ttl"].contains(&action.as_str())
    {
        return match visible(&control, &caller, &id).await {
            Ok(r) => Json(dt::sandbox_v0(&r, &toolbox_v0_url(&headers), None)).into_response(),
            Err(e) => v0_error(&e),
        };
    }
    v0_error(&ApiError::new(
        501,
        format!("not supported by HyperMachine: {method} /api/sandbox/{{id}}/{action}/..."),
    ))
}

async fn push_access() -> Response {
    v0_error(&ApiError::new(
        501,
        "images with local files (build contexts) are not supported: use a registry image, or \
         a Dockerfile with no local COPY or ADD",
    ))
}

// ------------------------------------------------------------ 2.x main API

async fn create_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let plan = match serde_json::from_slice::<Value>(&body)
        .map_err(|e| ApiError::new(400, format!("body: {e}")))
        .and_then(|b| dt::plan_v2(&b))
    {
        Ok(plan) => plan,
        Err(e) => return v2_error(&e),
    };
    match create(&control, &caller, plan).await {
        Ok(record) => Json(dt::sandbox_v2(&record, &toolbox_v2_url(&headers))).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn listed_v2(
    control: &ControlPlane,
    caller: &Caller,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<Vec<Value>, ApiError> {
    let toolbox = toolbox_v2_url(headers);
    Ok(visible_all(control, caller, labels_of(uri).as_deref())
        .await?
        .iter()
        .map(|r| dt::sandbox_v2(r, &toolbox))
        .collect())
}

async fn list_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    match listed_v2(&control, &caller, &uri, &headers).await {
        Ok(items) => Json(json!({ "items": items, "next_cursor": null })).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn search_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    match listed_v2(&control, &caller, &uri, &headers).await {
        Ok(items) => {
            let total = items.len();
            Json(json!({
                "sandboxes": items, "total": total, "total_relation": "eq", "next_cursor": null,
            }))
            .into_response()
        }
        Err(e) => v2_error(&e),
    }
}

async fn get_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match visible(&control, &caller, &id).await {
        Ok(r) => Json(dt::sandbox_v2(&r, &toolbox_v2_url(&headers))).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn delete_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    match delete(&control, &caller, &id).await {
        Ok(_) => Json(json!({ "id": id, "status": "deleted" })).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn action_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path((id, action)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let done = match (method.as_str(), action.as_str()) {
        ("POST", "stop") => stop_or_start(&control, &caller, &id, true).await,
        ("POST", "start") => stop_or_start(&control, &caller, &id, false).await,
        ("PATCH", "lifecycle-policy") => {
            if let Err(e) = visible(&control, &caller, &id).await {
                return v2_error(&e);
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
            return Json(json!({ "id": id, "lifecycle_policy": policy })).into_response();
        }
        ("POST", "reset-idle-timer") => {
            return match visible(&control, &caller, &id).await {
                Ok(_) => Json(json!({ "id": id, "lifecycle_policy": {} })).into_response(),
                Err(e) => v2_error(&e),
            };
        }
        _ => {
            return v2_error(&ApiError::new(
                501,
                format!("not supported by HyperMachine: {method} /sandboxes/{{id}}/{action}"),
            ))
        }
    };
    match done {
        Ok(r) => Json(dt::sandbox_v2(&r, &toolbox_v2_url(&headers))).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn image_create_v2(body: Bytes) -> Response {
    let given: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if given.get("context_upload_id").is_some_and(|v| !v.is_null()) {
        return v2_error(&ApiError::new(
            501,
            "images with local files (build contexts) are not supported",
        ));
    }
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
    // Refused now, rather than when a create first builds it.
    if let Err(e) = dt::recipe(&dockerfile) {
        return v2_error(&e);
    }
    let id = dt::image_id(&dockerfile);
    {
        let mut images = IMAGES.lock();
        images.insert(id.clone(), (dockerfile, crate::model::now_ms()));
        while images.len() > 10_000 {
            images.pop_first();
        }
    }
    Json(json!({ "id": id, "status": "ready" })).into_response()
}

async fn image_get_v2(Path(id): Path<String>) -> Response {
    match IMAGES.lock().get(&id) {
        Some((_, created)) => Json(dt::image_v2(&id, *created)).into_response(),
        None => v2_error(&ApiError::new(404, format!("image {id} not found"))),
    }
}

// ------------------------------------------------------------ toolboxes

/// A toolbox request, relayed to the sandbox's node once the caller is
/// known to see the sandbox. The node serves the same paths.
async fn toolbox(
    control: Arc<ControlPlane>,
    caller: Caller,
    id: String,
    request: Request,
    v2: bool,
) -> Response {
    let error = |e: &ApiError| if v2 { v2_error(e) } else { v0_error(e) };
    if let Err(e) = visible(&control, &caller, &id).await {
        return error(&e);
    }
    let (mut parts, body) = request.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path().to_string(), ToString::to_string);
    // The 0.x log WebSocket: answered here, from the node's records.
    if !v2
        && parts
            .headers
            .get(header::UPGRADE)
            .is_some_and(|u| u.as_bytes().eq_ignore_ascii_case(b"websocket"))
    {
        let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
            return error(&ApiError::new(400, "WebSocket upgrade required"));
        };
        let command = parts.uri.path().trim_end_matches("/logs").to_string();
        return upgrade.on_upgrade(move |socket| logs_v0(socket, control, caller, id, command));
    }
    let body = match axum::body::to_bytes(body, BODY_LIMIT).await {
        Ok(b) => b,
        Err(e) => return error(&ApiError::new(413, format!("request body: {e}"))),
    };
    let mut headers = HeaderMap::new();
    if let Some(ct) = parts.headers.get(header::CONTENT_TYPE) {
        headers.insert(header::CONTENT_TYPE, ct.clone());
    }
    relay(
        &control,
        &caller,
        &id,
        parts.method,
        &path_and_query,
        headers,
        body,
    )
    .await
}

async fn toolbox_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path((id, _rest)): Path<(String, String)>,
    request: Request,
) -> Response {
    toolbox(control, caller, id, request, false).await
}

async fn toolbox_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path((id, _rest)): Path<(String, String)>,
    request: Request,
) -> Response {
    toolbox(control, caller, id, request, true).await
}

/// The 0.x log WebSocket: once the command (at `command`, its toolbox
/// path) has ended, its stdout and stderr frames, then a close.
async fn logs_v0(
    mut socket: WebSocket,
    control: Arc<ControlPlane>,
    caller: Caller,
    id: String,
    command: String,
) {
    loop {
        match relay_json(&control, &caller, &id, Method::GET, &command, "").await {
            Ok(c) if !c["exitCode"].is_null() => break,
            Ok(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            Err(_) => {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
        }
    }
    let logs = relay_json(
        &control,
        &caller,
        &id,
        Method::GET,
        &format!("{command}/logs"),
        "",
    )
    .await
    .unwrap_or(Value::Null);
    for (prefix, key) in [(b"\x01\x01\x01", "stdout"), (b"\x02\x02\x02", "stderr")] {
        let text = logs[key].as_str().unwrap_or_default();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn with(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (k, v) in pairs {
            headers.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        headers
    }

    #[test]
    fn a_bearer_is_the_key_on_daytonas_paths_only() {
        let key = format!("{}-{}", "dt", "key");
        let bearer = with(&[("authorization", &format!("Bearer {key}"))]);
        assert_eq!(
            key_from_bearer("/api/sandbox", &bearer).unwrap(),
            key.as_str()
        );
        assert_eq!(
            key_from_bearer("/api/v2/toolbox/s/processes", &bearer).unwrap(),
            key.as_str()
        );
        // Elsewhere it is left alone.
        assert!(key_from_bearer("/sandboxes", &bearer).is_none());
        assert!(key_from_bearer("/apis", &bearer).is_none());
        // A key sent as well wins.
        let both = with(&[
            ("authorization", &format!("Bearer {key}")),
            ("x-api-key", "other"),
        ]);
        assert!(key_from_bearer("/api/sandbox", &both).is_none());
        // A session bearer is the key check's to read.
        let session = with(&[(
            "authorization",
            &format!("{}abc", crate::sso::SESSION_BEARER_PREFIX),
        )]);
        assert!(key_from_bearer("/api/sandbox", &session).is_none());
        // Not a bearer at all.
        let basic = with(&[("authorization", "Basic abc")]);
        assert!(key_from_bearer("/api/sandbox", &basic).is_none());
    }
}
