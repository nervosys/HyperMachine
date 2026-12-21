//! E2B's sandbox events and webhooks, over the cluster store's event
//! stream: `GET /events/sandboxes[/{id}]`, and `/events/webhooks` with its
//! deliveries and stats. Served by a control plane and by a node alike --
//! a node on its own keeps them in a [`crate::store::MemoryStore`].
//!
//! An event is delivered by the node that emitted it, so each is sent once
//! however many control planes there are. A delivery is signed as E2B signs
//! one -- `e2b-signature` is base64 (unpadded) of SHA-256 over the secret
//! followed by the body -- and retried with backoff. Webhook URLs are
//! user-supplied, so by default an address that is not global (loopback,
//! private, link-local, the cloud metadata service) is refused, and the
//! address checked is the one connected to.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Extension;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::control::hidden;
use crate::model::{now_ms, rfc3339, ClusterEvent, Delivery, Webhook};
use crate::ownership::RequestTeam;
use crate::store::ClusterStore;

/// The team every event belongs to: this cluster has one.
pub const TEAM_ID: &str = "00000000-0000-0000-0000-000000000000";

/// Events read back, at most, for a query.
const SCAN: usize = 10_000;
/// Attempts per delivery, and the wait before each retry.
const BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);
/// A response body kept in a delivery record, at most.
const RESPONSE_KEPT: usize = 2048;

/// E2B's name for what a cluster event records, if it is one E2B has.
#[must_use]
pub fn e2b_type(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "sandbox-created" | "sandbox-forked" => "sandbox.lifecycle.created",
        "sandbox-paused" => "sandbox.lifecycle.paused",
        "sandbox-resumed" => "sandbox.lifecycle.resumed",
        "sandbox-updated" | "sandbox-resized" => "sandbox.lifecycle.updated",
        "sandbox-deleted" | "sandbox-expired" | "sandbox-lost" => "sandbox.lifecycle.killed",
        _ => return None,
    })
}

/// The webhook type of a machine's cluster event. E2B has no machines, so
/// these are this project's own, under `machine.lifecycle.`.
#[must_use]
pub fn machine_type(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "machine-created" => "machine.lifecycle.created",
        "machine-started" => "machine.lifecycle.started",
        "machine-stopped" => "machine.lifecycle.stopped",
        "machine-deleted" => "machine.lifecycle.deleted",
        _ => return None,
    })
}

/// E2B's short label for an event type: `kill` for `sandbox.lifecycle.killed`.
/// Only `kill` is in E2B's published example; the others follow it.
fn label(kind: &str) -> &'static str {
    match kind {
        "sandbox.lifecycle.created" => "create",
        "sandbox.lifecycle.paused" => "pause",
        "sandbox.lifecycle.resumed" => "resume",
        "sandbox.lifecycle.updated" => "update",
        "sandbox.lifecycle.killed" => "kill",
        "machine.lifecycle.created" => "create",
        "machine.lifecycle.started" => "start",
        "machine.lifecycle.stopped" => "stop",
        "machine.lifecycle.deleted" => "delete",
        _ => "",
    }
}

/// `event_data`: the sandbox's metadata and execution as the event recorded
/// them, and why a sandbox was killed -- `request` as E2B's example has it,
/// `timeout` for one that ran out its time, `lost` for one whose node died.
fn event_data(event: &ClusterEvent) -> Value {
    let mut data = event.data.clone().unwrap_or_else(|| json!({}));
    // The usage ledger's, for `/usage`; not a sandbox's event data.
    if let Some(map) = data.as_object_mut() {
        map.remove("hm_usage");
    }
    let reason = match event.kind.as_str() {
        "sandbox-deleted" => Some("request"),
        "sandbox-expired" => Some("timeout"),
        "sandbox-lost" => Some("lost"),
        _ => None,
    };
    if let Some(map) = data.as_object_mut() {
        if let Some(reason) = reason {
            map.insert("kill_reason".into(), reason.into());
        }
        // Not E2B's: which node ran it, and anything it noted. A receiver
        // written for E2B ignores keys it does not know.
        map.insert("node_id".into(), event.node_id.clone().into());
        if let Some(detail) = &event.detail {
            map.insert("detail".into(), detail.clone().into());
        }
    }
    data
}

/// A cluster event as E2B's `SandboxEvent`, which `GET /events/sandboxes`
/// answers with: camelCase, as E2B's API spec has it.
#[must_use]
pub fn to_e2b(event: &ClusterEvent) -> Option<Value> {
    let kind = e2b_type(&event.kind)?;
    let sandbox = event.sandbox_id.clone()?;
    let template = event.template_id.clone().unwrap_or_default();
    Some(json!({
        "id": event.id,
        "version": "v2",
        "type": kind,
        "eventCategory": "lifecycle",
        "eventLabel": label(kind),
        "eventData": event_data(event),
        "timestamp": rfc3339(event.at_ms),
        "sandboxId": sandbox,
        "sandboxExecutionId": sandbox,
        "sandboxTemplateId": template,
        "sandboxBuildId": template,
        "sandboxTeamId": TEAM_ID,
    }))
}

/// Days an event is kept, as a webhook payload reports it.
const EVENTS_TTL_DAYS: u32 = 30;

/// A cluster event as E2B delivers it to a webhook: the same event in
/// snake_case, as E2B's webhook documentation shows it -- not the API's
/// camelCase, which a receiver written against E2B would not read.
#[must_use]
pub fn to_webhook(event: &ClusterEvent) -> Option<Value> {
    if let Some(machine) = &event.machine {
        let kind = machine_type(&event.kind)?;
        return Some(json!({
            "id": event.id,
            "version": "v2",
            "type": kind,
            "timestamp": rfc3339(event.at_ms),
            "event_category": "lifecycle",
            "event_label": label(kind),
            "event_data": event_data(event),
            "machine_name": machine,
            "events_ttl_days": EVENTS_TTL_DAYS,
        }));
    }
    let kind = e2b_type(&event.kind)?;
    let sandbox = event.sandbox_id.clone()?;
    let template = event.template_id.clone().unwrap_or_default();
    Some(json!({
        "id": event.id,
        "version": "v2",
        "type": kind,
        "timestamp": rfc3339(event.at_ms),
        "event_category": "lifecycle",
        "event_label": label(kind),
        "event_data": event_data(event),
        "sandbox_id": sandbox,
        "sandbox_execution_id": sandbox,
        "sandbox_template_id": template,
        "sandbox_build_id": template,
        "sandbox_team_id": TEAM_ID,
        "events_ttl_days": EVENTS_TTL_DAYS,
    }))
}

fn api_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (
        status,
        Json(json!({ "code": status.as_u16(), "message": message.to_string() })),
    )
        .into_response()
}

/// The routes, over `store`.
pub fn router<S: Clone + Send + Sync + 'static>(store: Arc<dyn ClusterStore>) -> Router<S> {
    Router::<Arc<dyn ClusterStore>>::new()
        .route("/events/sandboxes", get(all_events))
        .route("/events/sandboxes/{id}", get(sandbox_events))
        .route("/events/webhooks", get(list_webhooks).post(create_webhook))
        .route(
            "/events/webhooks/{id}",
            get(get_webhook)
                .patch(update_webhook)
                .delete(delete_webhook),
        )
        .route("/events/webhooks/{id}/deliveries", get(deliveries))
        .route("/events/webhooks/{id}/stats", get(stats))
        .route("/usage", get(usage))
        .with_state(store)
}

#[derive(Debug, Default, Deserialize)]
struct UsageQuery {
    /// RFC 3339 or milliseconds; a day before `to` unless given.
    from: Option<String>,
    /// RFC 3339 or milliseconds; now unless given.
    to: Option<String>,
    #[serde(default)]
    by: crate::usage::By,
}

/// `GET /usage`: what the caller's sandboxes used in a window. See usage.rs.
async fn usage(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Query(q): Query<UsageQuery>,
) -> Response {
    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    let now = now_ms();
    let to = match q.to.as_deref().map(crate::usage::parse_time).transpose() {
        Ok(to) => to.unwrap_or(now),
        Err(e) => return api_error(StatusCode::BAD_REQUEST, format!("to: {e}")),
    };
    let from = match q.from.as_deref().map(crate::usage::parse_time).transpose() {
        Ok(from) => from.unwrap_or(to.saturating_sub(DAY_MS)),
        Err(e) => return api_error(StatusCode::BAD_REQUEST, format!("from: {e}")),
    };
    if from > to {
        return api_error(StatusCode::BAD_REQUEST, "from is after to");
    }
    let events = match store.events(crate::store::EVENT_TAIL).await {
        Ok(events) => events,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let truncated = events.len() >= crate::store::EVENT_TAIL;
    // What ran since the ledger began, kept for good; ending in the window.
    let ledger = match store.usage_ledger(from).await {
        Ok(ledger) => ledger,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let team = team_of(team);
    Json(crate::usage::report(
        &events,
        truncated,
        ledger.as_ref(),
        from,
        to,
        now,
        q.by,
        |owner| team.sees(owner),
    ))
    .into_response()
}

type Store = State<Arc<dyn ClusterStore>>;

#[derive(Debug, Default, Deserialize)]
struct EventQuery {
    offset: Option<usize>,
    limit: Option<usize>,
    #[serde(rename = "orderAsc")]
    order_asc: Option<bool>,
    /// Comma-separated E2B types.
    types: Option<String>,
}

async fn query_events(
    store: &dyn ClusterStore,
    sandbox: Option<&str>,
    team: &RequestTeam,
    q: &EventQuery,
) -> Response {
    let events = match store.events(SCAN).await {
        Ok(events) => events,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let types: Option<Vec<&str>> = q.types.as_deref().map(|t| t.split(',').collect());
    let mut out: Vec<Value> = events
        .iter()
        .filter(|e| sandbox.is_none_or(|s| e.sandbox_id.as_deref() == Some(s)))
        .filter(|e| team.sees(e.team_id.as_ref()))
        .filter_map(to_e2b)
        .filter(|v| {
            types
                .as_ref()
                .is_none_or(|t| t.contains(&v["type"].as_str().unwrap_or_default()))
        })
        .collect();
    // The store answers newest first.
    if q.order_asc == Some(true) {
        out.reverse();
    }
    let out: Vec<Value> = out
        .into_iter()
        .skip(q.offset.unwrap_or(0))
        .take(q.limit.unwrap_or(100).min(1000))
        .collect();
    Json(out).into_response()
}

/// The caller's team, or every team when nothing set one.
fn team_of(team: Option<Extension<RequestTeam>>) -> RequestTeam {
    team.map_or(RequestTeam(None), |Extension(team)| team)
}

async fn all_events(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Query(q): Query<EventQuery>,
) -> Response {
    query_events(store.as_ref(), None, &team_of(team), &q).await
}

async fn sandbox_events(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Path(id): Path<String>,
    Query(q): Query<EventQuery>,
) -> Response {
    query_events(store.as_ref(), Some(&id), &team_of(team), &q).await
}

fn detail(hook: &Webhook) -> Value {
    json!({
        "id": hook.id,
        "teamId": TEAM_ID,
        "name": hook.name,
        "createdAt": rfc3339(hook.created_ms),
        "url": hook.url,
        "enabled": hook.enabled,
        "events": hook.events,
    })
}

/// How many webhooks one team (or the administrators, together) may have.
const MAX_WEBHOOKS: usize = 100;

/// A URL a webhook may have: HTTP or HTTPS, with a host.
fn valid_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
}

fn valid_events(events: &[String]) -> Result<(), String> {
    for event in events {
        if !event.starts_with("sandbox.lifecycle.") && !event.starts_with("machine.lifecycle.") {
            return Err(format!(
                "event type {event:?}: sandbox.lifecycle.* or machine.lifecycle.* only"
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct WebhookCreate {
    name: String,
    url: String,
    #[serde(default)]
    events: Vec<String>,
    enabled: Option<bool>,
    #[serde(rename = "signatureSecret")]
    signature_secret: String,
}

async fn create_webhook(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Json(req): Json<WebhookCreate>,
) -> Response {
    if !valid_url(&req.url) {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("url {:?}: http or https", req.url),
        );
    }
    if req.signature_secret.len() < 16 {
        return api_error(
            StatusCode::BAD_REQUEST,
            "signatureSecret: 16 characters at least",
        );
    }
    if let Err(e) = valid_events(&req.events) {
        return api_error(StatusCode::BAD_REQUEST, e);
    }
    let team_id = team_of(team).0;
    match store.webhooks().await {
        Ok(hooks) => {
            if hooks.iter().filter(|h| h.team_id == team_id).count() >= MAX_WEBHOOKS {
                return api_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("at most {MAX_WEBHOOKS} webhooks per team; delete one first"),
                );
            }
        }
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
    let hook = Webhook {
        id: uuid::Uuid::new_v4().to_string(),
        name: req.name,
        url: req.url,
        events: req.events,
        enabled: req.enabled.unwrap_or(true),
        secret: req.signature_secret,
        created_ms: now_ms(),
        team_id,
        previous_secret: None,
        previous_until_ms: None,
    };
    match store.put_webhook(&hook).await {
        Ok(()) => (StatusCode::CREATED, Json(detail(&hook))).into_response(),
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

async fn list_webhooks(State(store): Store, team: Option<Extension<RequestTeam>>) -> Response {
    let team = team_of(team);
    match store.webhooks().await {
        Ok(hooks) => Json(
            hooks
                .iter()
                .filter(|hook| team.sees(hook.team_id.as_ref()))
                .map(detail)
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

// The error is the reply, returned by the handler at once.
#[allow(clippy::result_large_err)]
async fn find(store: &dyn ClusterStore, team: &RequestTeam, id: &str) -> Result<Webhook, Response> {
    // Another team's webhook is not there, rather than forbidden: its ID
    // says nothing to a team that did not make it.
    match store.webhooks().await {
        Ok(hooks) => hooks
            .into_iter()
            .find(|h| h.id == id && team.sees(h.team_id.as_ref()))
            .ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("no webhook {id}"))),
        Err(e) => Err(hidden(StatusCode::SERVICE_UNAVAILABLE, e)),
    }
}

async fn get_webhook(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Path(id): Path<String>,
) -> Response {
    match find(store.as_ref(), &team_of(team), &id).await {
        Ok(hook) => Json(detail(&hook)).into_response(),
        Err(r) => r,
    }
}

#[derive(Debug, Default, Deserialize)]
struct WebhookConfiguration {
    enabled: Option<bool>,
    name: Option<String>,
    url: Option<String>,
    events: Option<Vec<String>>,
    #[serde(rename = "signatureSecret")]
    signature_secret: Option<String>,
    /// How long the secret being replaced keeps signing beside the new one
    /// (`hv2-signature` carries both), in seconds. A day if absent; 0 for
    /// none; a week at most.
    #[serde(default, rename = "overlapSeconds")]
    overlap_seconds: Option<u64>,
}

async fn update_webhook(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Path(id): Path<String>,
    Json(req): Json<WebhookConfiguration>,
) -> Response {
    let mut hook = match find(store.as_ref(), &team_of(team), &id).await {
        Ok(hook) => hook,
        Err(r) => return r,
    };
    if let Some(url) = req.url {
        if !valid_url(&url) {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("url {url:?}: http or https"),
            );
        }
        hook.url = url;
    }
    if let Some(events) = req.events {
        if let Err(e) = valid_events(&events) {
            return api_error(StatusCode::BAD_REQUEST, e);
        }
        hook.events = events;
    }
    if let Some(secret) = req.signature_secret {
        if secret.len() < 16 {
            return api_error(
                StatusCode::BAD_REQUEST,
                "signatureSecret: 16 characters at least",
            );
        }
        let overlap = req.overlap_seconds.unwrap_or(DEFAULT_OVERLAP_SECONDS);
        if overlap > MAX_OVERLAP_SECONDS {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("overlapSeconds: {MAX_OVERLAP_SECONDS} at most"),
            );
        }
        if secret != hook.secret {
            let old = std::mem::replace(&mut hook.secret, secret);
            if overlap == 0 {
                hook.previous_secret = None;
                hook.previous_until_ms = None;
            } else {
                hook.previous_secret = Some(old);
                hook.previous_until_ms = Some(now_ms() + overlap * 1000);
            }
        }
    }
    if let Some(name) = req.name {
        hook.name = name;
    }
    if let Some(enabled) = req.enabled {
        hook.enabled = enabled;
    }
    match store.put_webhook(&hook).await {
        Ok(()) => Json(detail(&hook)).into_response(),
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

async fn delete_webhook(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = find(store.as_ref(), &team_of(team), &id).await {
        return r;
    }
    match store.delete_webhook(&id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error(StatusCode::NOT_FOUND, format!("no webhook {id}")),
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

fn delivery_json(d: &Delivery) -> Value {
    json!({
        "id": d.id,
        "teamId": TEAM_ID,
        "webhookId": d.webhook_id,
        "eventId": d.event_id,
        "sandboxId": d.sandbox_id,
        "eventType": d.event_type,
        "status": d.status,
        "durationMs": d.duration_ms,
        "requestBody": d.request_body,
        "requestHeaders": r#"{"content-type":"application/json","e2b-signature":"[redacted]"}"#,
        "requestUrl": d.request_url,
        "responseBody": d.response_body,
        "responseHeaders": Value::Null,
        "responseHttpStatusCode": d.response_status,
        "errorClass": d.error_class,
        "errorMessage": d.error_message,
        "timestamp": rfc3339(d.at_ms),
    })
}

#[derive(Debug, Default, Deserialize)]
struct Limit {
    limit: Option<usize>,
}

/// `GET /events/webhooks/{id}/deliveries`: attempts, grouped by event.
async fn deliveries(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Path(id): Path<String>,
    Query(q): Query<Limit>,
) -> Response {
    if let Err(r) = find(store.as_ref(), &team_of(team), &id).await {
        return r;
    }
    let all = match store
        .deliveries(&id, q.limit.unwrap_or(100).min(1000))
        .await
    {
        Ok(all) => all,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let mut groups: Vec<(String, Value)> = Vec::new();
    for d in &all {
        match groups.iter_mut().find(|(event, _)| *event == d.event_id) {
            Some((_, group)) => {
                if let Some(attempts) = group["attempts"].as_array_mut() {
                    attempts.push(delivery_json(d));
                }
            }
            None => groups.push((
                d.event_id.clone(),
                json!({
                    "eventId": d.event_id,
                    "eventType": d.event_type,
                    "sandboxId": d.sandbox_id,
                    "attempts": [delivery_json(d)],
                }),
            )),
        }
    }
    Json(groups.into_iter().map(|(_, g)| g).collect::<Vec<_>>()).into_response()
}

/// `GET /events/webhooks/{id}/stats`: totals, and per hour.
async fn stats(
    State(store): Store,
    team: Option<Extension<RequestTeam>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = find(store.as_ref(), &team_of(team), &id).await {
        return r;
    }
    let all = match store.deliveries(&id, crate::store::DELIVERY_TAIL).await {
        Ok(all) => all,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let durations = |ds: &[&Delivery]| {
        let values: Vec<f64> = ds.iter().map(|d| d.duration_ms as f64).collect();
        let n = values.len().max(1) as f64;
        json!({
            "minimum": if values.is_empty() { 0.0 } else { values.iter().copied().fold(f64::INFINITY, f64::min) },
            "average": values.iter().sum::<f64>() / n,
            "maximum": values.iter().copied().fold(0.0, f64::max),
        })
    };
    let mut hours: std::collections::BTreeMap<u64, Vec<&Delivery>> =
        std::collections::BTreeMap::new();
    for d in &all {
        hours.entry(d.at_ms / 3_600_000).or_default().push(d);
    }
    let buckets: Vec<Value> = hours
        .iter()
        .map(|(hour, ds)| {
            json!({
                "timestamp": rfc3339(hour * 3_600_000),
                "total": ds.len(),
                "failed": ds.iter().filter(|d| d.status != "success").count(),
                "durationMs": durations(ds),
            })
        })
        .collect();
    let every: Vec<&Delivery> = all.iter().collect();
    Json(json!({
        "buckets": buckets,
        "total": all.len(),
        "failed": all.iter().filter(|d| d.status != "success").count(),
        "durationMs": durations(&every),
    }))
    .into_response()
}

// ── Delivery ────────────────────────────────────────────────────────────────

/// Sends the events a node emits to the webhooks that want them.
#[derive(Clone)]
pub struct Dispatcher {
    store: Arc<dyn ClusterStore>,
    http: reqwest::Client,
    /// Deliver to loopback, private and link-local addresses too: for a
    /// cluster whose receivers are inside it, which an operator decides.
    allow_private: bool,
}

impl Dispatcher {
    #[must_use]
    pub fn new(store: Arc<dyn ClusterStore>, allow_private: bool) -> Self {
        Self {
            store,
            http: hv2_tls::http_client_new(),
            allow_private,
        }
    }

    #[must_use]
    pub fn store(&self) -> &Arc<dyn ClusterStore> {
        &self.store
    }

    /// Send `event` to every enabled webhook that subscribes to it, each on
    /// a task of its own: a slow receiver delays nothing here.
    pub fn deliver(&self, event: &ClusterEvent) {
        let Some(payload) = to_webhook(event) else {
            return;
        };
        let this = self.clone();
        let event_team = event.team_id.clone();
        tokio::spawn(async move {
            let Ok(hooks) = this.store.webhooks().await else {
                return;
            };
            let kind = payload["type"].as_str().unwrap_or_default().to_string();
            for hook in hooks {
                // A machine's event goes only to a webhook that names it: one
                // with no list asked for sandboxes, and keeps getting just those.
                let wanted = if kind.starts_with("machine.") {
                    hook.events.contains(&kind)
                } else {
                    hook.events.is_empty() || hook.events.contains(&kind)
                };
                if !hook.enabled || !wanted {
                    continue;
                }
                // A team's webhook hears only its own team's sandboxes.
                if hook.team_id.is_some() && hook.team_id != event_team {
                    continue;
                }
                let this = this.clone();
                let payload = payload.clone();
                tokio::spawn(async move { this.deliver_to(&hook, &payload).await });
            }
        });
    }

    async fn deliver_to(&self, hook: &Webhook, payload: &Value) {
        let body = payload.to_string();
        for attempt in 0..=BACKOFF.len() {
            let delivery = self.attempt(hook, payload, &body).await;
            let done = delivery.status == "success"
                || matches!(delivery.error_class.as_deref(), Some("request_error"));
            if let Err(e) = self.store.record_delivery(&delivery).await {
                tracing::warn!("recording a webhook delivery: {e}");
            }
            if done {
                return;
            }
            if let Some(wait) = BACKOFF.get(attempt) {
                tokio::time::sleep(*wait).await;
            }
        }
    }

    async fn attempt(&self, hook: &Webhook, payload: &Value, body: &str) -> Delivery {
        let started = Instant::now();
        let mut delivery = Delivery {
            id: uuid::Uuid::new_v4().to_string(),
            webhook_id: hook.id.clone(),
            event_id: payload["id"].as_str().unwrap_or_default().to_string(),
            // A machine's event has its name where a sandbox's has its ID.
            sandbox_id: payload["sandbox_id"]
                .as_str()
                .or_else(|| payload["machine_name"].as_str())
                .unwrap_or_default()
                .to_string(),
            event_type: payload["type"].as_str().unwrap_or_default().to_string(),
            status: "failed".into(),
            duration_ms: 0,
            request_body: body.to_string(),
            request_url: hook.url.clone(),
            response_status: None,
            response_body: None,
            error_class: None,
            error_message: None,
            at_ms: now_ms(),
        };
        let result = self.send(hook, &delivery.id, body).await;
        delivery.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match result {
            Ok((status, text)) => {
                delivery.response_status = Some(status);
                delivery.response_body = Some(text.chars().take(RESPONSE_KEPT).collect());
                if (200..300).contains(&status) {
                    delivery.status = "success".into();
                } else {
                    delivery.error_class = Some("http_error".into());
                }
            }
            Err((class, message)) => {
                delivery.error_class = Some(class.into());
                delivery.error_message = Some(message);
            }
        }
        delivery
    }

    async fn send(
        &self,
        hook: &Webhook,
        delivery_id: &str,
        body: &str,
    ) -> Result<(u16, String), (&'static str, String)> {
        let timestamp = now_ms() / 1000;
        let url = reqwest::Url::parse(&hook.url).map_err(|e| ("request_error", e.to_string()))?;
        let host = url
            .host_str()
            .ok_or(("request_error", "no host".to_string()))?
            .to_string();
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| ("dns_error", e.to_string()))?
            .collect();
        let addr = addrs
            .iter()
            .copied()
            .find(|a| self.allow_private || is_global(a.ip()))
            .ok_or_else(|| {
                (
                    "request_error",
                    format!("{host} resolves to no address a webhook may be sent to"),
                )
            })?;
        // The address checked is the address used: a name that resolves
        // somewhere else by the time the request connects is not asked again.
        let client = hv2_tls::http_client(None)
            .unwrap_or_default()
            .resolve(&host, addr)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DELIVERY_TIMEOUT)
            .build()
            .unwrap_or_else(|_| self.http.clone());
        let response = client
            .post(url)
            .header("content-type", "application/json")
            .header("e2b-signature-version", "v1")
            .header("e2b-signature", sign(&hook.secret, body))
            .header("hv2-signature-timestamp", timestamp.to_string())
            .header(
                "hv2-signature",
                hmac_signatures(hook, timestamp, now_ms(), body),
            )
            .header("e2b-webhook-id", &hook.id)
            .header("e2b-delivery-id", delivery_id)
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    ("timeout", e.to_string())
                } else {
                    ("transport_error", e.to_string())
                }
            })?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        Ok((status, text))
    }
}

/// E2B's webhook signature: base64 of SHA-256 over the secret followed by
/// the body, without padding.
#[must_use]
pub fn sign(secret: &str, body: &str) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(secret.as_bytes());
    hash.update(body.as_bytes());
    base64_unpadded(&hash.finalize())
}

/// A day: how long a replaced secret keeps signing unless the rotation says.
const DEFAULT_OVERLAP_SECONDS: u64 = 86_400;
const MAX_OVERLAP_SECONDS: u64 = 7 * 86_400;

/// HMAC-SHA256 of `message` under `secret`, in lowercase hex.
fn hmac_hex(secret: &str, message: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes())
        .expect("an HMAC takes a key of any length");
    mac.update(message);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The `hv2-signature` header: `v1=<hex>` where hex is HMAC-SHA256 over
/// `<timestamp>.<body>`, the timestamp being `hv2-signature-timestamp`, so a
/// receiver can refuse a replayed delivery. While a replaced secret is still
/// in its overlap, a second `v1=` follows, space separated; a receiver that
/// has either secret finds its own.
#[must_use]
pub fn hmac_signatures(hook: &Webhook, timestamp: u64, now_ms: u64, body: &str) -> String {
    let message = format!("{timestamp}.{body}");
    let mut header = format!("v1={}", hmac_hex(&hook.secret, message.as_bytes()));
    if let (Some(previous), Some(until)) = (&hook.previous_secret, hook.previous_until_ms) {
        if now_ms < until {
            header.push_str(&format!(" v1={}", hmac_hex(previous, message.as_bytes())));
        }
    }
    header
}

fn base64_unpadded(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// Whether `ip` is an address on the public internet -- not loopback,
/// private, link-local (the cloud metadata service), shared, multicast,
/// documentation, or unspecified.
#[must_use]
pub fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b)) // shared, RFC 6598
                || (a == 192 && b == 0)
                || (a == 198 && (b & 0xfe) == 18) // benchmarking, 198.18.0.0/15
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_global(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            let first = seg[0];
            // NAT64 (RFC 6052): the IPv4 destination rides in the last 32
            // bits, and is what decides. The local-use prefix is never public.
            if first == 0x0064 && seg[1] == 0xff9b {
                if seg[2..6] == [0, 0, 0, 0] {
                    let [a, b] = seg[6].to_be_bytes();
                    let [c, d] = seg[7].to_be_bytes();
                    return is_global(IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)));
                }
                return false; // 64:ff9b:1::/48 and the rest of 64:ff9b::/32
            }
            // 6to4 (2002::/16) and Teredo (2001::/32) tunnel to addresses the
            // name's owner picks, so they reach whatever the relay can.
            if first == 0x2002 || (first == 0x2001 && seg[1] == 0) {
                return false;
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00 // unique local
                || (first & 0xffc0) == 0xfe80 // link-local
                || first == 0x2001 && v6.segments()[1] == 0x0db8)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A team's webhook hears its own team's sandboxes and no other's; an
    /// administrator's hears every one.
    #[tokio::test]
    async fn a_team_webhook_receives_only_its_teams_events() {
        use crate::ownership::TeamId;
        use crate::store::MemoryStore;
        let received = Arc::new(parking_lot::Mutex::new(Vec::<(String, String)>::new()));
        let seen = Arc::clone(&received);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let receiver = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/{hook}",
                    axum::routing::post(move |Path(hook): Path<String>, body: String| {
                        let seen = Arc::clone(&seen);
                        async move {
                            let payload: Value = serde_json::from_str(&body).unwrap();
                            let sandbox = payload["sandbox_id"].as_str().unwrap_or("").to_owned();
                            seen.lock().push((hook, sandbox));
                            StatusCode::OK
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        for (id, team) in [("red", Some("red")), ("admin", None)] {
            store
                .put_webhook(&Webhook {
                    id: id.into(),
                    name: id.into(),
                    url: format!("http://{address}/{id}"),
                    events: vec![],
                    enabled: true,
                    secret: "0123456789abcdef".into(),
                    created_ms: 1,
                    team_id: team.map(|t| TeamId::parse(t).unwrap()),
                    previous_secret: None,
                    previous_until_ms: None,
                })
                .await
                .unwrap();
        }
        let dispatcher = Dispatcher::new(Arc::clone(&store), true);
        for (sandbox, team) in [("sbx-blue", "blue"), ("sbx-red", "red")] {
            let mut event = ClusterEvent::new("sandbox-created", "n", Some(sandbox));
            event.team_id = Some(TeamId::parse(team).unwrap());
            dispatcher.deliver(&event);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while received.lock().len() < 3 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Long enough for a fourth, wrong delivery to have arrived too.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut got = received.lock().clone();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("admin".to_owned(), "sbx-blue".to_owned()),
                ("admin".to_owned(), "sbx-red".to_owned()),
                ("red".to_owned(), "sbx-red".to_owned()),
            ]
        );
        receiver.abort();
    }

    /// A rotation keeps the old secret signing beside the new for the overlap,
    /// through the update route and a real delivery to a loopback receiver.
    #[tokio::test]
    async fn a_delivery_after_a_rotation_verifies_under_either_secret_until_it_ends() {
        use crate::store::MemoryStore;
        let received = Arc::new(parking_lot::Mutex::new(
            Vec::<(String, String, String)>::new(),
        ));
        let seen = Arc::clone(&received);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let receiver = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/",
                    axum::routing::post(move |headers: axum::http::HeaderMap, body: String| {
                        let seen = Arc::clone(&seen);
                        async move {
                            let get = |n: &str| {
                                headers
                                    .get(n)
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or("")
                                    .to_owned()
                            };
                            seen.lock().push((
                                get("hv2-signature"),
                                get("hv2-signature-timestamp"),
                                body,
                            ));
                            StatusCode::OK
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        let hook = Webhook {
            id: "h".into(),
            name: "h".into(),
            url: format!("http://{address}/"),
            events: vec![],
            enabled: true,
            secret: "first-secret-01234".into(),
            created_ms: 1,
            team_id: None,
            previous_secret: None,
            previous_until_ms: None,
        };
        store.put_webhook(&hook).await.unwrap();
        let rotate = |secret: &str, overlap: Option<u64>| {
            let store = Arc::clone(&store);
            let config = WebhookConfiguration {
                signature_secret: Some(secret.to_owned()),
                overlap_seconds: overlap,
                ..Default::default()
            };
            async move {
                update_webhook(State(store), None, Path("h".into()), Json(config))
                    .await
                    .status()
            }
        };
        let dispatcher = Dispatcher::new(Arc::clone(&store), true);
        let deliver = |n: usize| {
            let received = Arc::clone(&received);
            let dispatcher = &dispatcher;
            async move {
                dispatcher.deliver(&ClusterEvent::new("sandbox-created", "n", Some("sbx")));
                let deadline = Instant::now() + Duration::from_secs(5);
                while received.lock().len() < n && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                received.lock().last().cloned().expect("a delivery arrived")
            }
        };
        let verifies = |header: &str, secret: &str, stamp: &str, body: &str| {
            header.split(' ').any(|v| {
                v == format!(
                    "v1={}",
                    hmac_hex(secret, format!("{stamp}.{body}").as_bytes())
                )
            })
        };
        // Rotated with the default overlap: both verify.
        assert_eq!(rotate("second-secret-0123", None).await, StatusCode::OK);
        let (header, stamp, body) = deliver(1).await;
        assert_eq!(header.split(' ').count(), 2, "{header}");
        assert!(verifies(&header, "second-secret-0123", &stamp, &body));
        assert!(verifies(&header, "first-secret-01234", &stamp, &body));
        // Rotated again with no overlap: only the newest.
        assert_eq!(rotate("third-secret-01234", Some(0)).await, StatusCode::OK);
        let (header, stamp, body) = deliver(2).await;
        assert_eq!(header.split(' ').count(), 1, "{header}");
        assert!(verifies(&header, "third-secret-01234", &stamp, &body));
        assert!(!verifies(&header, "second-secret-0123", &stamp, &body));
        // An overlap over a week is refused, and changes nothing.
        assert_eq!(
            rotate("fourth-secret-0123", Some(MAX_OVERLAP_SECONDS + 1)).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            store.webhooks().await.unwrap()[0].secret,
            "third-secret-01234"
        );
        receiver.abort();
    }

    #[test]
    fn a_machine_event_is_a_webhook_payload_but_not_a_sandbox_event() {
        let mut event = ClusterEvent::new("machine-started", "n", None);
        event.machine = Some("dev".into());
        let payload = to_webhook(&event).unwrap();
        assert_eq!(payload["type"], "machine.lifecycle.started");
        assert_eq!(payload["event_label"], "start");
        assert_eq!(payload["machine_name"], "dev");
        assert_eq!(payload["event_data"]["node_id"], "n");
        assert!(payload.get("sandbox_id").is_none());
        // GET /events/sandboxes never lists it.
        assert!(to_e2b(&event).is_none());
        // A machine kind without a machine, or a sandbox kind with one, sends nothing.
        assert!(to_webhook(&ClusterEvent::new("machine-started", "n", None)).is_none());
        let mut odd = ClusterEvent::new("sandbox-created", "n", Some("sbx"));
        odd.machine = Some("dev".into());
        assert!(to_webhook(&odd).is_none());
        assert!(valid_events(&["machine.lifecycle.stopped".into()]).is_ok());
        assert!(valid_events(&["machine.other".into()]).is_err());
        assert!(valid_events(&["volume.lifecycle.created".into()]).is_err());
    }

    /// Only a webhook that names a machine type hears machine events, and a
    /// team's hears only its own team's; the other kinds of hook are as before.
    #[tokio::test]
    async fn a_machine_event_goes_to_the_webhooks_that_name_it() {
        use crate::ownership::TeamId;
        use crate::store::MemoryStore;
        let received = Arc::new(parking_lot::Mutex::new(Vec::<(String, String)>::new()));
        let seen = Arc::clone(&received);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let receiver = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/{hook}",
                    axum::routing::post(move |Path(hook): Path<String>, body: String| {
                        let seen = Arc::clone(&seen);
                        async move {
                            let payload: Value = serde_json::from_str(&body).unwrap();
                            let what = payload["type"].as_str().unwrap_or("").to_owned();
                            seen.lock().push((hook, what));
                            StatusCode::OK
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        let machine_started = vec!["machine.lifecycle.started".to_owned()];
        for (id, events, team) in [
            ("everything", vec![], None),
            ("named", machine_started.clone(), None),
            ("red", machine_started.clone(), Some("red")),
            ("blue", machine_started.clone(), Some("blue")),
            (
                "other-type",
                vec!["machine.lifecycle.deleted".to_owned()],
                None,
            ),
        ] {
            store
                .put_webhook(&Webhook {
                    id: id.into(),
                    name: id.into(),
                    url: format!("http://{address}/{id}"),
                    events,
                    enabled: true,
                    secret: "0123456789abcdef".into(),
                    created_ms: 1,
                    team_id: team.map(|t| TeamId::parse(t).unwrap()),
                    previous_secret: None,
                    previous_until_ms: None,
                })
                .await
                .unwrap();
        }
        let dispatcher = Dispatcher::new(Arc::clone(&store), true);
        let mut event = ClusterEvent::new("machine-started", "n", None);
        event.machine = Some("dev".into());
        event.team_id = Some(TeamId::parse("red").unwrap());
        dispatcher.deliver(&event);
        let deadline = Instant::now() + Duration::from_secs(5);
        while received.lock().len() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut got = received.lock().clone();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("named".to_owned(), "machine.lifecycle.started".to_owned()),
                ("red".to_owned(), "machine.lifecycle.started".to_owned()),
            ]
        );
        receiver.abort();
    }

    #[test]
    fn signatures_are_e2bs() {
        // sha256("secret" + "{}") = 0bbd...; base64 without padding.
        let sig = sign("secret", "{}");
        assert!(!sig.ends_with('='));
        assert_eq!(sig.len(), 43);
        assert_eq!(base64_unpadded(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_unpadded(b"fo"), "Zm8");
    }

    /// RFC 4231, test case 2.
    #[test]
    fn the_hmac_is_rfc_4231s() {
        assert_eq!(
            hmac_hex("Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn a_replaced_secret_signs_beside_the_new_one_until_its_overlap_ends() {
        let mut hook = Webhook {
            id: "h".into(),
            name: "h".into(),
            url: "https://example.com".into(),
            events: vec![],
            enabled: true,
            secret: "new-secret-0123456".into(),
            created_ms: 1,
            team_id: None,
            previous_secret: Some("old-secret-0123456".into()),
            previous_until_ms: Some(10_000),
        };
        let new = format!("v1={}", hmac_hex("new-secret-0123456", b"5.{}"));
        let old = format!("v1={}", hmac_hex("old-secret-0123456", b"5.{}"));
        assert_ne!(new, old);
        assert_eq!(
            hmac_signatures(&hook, 5, 9_999, "{}"),
            format!("{new} {old}")
        );
        assert_eq!(hmac_signatures(&hook, 5, 10_000, "{}"), new);
        hook.previous_secret = None;
        assert_eq!(hmac_signatures(&hook, 5, 0, "{}"), new);
        // The timestamp is signed, so a replay with another one differs.
        assert_ne!(hmac_signatures(&hook, 6, 0, "{}"), new);
    }

    #[tokio::test]
    async fn webhooks_are_capped_per_team() {
        use crate::ownership::TeamId;
        use crate::store::MemoryStore;
        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        let hook = |i: usize, team: Option<&str>| Webhook {
            id: format!("h{i}-{}", team.unwrap_or("admin")),
            name: "n".into(),
            url: "https://example.com/hook".into(),
            events: vec![],
            enabled: true,
            secret: "0123456789abcdef".into(),
            created_ms: 1,
            team_id: team.map(|t| TeamId::parse(t).unwrap()),
            previous_secret: None,
            previous_until_ms: None,
        };
        for i in 0..100 - 1 {
            store.put_webhook(&hook(i, None)).await.unwrap();
        }
        // Another team's webhooks do not count against the administrators'.
        for i in 0..100 {
            store.put_webhook(&hook(i, Some("red"))).await.unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router::<()>(Arc::clone(&store));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = hv2_tls::http_client_new();
        let post = || {
            client
                .post(format!("http://{address}/events/webhooks"))
                .json(&json!({
                    "name": "one more",
                    "url": "https://example.com/hook",
                    "signatureSecret": "0123456789abcdef",
                }))
                .send()
        };
        assert_eq!(post().await.unwrap().status(), StatusCode::CREATED);
        let refused = post().await.unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(store.webhooks().await.unwrap().len(), 2 * 100);
        server.abort();
    }

    #[test]
    fn only_public_addresses_are_global() {
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "198.18.0.1",
            "198.19.255.254",
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1",
            "2002:7f00:1::1",
            "2002:5db8:d822::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
        ] {
            assert!(!is_global(private.parse().unwrap()), "{private}");
        }
        for public in [
            "93.184.216.34",
            "1.1.1.1",
            "198.20.0.1",
            "198.17.255.255",
            "64:ff9b::5db8:d822",
            "2606:4700::1111",
            "2001:4860:4860::8888",
        ] {
            assert!(is_global(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn events_map_to_e2b_types() {
        let e = ClusterEvent::new("sandbox-expired", "n", Some("sb")).with_template("base");
        let v = to_e2b(&e).unwrap();
        assert_eq!(v["type"], "sandbox.lifecycle.killed");
        assert_eq!(v["sandboxTemplateId"], "base");
        assert!(to_e2b(&ClusterEvent::new("node-joined", "n", None)).is_none());
    }

    /// The payload of E2B's webhook documentation, key for key.
    #[test]
    fn a_webhook_payload_has_e2bs_documented_shape() {
        let record = crate::model::SandboxRecord {
            owner_id: None,
            team_id: None,
            sandbox_id: "sb".into(),
            node_id: "n".into(),
            template_id: "base".into(),
            started_at_ms: 1_000,
            end_at_ms: 0,
            cpu_count: 2,
            memory_mb: 512,
            metadata: [("k".to_string(), "v".to_string())].into(),
            envd_version: String::new(),
            descriptor: Value::Null,
            paused: false,
            portable: false,
            volume_mounts: Vec::new(),
            wasm: false,
        };
        let mut e = ClusterEvent::new("sandbox-deleted", "n", Some("sb"));
        e.at_ms = 2_000;
        let v = to_webhook(&e.with_record(&record)).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "event_category",
                "event_data",
                "event_label",
                "events_ttl_days",
                "id",
                "sandbox_build_id",
                "sandbox_execution_id",
                "sandbox_id",
                "sandbox_team_id",
                "sandbox_template_id",
                "timestamp",
                "type",
                "version",
            ]
        );
        assert_eq!(v["event_label"], "kill");
        assert_eq!(v["event_data"]["kill_reason"], "request");
        assert_eq!(v["event_data"]["sandbox_metadata"]["k"], "v");
        let x = &v["event_data"]["execution"];
        assert_eq!(x["vcpu_count"], 2);
        assert_eq!(x["memory_mb"], 512);
        assert_eq!(x["execution_time"], 1_000);
        assert!(x["started_at"]
            .as_str()
            .unwrap()
            .starts_with("1970-01-01T00:00:01"));
        // A created event has metadata and no execution yet.
        let c = ClusterEvent::new("sandbox-created", "n", Some("sb")).with_record(&record);
        let c = to_webhook(&c).unwrap();
        assert!(c["event_data"].get("execution").is_none());
        assert!(c["event_data"].get("kill_reason").is_none());
    }

    /// E2B's documented Python verifier, transcribed: the signature it
    /// computes for a body is the one sent.
    #[test]
    fn the_signature_is_what_e2bs_documented_verifier_expects() {
        // base64(sha256("secret" + "{}")) with its padding stripped, computed
        // independently with Python's hashlib.
        assert_eq!(
            sign("secret", "{}"),
            "e9B8ejqc2/sG6v6Lh2cAHsXgRKkAkGentpGLCOuoSYs"
        );
    }
}
