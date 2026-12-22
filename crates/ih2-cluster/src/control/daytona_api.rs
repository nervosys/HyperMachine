//! Daytona's API on the control plane: the 0.x main API under `/api`, the
//! 2.x one under `/api/v2`, and each sandbox's toolbox under both, relayed
//! to the sandbox's node. The official `daytona` SDKs work against it with
//! an IronHypervisor API key, which they send as `Authorization: Bearer`.
//!
//! What is shared with the node is in [`crate::daytona`]. Here every request
//! has been through the key check: a sandbox is made through the same
//! placement as an E2B create, owned by the caller's team, and a caller sees
//! and reaches only the sandboxes it may (another's reads as absent). A
//! create from a registry image builds it into a template on every node
//! first, which needs the `templates` scope as well.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, head, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};

use super::key_api::KeyCaller;
use super::{ControlPlane, CreatorPrincipal, CreatorTeam, SandboxAccess, CLUSTER_TOKEN_HEADER};
use crate::daytona::{self as dt, ApiError, CreatePlan, Source, StageBase, StagePlan};
use crate::daytona_contexts::{self, ContextStore, MAX_CONTEXT_BYTES};
use crate::model::SandboxRecord;
use crate::ownership::RequestTeam;

/// Longest a create waits for its image to be built on the nodes.
const BUILD_WAIT: Duration = Duration::from_secs(30 * 60);
/// Largest toolbox request body: an upload.
const BODY_LIMIT: usize = 512 * 1024 * 1024;
/// Largest build context upload request body (plus framing margin).
const CONTEXT_BODY_LIMIT: usize = MAX_CONTEXT_BYTES + (1 << 20);

/// A 2.x image registered via `POST /api/v2/images`, scoped to one team.
#[derive(Debug, Clone)]
pub(super) struct BuiltImage {
    dockerfile: String,
    contexts: Vec<String>,
    created_ms: u64,
}

/// Public routes mounted outside the API-key check: 0.x S3-compatible context
/// uploads authenticated by the short-lived `x-amz-security-token` issued by
/// `GET /api/object-storage/push-access`.
pub(super) fn public_router() -> Router<Arc<ControlPlane>> {
    Router::new().route(
        "/api/object-storage/s3/{bucket}/{*key}",
        head(s3_head)
            .put(s3_put)
            .layer(axum::extract::DefaultBodyLimit::max(CONTEXT_BODY_LIMIT)),
    )
}

/// The routes, inside the key check.
pub(super) fn router() -> Router<Arc<ControlPlane>> {
    Router::new()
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
        .route(
            "/api/toolbox/{id}/{*rest}",
            any(toolbox_v0).layer(axum::extract::DefaultBodyLimit::max(BODY_LIMIT)),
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
    body: &str,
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
        Bytes::copy_from_slice(body.as_bytes()),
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

/// The template a Daytona source names, built on the nodes if it has to be.
async fn template_for(
    control: &ControlPlane,
    caller: &Caller,
    source: &Source,
) -> Result<String, ApiError> {
    let requester = RequestTeam(caller.team.clone());
    let team_scope = ContextStore::scope(caller.team.as_ref());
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
    let (recipe, contexts, context_digests) = match source {
        Source::Snapshot(name) | Source::Image(name) if offered(&nodes, name).is_some() => {
            return Ok(name.clone())
        }
        Source::Snapshot(reference) | Source::Image(reference) => {
            (dt::Recipe::Image(reference.clone()), Vec::new(), Vec::new())
        }
        Source::Built(id) => {
            let img = control
                .daytona_images
                .lock()
                .get(&(team_scope.clone(), id.clone()))
                .cloned()
                .ok_or_else(|| ApiError::new(404, format!("image {id} not found")))?;
            let digests = if img.contexts.is_empty() {
                Vec::new()
            } else {
                control
                    .daytona_contexts
                    .resolve_digests(&team_scope, &img.contexts)?
            };
            let recipe = dt::recipe_with_contexts(&img.dockerfile, !img.contexts.is_empty())?;
            (recipe, img.contexts, digests)
        }
        Source::Dockerfile { content, contexts } => {
            let digests = if contexts.is_empty() {
                Vec::new()
            } else {
                control
                    .daytona_contexts
                    .resolve_digests(&team_scope, contexts)?
            };
            let recipe = dt::recipe_with_contexts(content, !contexts.is_empty())?;
            (recipe, contexts.clone(), digests)
        }
    };
    // `FROM <a template>` with nothing after it is that template.
    if let dt::Recipe::Image(image) = &recipe {
        if offered(&nodes, image).is_some() {
            return Ok(image.clone());
        }
    }
    let name = recipe.template_name(
        caller.team.as_ref().map(crate::ownership::TeamId::as_str),
        &context_digests,
    );
    if offered(&nodes, &name).is_some() {
        return Ok(name);
    }
    let what = recipe.description();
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
        dt::Recipe::Stages {
            stages,
            uses_context,
        } => {
            build_stages_on_a_node(
                control,
                caller,
                &requester,
                &nodes,
                &team_scope,
                &name,
                &full,
                stages,
                *uses_context,
                &contexts,
                deadline,
            )
            .await?;
        }
    }
    loop {
        // Built: offered once the node's next heartbeat or announcement lists it.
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
        tokio::time::sleep(Duration::from_millis(500)).await;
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

/// Upload a merged context tar to `node` under `caller`'s team scope using the
/// node's `GET/PUT /templates/{template}/files/{hash}` flow.
async fn upload_context_to_node(
    control: &ControlPlane,
    caller: &Caller,
    node: &crate::model::NodeInfo,
    template: &str,
    hash: &str,
    bytes: Vec<u8>,
) -> Result<(), ApiError> {
    let (status, link) = build_call(
        control,
        caller,
        node,
        reqwest::Method::GET,
        &["templates", template, "files", hash],
        None,
    )
    .await?;
    if status != 200 && status != 201 {
        let message = link["message"].as_str().unwrap_or("upload link refused");
        return Err(ApiError::new(
            status.max(400),
            format!("{} would not accept build context: {message}", node.id),
        ));
    }
    if link["present"].as_bool() == Some(true) {
        return Ok(());
    }
    let given_url = link["url"]
        .as_str()
        .ok_or_else(|| ApiError::new(502, format!("{}: upload link missing url", node.id)))?;
    let given = reqwest::Url::parse(given_url)
        .map_err(|e| ApiError::new(502, format!("{}: invalid upload url: {e}", node.id)))?;
    let mut target = reqwest::Url::parse(&node.api)
        .map_err(|e| ApiError::new(502, format!("{}: invalid node api url: {e}", node.id)))?;
    target.set_path(given.path());
    target.set_query(given.query());
    let sent = control
        .http
        .put(target)
        .timeout(Duration::from_secs(120))
        .body(bytes)
        .send()
        .await
        .map_err(|e| ApiError::new(502, format!("{}: uploading build context: {e}", node.id)))?;
    if !sent.status().is_success() {
        let code = sent.status().as_u16();
        let body = sent.text().await.unwrap_or_default();
        return Err(ApiError::new(
            code.max(400),
            format!("{}: uploading build context failed: {body}", node.id),
        ));
    }
    Ok(())
}

/// Run a single build stage on `node` through its E2B build API and wait until
/// it finishes.
#[allow(clippy::too_many_arguments)]
async fn run_one_stage_on_node(
    control: &ControlPlane,
    caller: &Caller,
    node: &crate::model::NodeInfo,
    stage_full: &str,
    image: &str,
    base_template: Option<&str>,
    steps: &[Value],
    deadline: tokio::time::Instant,
) -> Result<(), ApiError> {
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
        node,
        reqwest::Method::POST,
        &["v3", "templates"],
        Some(json!({ "name": stage_full })),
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
    let start = match base_template {
        Some(base) => json!({ "fromTemplate": base, "steps": steps }),
        None => json!({ "fromImage": image, "steps": steps }),
    };
    let (status, answer) = build_call(
        control,
        caller,
        node,
        reqwest::Method::POST,
        &["v2", "templates", template, "builds", build],
        Some(start),
    )
    .await?;
    if status != 202 {
        return Err(refused("run the build", status, &answer));
    }
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (status, answer) = build_call(
            control,
            caller,
            node,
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

/// Build all stages of a Daytona Dockerfile on one node, uploading any build
/// contexts once, extracting `COPY --from` artifacts between stages, and
/// deleting temporary intermediate stage templates on exit.
#[allow(clippy::too_many_arguments)]
async fn build_stages_on_a_node(
    control: &ControlPlane,
    caller: &Caller,
    requester: &RequestTeam,
    nodes: &[crate::model::NodeInfo],
    team_scope: &str,
    short_name: &str,
    full: &str,
    stages: &[StagePlan],
    uses_context: bool,
    contexts: &[String],
    deadline: tokio::time::Instant,
) -> Result<(), ApiError> {
    let offered = |name: &str| {
        requester
            .resolve_template(name, |n| {
                nodes.iter().any(|node| node.offers_to(n, requester))
            })
            .filter(|resolved| nodes.iter().any(|node| node.offers_to(resolved, requester)))
    };
    let required_templates: Vec<String> = stages
        .iter()
        .filter_map(|stage| match &stage.base {
            StageBase::Image(img) => offered(img),
            StageBase::Stage(_) => None,
        })
        .collect();
    let node = match nodes
        .iter()
        .find(|n| required_templates.iter().all(|t| n.offers_to(t, requester)))
    {
        Some(node) if !required_templates.is_empty() => node.clone(),
        _ => super::builder(control, full)
            .await
            .map_err(|(status, message)| ApiError::new(status.as_u16(), message))?,
    };

    let ctx_sha = if uses_context {
        let (tar_bytes, sha) = control
            .daytona_contexts
            .merge_contexts(team_scope, contexts)?;
        upload_context_to_node(control, caller, &node, full, &sha, tar_bytes).await?;
        Some(sha)
    } else {
        None
    };

    struct TempStageGuard {
        http: reqwest::Client,
        node_api: String,
        team: Option<String>,
        cluster_token: Option<String>,
        temps: Vec<String>,
    }
    impl Drop for TempStageGuard {
        fn drop(&mut self) {
            if self.temps.is_empty() {
                return;
            }
            let temps = std::mem::take(&mut self.temps);
            let http = self.http.clone();
            let node_api = self.node_api.clone();
            let team = self.team.clone();
            let cluster_token = self.cluster_token.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    for temp in temps {
                        let Ok(url) = super::node_url(&node_api, &["templates", &temp]) else {
                            continue;
                        };
                        let mut req = http.delete(url).timeout(Duration::from_secs(30));
                        if let Some(t) = &team {
                            req = req.header(crate::ownership::TEAM_HEADER, t);
                        }
                        if let Some(tok) = &cluster_token {
                            req = req.header(CLUSTER_TOKEN_HEADER, tok);
                        }
                        let _ = req.send().await;
                    }
                });
            }
        }
    }

    let last = stages.len() - 1;
    let mut built_templates: Vec<String> = Vec::with_capacity(stages.len());
    let mut temp_guard = TempStageGuard {
        http: control.http.clone(),
        node_api: node.api.clone(),
        team: caller.team.as_ref().map(|t| t.as_str().to_string()),
        cluster_token: control.config.cluster_token.clone(),
        temps: Vec::new(),
    };
    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let outcome: Result<(), ApiError> = async {
        for (idx, stage) in stages.iter().enumerate() {
            let is_last = idx == last;
            let stage_full = if is_last {
                full.to_string()
            } else {
                let raw = format!(
                    "{}-s{idx}-{}",
                    &short_name[..short_name.len().min(24)],
                    &run_id[..6]
                );
                requester
                    .build_template_name(&raw)
                    .ok_or_else(|| ApiError::new(403, "that template name is reserved"))?
            };
            let mut rendered_steps = Vec::with_capacity(stage.steps.len());
            for step in &stage.steps {
                let stage_sha = match step.from_stage {
                    Some(prev) => {
                        let prev_tpl = &built_templates[prev];
                        let src = step.args.first().map(String::as_str).unwrap_or("");
                        let (status, answer) = build_call(
                            control,
                            caller,
                            &node,
                            reqwest::Method::POST,
                            &["v2", "templates", prev_tpl, "extract"],
                            Some(json!({ "path": src })),
                        )
                        .await?;
                        if status != 200 {
                            let msg = answer["message"]
                                .as_str()
                                .unwrap_or("failed to extract files from earlier stage");
                            return Err(ApiError::new(
                                status.max(400),
                                format!("COPY --from stage {prev}: {msg}"),
                            ));
                        }
                        let hash = answer["filesHash"]
                            .as_str()
                            .ok_or_else(|| {
                                ApiError::new(502, "stage extract answer missing filesHash")
                            })?
                            .to_string();
                        Some(hash)
                    }
                    None => None,
                };
                rendered_steps.push(step.to_json(ctx_sha.as_deref(), stage_sha.as_deref()));
            }
            let (base_image, base_template) = match &stage.base {
                StageBase::Stage(prev) => ("", Some(built_templates[*prev].clone())),
                StageBase::Image(img) => (img.as_str(), offered(img)),
            };
            run_one_stage_on_node(
                control,
                caller,
                &node,
                &stage_full,
                base_image,
                base_template.as_deref(),
                &rendered_steps,
                deadline,
            )
            .await?;
            built_templates.push(stage_full.clone());
            if !is_last {
                temp_guard.temps.push(stage_full);
            }
        }
        Ok(())
    }
    .await;

    for temp in std::mem::take(&mut temp_guard.temps) {
        let _ = build_call(
            control,
            caller,
            &node,
            reqwest::Method::DELETE,
            &["templates", &temp],
            None,
        )
        .await;
    }
    outcome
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

/// Make the sandbox a plan describes, through the E2B create (carrying any
/// admission ticket across retries).
async fn create(
    control: &ControlPlane,
    caller: &Caller,
    plan: CreatePlan,
    ticket: Option<String>,
) -> Result<SandboxRecord, (ApiError, Option<(String, Option<u64>)>)> {
    // Reject invalid or over-budget CPU requests BEFORE triggering image pulls
    // or multi-stage Dockerfile builds in `template_for`.
    if let Some(raw_cpu) = plan.sandbox.get("cpuCount").and_then(Value::as_u64) {
        if raw_cpu == 0 || raw_cpu > u64::from(super::MAX_REQUEST_CPUS) {
            return Err((
                ApiError::new(
                    400,
                    format!("cpuCount must be between 1 and {}", super::MAX_REQUEST_CPUS),
                ),
                None,
            ));
        }
        let requested = u32::try_from(raw_cpu).unwrap_or(super::MAX_REQUEST_CPUS);
        if let Ok(nodes) = control.store.nodes().await {
            let active: Vec<_> = nodes.iter().filter(|n| n.capacity > 0).collect();
            if !active.is_empty()
                && !active
                    .iter()
                    .any(|n| n.max_request_cores().is_none_or(|max| requested <= max))
            {
                let max_avail = active
                    .iter()
                    .filter_map(|n| n.max_request_cores())
                    .max()
                    .unwrap_or(0);
                return Err((
                    ApiError::new(
                        422,
                        format!(
                            "requested cpuCount {requested} exceeds every live node's allocatable \
                             core budget (max {max_avail})"
                        ),
                    ),
                    None,
                ));
            }
        }
    }
    let template = template_for(control, caller, &plan.source)
        .await
        .map_err(|e| (e, None))?;
    let mut body = plan.sandbox;
    body["templateID"] = Value::String(template);
    let response = super::create_with_ticket(
        control,
        "/sandboxes",
        Bytes::from(body.to_string()),
        caller.principal.as_ref(),
        caller.team.as_ref(),
        ticket,
    )
    .await;
    let code = response.status();
    let ticket_hdr = response
        .headers()
        .get(crate::admission::QUEUE_TICKET_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .map_err(|e| (ApiError::new(500, format!("create: {e}")), None))?;
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if code != StatusCode::CREATED {
        let message = answer.get("message").and_then(Value::as_str).map_or_else(
            || String::from_utf8_lossy(&bytes).into_owned(),
            str::to_string,
        );
        let queued = ticket_hdr.map(|t| (t, answer.get("queuePosition").and_then(Value::as_u64)));
        return Err((ApiError::new(code.as_u16(), message), queued));
    }
    let id = answer
        .get("sandboxID")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            (
                ApiError::new(500, "create answered with no sandboxID"),
                None,
            )
        })?
        .to_string();
    // The node registers it before it answers.
    match control.store.sandbox(&id).await {
        Ok(Some(record)) => Ok(record),
        Ok(None) => Err((
            ApiError::new(500, format!("sandbox {id} is not in the store")),
            None,
        )),
        Err(e) => Err((unavailable(e), None)),
    }
}

fn attach_queue_ticket(
    mut body: Value,
    status_code: u16,
    queued: Option<(String, Option<u64>)>,
) -> Response {
    if let Some((ref ticket, pos)) = queued {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("queueTicket".into(), json!(ticket));
            if let Some(p) = pos {
                obj.insert("queuePosition".into(), json!(p));
            }
        }
    }
    let mut response = (status(status_code), Json(body)).into_response();
    if let Some((ticket, _)) = queued {
        if let Ok(val) = HeaderValue::from_str(&ticket) {
            response
                .headers_mut()
                .insert(crate::admission::QUEUE_TICKET_HEADER, val);
        }
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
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
    match create(&control, &caller, plan, super::queue_ticket(&headers)).await {
        Ok(record) => {
            Json(dt::sandbox_v0(&record, &toolbox_v0_url(&headers), None)).into_response()
        }
        Err((e, queued)) => attach_queue_ticket(e.v0(), e.status, queued),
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
    match dt::list_v0_body(
        items,
        uri.path().ends_with("/paginated"),
        uri.query(),
        headers
            .get("x-daytona-sdk-version")
            .and_then(|v| v.to_str().ok()),
    ) {
        Ok(body) => Json(body).into_response(),
        Err(e) => v0_error(&e),
    }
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
    body: Bytes,
) -> Response {
    let toolbox = toolbox_v0_url(&headers);
    let done = match (method.as_str(), action.as_str()) {
        ("PUT", "labels") => {
            return match set_labels(&control, &caller, &id, &body).await {
                Ok(labels) => Json(labels).into_response(),
                Err(e) => v0_error(&e),
            }
        }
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
                format!("not supported by IronHypervisor: {method} /api/sandbox/{{id}}/{action}"),
            ))
        }
    };
    match done {
        Ok(r) => Json(dt::sandbox_v0(&r, &toolbox, None)).into_response(),
        Err(e) => v0_error(&e),
    }
}

/// Replace a sandbox's labels in the store, which is what this control
/// plane answers from; a node keeps no labels of its own in a cluster.
async fn set_labels(
    control: &ControlPlane,
    caller: &Caller,
    id: &str,
    body: &[u8],
) -> Result<Value, ApiError> {
    let body: Value =
        serde_json::from_slice(body).map_err(|e| ApiError::new(400, format!("body: {e}")))?;
    let mut record = visible(control, caller, id).await?;
    let labels = dt::replace_labels(&mut record, &body)?;
    control
        .store
        .put_sandbox(&record)
        .await
        .map_err(unavailable)?;
    Ok(labels)
}

// ------------------------------------------------- snapshots and volumes

/// The answer of one of this control plane's own handlers, as JSON, or
/// its failure as an [`ApiError`].
async fn answer_of(response: Response) -> Result<Value, ApiError> {
    let code = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16 << 20)
        .await
        .map_err(|e| ApiError::new(500, e.to_string()))?;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if code.is_success() {
        return Ok(value);
    }
    let message = value.get("message").and_then(Value::as_str).map_or_else(
        || String::from_utf8_lossy(&bytes).into_owned(),
        str::to_string,
    );
    Err(ApiError::new(code.as_u16(), message))
}

/// The templates this caller is offered, as Daytona snapshots.
async fn snapshots(control: &Arc<ControlPlane>, caller: &Caller) -> Result<Vec<Value>, ApiError> {
    let listed = answer_of(
        super::templates(
            State(Arc::clone(control)),
            Extension(RequestTeam(caller.team.clone())),
        )
        .await,
    )
    .await?;
    Ok(listed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            // The name a client uses: a team's own without its prefix.
            let name = t["aliases"][0]
                .as_str()
                .or_else(|| t["templateID"].as_str())?;
            let sizes = t["cpuCount"]
                .as_u64()
                .zip(t["memoryMB"].as_u64())
                .map(|(c, m)| (u32::try_from(c).unwrap_or(u32::MAX), m));
            Some(dt::snapshot_v0(name, sizes, false, None, 0))
        })
        .collect())
}

async fn snapshots_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    uri: Uri,
) -> Response {
    match snapshots(&control, &caller)
        .await
        .and_then(|all| dt::snapshots_page(all, uri.query()))
    {
        Ok(page) => Json(page).into_response(),
        Err(e) => v0_error(&e),
    }
}

async fn snapshot_get_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    match snapshots(&control, &caller).await {
        Ok(all) => all
            .into_iter()
            .find(|s| s["id"] == id.as_str())
            .map_or_else(
                || v0_error(&ApiError::new(404, format!("snapshot {id} not found"))),
                |s| Json(s).into_response(),
            ),
        Err(e) => v0_error(&e),
    }
}

/// An E2B volume (`volumeID`, `name`, `teamID`) as Daytona's.
fn volume_of(e2b: &Value) -> Option<Value> {
    Some(dt::volume_v0(
        e2b["volumeID"].as_str()?,
        e2b["name"].as_str()?,
        e2b["teamID"].as_str(),
        0,
    ))
}

/// A call to the node holding volume `id` (or, for a create, the one its
/// name chooses), through this control plane's own volume relay.
async fn volume_call(
    control: &Arc<ControlPlane>,
    caller: &Caller,
    method: Method,
    path: &str,
    body: Value,
) -> Result<Value, ApiError> {
    let uri: Uri = path
        .parse()
        .map_err(|_| ApiError::new(400, "invalid volume path"))?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let body = if body.is_null() {
        axum::body::Body::empty()
    } else {
        axum::body::Body::from(body.to_string())
    };
    answer_of(
        super::to_volume_node(
            State(Arc::clone(control)),
            Some(Extension(RequestTeam(caller.team.clone()))),
            method,
            uri,
            headers,
            body,
        )
        .await,
    )
    .await
}

async fn volumes_v0(State(control): State<Arc<ControlPlane>>, caller: Caller) -> Response {
    let listed = answer_of(
        super::list_volumes(
            State(Arc::clone(&control)),
            Extension(RequestTeam(caller.team.clone())),
        )
        .await,
    )
    .await;
    match listed {
        Ok(all) => Json(
            all.as_array()
                .into_iter()
                .flatten()
                .filter_map(volume_of)
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => v0_error(&e),
    }
}

async fn volume_create_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    body: Bytes,
) -> Response {
    let name = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|b| b.get("name").and_then(Value::as_str).map(str::to_string));
    let Some(name) = name else {
        return v0_error(&ApiError::new(400, "give a name"));
    };
    match volume_call(
        &control,
        &caller,
        Method::POST,
        "/volumes",
        json!({ "name": name }),
    )
    .await
    {
        Ok(made) => volume_of(&made).map_or_else(
            || v0_error(&ApiError::new(502, "the node's answer named no volume")),
            |v| Json(v).into_response(),
        ),
        Err(e) => v0_error(&e),
    }
}

async fn volume_get(control: &Arc<ControlPlane>, caller: &Caller, id: &str) -> Response {
    match volume_call(
        control,
        caller,
        Method::GET,
        &format!("/volumes/{id}"),
        Value::Null,
    )
    .await
    {
        Ok(found) => volume_of(&found).map_or_else(
            || v0_error(&ApiError::new(404, format!("volume {id} not found"))),
            |v| Json(v).into_response(),
        ),
        Err(e) => v0_error(&e),
    }
}

async fn volume_get_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    volume_get(&control, &caller, &id).await
}

async fn volume_by_name_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(name): Path<String>,
) -> Response {
    // A volume's id follows from its team and name.
    let id = crate::model::team_volume_id(caller.team.as_ref(), &name);
    volume_get(&control, &caller, &id).await
}

async fn volume_delete_v0(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    match volume_call(
        &control,
        &caller,
        Method::DELETE,
        &format!("/volumes/{id}"),
        Value::Null,
    )
    .await
    {
        Ok(_) => StatusCode::OK.into_response(),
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
        format!("not supported by IronHypervisor: {method} /api/sandbox/{{id}}/{action}/..."),
    ))
}

async fn push_access(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    headers: HeaderMap,
) -> Response {
    if !caller.may_build {
        return v0_error(&ApiError::new(
            403,
            "uploading build contexts needs the `templates` scope as well as `sandboxes`",
        ));
    }
    let team_scope = ContextStore::scope(caller.team.as_ref());
    let org = ContextStore::org_id(caller.team.as_ref());
    Json(
        control
            .daytona_contexts
            .issue_push_access(&dt::base_url(&headers), &team_scope, &org),
    )
    .into_response()
}

async fn s3_head(
    State(control): State<Arc<ControlPlane>>,
    Path((bucket, key)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let (org, hash) = match daytona_contexts::parse_s3_key(&key) {
        Ok(pair) => pair,
        Err(e) => return v0_error(&e),
    };
    let team = match control
        .daytona_contexts
        .authenticate_s3(&headers, uri.query(), &bucket, org)
    {
        Ok(team) => team,
        Err(e) => return v0_error(&e),
    };
    match control.daytona_contexts.ready_meta(&team, hash) {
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
    State(control): State<Arc<ControlPlane>>,
    Path((bucket, key)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (org, hash) = match daytona_contexts::parse_s3_key(&key) {
        Ok(pair) => pair,
        Err(e) => return v0_error(&e),
    };
    let team = match control
        .daytona_contexts
        .authenticate_s3(&headers, uri.query(), &bucket, org)
    {
        Ok(team) => team,
        Err(e) => return v0_error(&e),
    };
    match control
        .daytona_contexts
        .put_s3(&team, hash, &body, &headers)
    {
        Ok(sha) => (StatusCode::OK, [(header::ETAG, format!("\"{sha}\""))]).into_response(),
        Err(e) => v0_error(&e),
    }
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
    match create(&control, &caller, plan, super::queue_ticket(&headers)).await {
        Ok(record) => Json(dt::sandbox_v2(&record, &toolbox_v2_url(&headers))).into_response(),
        Err((e, queued)) => attach_queue_ticket(e.v2(), e.status, queued),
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
                format!("not supported by IronHypervisor: {method} /sandboxes/{{id}}/{action}"),
            ))
        }
    };
    match done {
        Ok(r) => Json(dt::sandbox_v2(&r, &toolbox_v2_url(&headers))).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn context_create_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !caller.may_build {
        return v2_error(&ApiError::new(
            403,
            "uploading build contexts needs the `templates` scope as well as `sandboxes`",
        ));
    }
    let team = ContextStore::scope(caller.team.as_ref());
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
        control
            .daytona_contexts
            .create_v2_pending(&dt::base_url(&headers), &team, expected)
    } else {
        control
            .daytona_contexts
            .create_v2_direct(&team, &body, &headers)
    };
    match result {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn context_get_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    let team = ContextStore::scope(caller.team.as_ref());
    match control.daytona_contexts.get_v2(&team, &id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn context_put_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !caller.may_build {
        return v2_error(&ApiError::new(
            403,
            "uploading build contexts needs the `templates` scope as well as `sandboxes`",
        ));
    }
    let team = ContextStore::scope(caller.team.as_ref());
    match control.daytona_contexts.put_v2(&team, &id, &body, &headers) {
        Ok(v) => Json(v).into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn context_delete_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    let team = ContextStore::scope(caller.team.as_ref());
    match control.daytona_contexts.delete_v2(&team, &id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => v2_error(&e),
    }
}

async fn image_create_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    body: Bytes,
) -> Response {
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
    let team_scope = ContextStore::scope(caller.team.as_ref());
    let digests = if contexts.is_empty() {
        Vec::new()
    } else {
        match control
            .daytona_contexts
            .resolve_digests(&team_scope, &contexts)
        {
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
        const MAX_IMAGES_PER_TEAM: usize = 500;
        let mut images = control.daytona_images.lock();
        images.insert(
            (team_scope.clone(), id.clone()),
            BuiltImage {
                dockerfile,
                contexts,
                created_ms: crate::model::now_ms(),
            },
        );
        let team_keys: Vec<_> = images
            .iter()
            .filter(|((t, _), _)| t == &team_scope)
            .map(|(k, v)| (v.created_ms, k.clone()))
            .collect();
        if team_keys.len() > MAX_IMAGES_PER_TEAM {
            if let Some((_, oldest)) = team_keys.into_iter().min_by_key(|(ts, _)| *ts) {
                images.remove(&oldest);
            }
        }
        while images.len() > 10_000 {
            if let Some(oldest) = images
                .iter()
                .min_by_key(|(_, v)| v.created_ms)
                .map(|(k, _)| k.clone())
            {
                images.remove(&oldest);
            } else {
                break;
            }
        }
    }
    Json(json!({ "id": id, "status": "ready" })).into_response()
}

async fn image_get_v2(
    State(control): State<Arc<ControlPlane>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    let team_scope = ContextStore::scope(caller.team.as_ref());
    match control.daytona_images.lock().get(&(team_scope, id.clone())) {
        Some(img) => Json(dt::image_v2(&id, img.created_ms)).into_response(),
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
        if parts.uri.path().contains("/process/pty/") && parts.uri.path().ends_with("/connect") {
            let path = parts.uri.path().to_string();
            return upgrade.on_upgrade(move |socket| async move {
                let (control, caller, id, path) = (&control, &caller, id.as_str(), path.as_str());
                dt::pty_socket(socket, |input| async move {
                    relay_json(
                        control,
                        caller,
                        id,
                        Method::POST,
                        path,
                        &json!({"input":input}).to_string(),
                    )
                    .await
                })
                .await;
            });
        }
        if parts.uri.path().ends_with("/process/interpreter/execute") {
            let path = parts.uri.path().to_string();
            return upgrade.on_upgrade(move |socket| {
                dt::interpreter_socket(socket, move |body| async move {
                    relay_json(
                        &control,
                        &caller,
                        &id,
                        Method::POST,
                        &path,
                        &body.to_string(),
                    )
                    .await
                })
            });
        }
        let Some(command) = parts.uri.path().strip_suffix("/logs") else {
            return error(&ApiError::new(
                400,
                "WebSocket upgrade is only supported on PTY, interpreter, and command log routes",
            ));
        };
        let command = command.to_string();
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
            Ok(c) if c.get("exitCode").is_none() && c.get("command").is_none() => {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
            Ok(_) => {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(500)) => {}
                    incoming = socket.recv() => {
                        match incoming {
                            None | Some(Ok(Message::Close(_))) | Some(Err(_)) => return,
                            Some(Ok(_)) => {}
                        }
                    }
                }
            }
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
