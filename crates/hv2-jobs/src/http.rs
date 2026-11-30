//! The REST mirror of `hm jobs`, under `/api/v1/jobs`.
//!
//! - `POST /api/v1/jobs` with a [`JobSpec`] queues it: `201 {"id": ...}`
//! - `GET  /api/v1/jobs[?state=running]` lists states, oldest first
//! - `GET  /api/v1/jobs/{id}` is `{"state": ..., "spec": ...}`
//! - `GET  /api/v1/jobs/{id}/logs?stream=stdout|stderr[&follow=true]` is the
//!   log as text; with `follow`, streamed until the job ends
//! - `POST /api/v1/jobs/{id}/cancel` asks it to stop: `202` with its state
//! - with a shield directory ([`router_with_shields`]), the `/shields` routes
//!   hv2-sandboxd serves, over the shields the store's workers enforce, so
//!   `hm shield --endpoint` reaches them; `GET /shields` lists the workers
//!   whose hits it read, and `GET /shields/hits` adds every worker's hits
//!
//! Submitting a job runs a program on the workers' hosts, so this is a
//! remote-execution endpoint. With a token, every request must carry
//! `Authorization: Bearer <token>` or `x-api-key: <token>` (what `hm shield`
//! sends); `hm jobs serve` refuses to listen anywhere but loopback without
//! one.

use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;

use crate::{JobError, JobSpec, Phase, Store};

#[derive(Clone)]
struct Api {
    store: Store,
    token: Option<String>,
}

/// The `/api/v1/jobs` routes over `store`, requiring `token` when given.
pub fn router(store: Store, token: Option<String>) -> Router {
    router_with_shields(store, token, None)
}

/// [`router`], and with `shields` the `/shields` routes over them, behind the
/// same token.
pub fn router_with_shields(
    store: Store,
    token: Option<String>,
    shields: Option<std::sync::Arc<hv2_shield::node::NodeShields>>,
) -> Router {
    let api = Api { store, token };
    let mut routes = Router::new();
    if let Some(node) = shields {
        routes = routes.merge(hv2_shield::node::router(node));
    }
    routes
        .route("/api/v1/jobs", post(submit).get(list))
        .route("/api/v1/jobs/{id}", get(detail))
        .route("/api/v1/jobs/{id}/logs", get(logs))
        .route("/api/v1/jobs/{id}/cancel", post(cancel))
        .route("/api/v1/schedules", get(schedule_list))
        .route(
            "/api/v1/schedules/{id}",
            post(schedule_create).get(schedule_detail),
        )
        .route("/api/v1/schedules/{id}/publish", post(schedule_publish))
        .route("/api/v1/schedules/{id}/cancel", post(schedule_cancel))
        .route(
            "/api/v1/schedules/{id}/occurrences",
            get(schedule_occurrences),
        )
        .route(
            "/api/v1/schedules/{id}/receipts/{scheduled_ms}",
            get(schedule_receipt).post(schedule_record_result),
        )
        .route_layer(middleware::from_fn_with_state(api.clone(), authorize))
        .with_state(api)
}

/// The store's workers, as enforcers of the shields `hm jobs serve` keeps:
/// what each wrote to `hits/<worker>.json` in the shield directory.
pub struct Workers {
    dir: std::path::PathBuf,
}

impl Workers {
    /// The workers following the shields in `dir`.
    pub fn of(dir: impl Into<std::path::PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
}

impl hv2_shield::node::Enforcers for Workers {
    fn status(&self) -> serde_json::Map<String, serde_json::Value> {
        let (found, unreadable) = hv2_shield::dir::read_hits(&self.dir);
        let workers: Vec<_> = found
            .iter()
            .map(|(name, hits)| json!({ "name": name, "recorded": hits.recorded, "lost": hits.lost }))
            .collect();
        let mut status = serde_json::Map::new();
        status.insert("workers".into(), json!(workers));
        if !unreadable.is_empty() {
            status.insert("unreadableHits".into(), json!(unreadable));
        }
        status
    }

    fn hits(&self) -> Vec<hv2_shield::HitSnapshot> {
        hv2_shield::dir::read_hits(&self.dir)
            .0
            .into_iter()
            .map(|(_, hits)| hits)
            .collect()
    }
}

async fn authorize(State(api): State<Api>, request: Request, next: Next) -> Response {
    if let Some(token) = &api.token {
        let headers = request.headers();
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()))
            .unwrap_or("");
        let ok: bool = presented.len() == token.len()
            && bool::from(presented.as_bytes().ct_eq(token.as_bytes()));
        if !ok {
            return error(StatusCode::UNAUTHORIZED, "a bearer token is required");
        }
    }
    next.run(request).await
}

fn error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": message.to_string() }))).into_response()
}

fn from_job_error(e: JobError) -> Response {
    let status = match &e {
        JobError::NotFound(_) => StatusCode::NOT_FOUND,
        JobError::InvalidSpec(_) => StatusCode::BAD_REQUEST,
        JobError::Conflict(_) => StatusCode::CONFLICT,
        JobError::Io(_) | JobError::Corrupt(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error(status, e)
}

// Schedule publication performs sync filesystem operations. Keep them off the
// async request executor; authentication is shared with every existing route.
async fn schedule_operation(
    status: StatusCode,
    operation: impl FnOnce() -> crate::Result<serde_json::Value> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(operation).await {
        Ok(Ok(value)) => (status, Json(value)).into_response(),
        Ok(Err(error)) => from_job_error(error),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "schedule operation failed",
        ),
    }
}

async fn schedule_create(
    State(api): State<Api>,
    Path(id): Path<String>,
    Json(spec): Json<crate::schedule::IntervalSchedule>,
) -> Response {
    schedule_operation(StatusCode::CREATED, move || {
        api.store.create_interval_schedule(&id, &spec)?;
        Ok(json!({"id": id}))
    })
    .await
}

async fn schedule_detail(State(api): State<Api>, Path(id): Path<String>) -> Response {
    schedule_operation(StatusCode::OK, move || {
        Ok(json!({
            "id": id, "schedule": api.store.interval_schedule(&id)?,
            "cancelled": api.store.interval_schedule_cancelled(&id)?,
            "publication_through_ms": api.store.interval_progress(&id)?
        }))
    })
    .await
}

// The claim token is not part of a receipt: it went to the claimer when the
// claim was made, and POST needs it. Showing it here would let any reader of
// this GET act as that worker.
async fn schedule_receipt(
    State(api): State<Api>,
    Path((id, scheduled_ms)): Path<(String, u64)>,
) -> Response {
    schedule_operation(StatusCode::OK, move || {
        Ok(
            serde_json::to_value(api.store.vm_dispatch_state(&id, scheduled_ms)?.receipt())
                .expect("dispatch receipt serialization"),
        )
    })
    .await
}

async fn schedule_record_result(
    State(api): State<Api>,
    Path((id, scheduled_ms)): Path<(String, u64)>,
    Json(mut completion): Json<crate::dispatch::DispatchCompletion>,
) -> Response {
    completion.origin = crate::dispatch::CompletionOrigin::OperatorRecorded;
    schedule_operation(StatusCode::OK, move || {
        api.store
            .complete_vm_occurrence(&id, scheduled_ms, &completion)?;
        Ok(json!({"schedule_id":id,"scheduled_ms":scheduled_ms,"completion_recorded":true}))
    })
    .await
}

async fn schedule_cancel(State(api): State<Api>, Path(id): Path<String>) -> Response {
    schedule_operation(StatusCode::OK, move || {
        api.store.cancel_interval_schedule(&id)?;
        Ok(json!({"id": id, "cancelled": true}))
    })
    .await
}

fn batch_limit() -> usize {
    100
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleListQuery {
    after: Option<String>,
    #[serde(default = "batch_limit")]
    limit: usize,
}

async fn schedule_list(State(api): State<Api>, Query(query): Query<ScheduleListQuery>) -> Response {
    schedule_operation(StatusCode::OK, move || {
        Ok(json!(api.store.interval_schedule_ids(
            query.after.as_deref(),
            query.limit
        )?))
    })
    .await
}

// There is no `now_ms` here: the horizon is always this server's clock. A
// request that names one is refused by deny_unknown_fields, not silently given
// a different time. Tests inject time through Store::materialize_interval.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishRequest {
    #[serde(default = "batch_limit")]
    limit: usize,
}

async fn schedule_publish(
    State(api): State<Api>,
    Path(id): Path<String>,
    Json(request): Json<PublishRequest>,
) -> Response {
    schedule_operation(StatusCode::OK, move || {
        let records = api
            .store
            .materialize_interval(&id, crate::now_ms(), request.limit)?;
        Ok(json!(records))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OccurrenceQuery {
    after_ms: Option<u64>,
    #[serde(default = "batch_limit")]
    limit: usize,
}

async fn schedule_occurrences(
    State(api): State<Api>,
    Path(id): Path<String>,
    Query(query): Query<OccurrenceQuery>,
) -> Response {
    schedule_operation(StatusCode::OK, move || {
        Ok(json!(api.store.committed_interval_occurrences(
            &id,
            query.after_ms,
            query.limit
        )?))
    })
    .await
}

async fn submit(State(api): State<Api>, Json(spec): Json<JobSpec>) -> Response {
    match api.store.submit(&spec) {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": id }))).into_response(),
        Err(e) => from_job_error(e),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    state: Option<String>,
}

// A GET: it must not requeue or fail lost jobs, so it reads without reaping.
async fn list(State(api): State<Api>, Query(q): Query<ListQuery>) -> Response {
    match api.store.list_states() {
        Ok(all) => Json(
            all.into_iter()
                .filter(|s| {
                    q.state
                        .as_deref()
                        .is_none_or(|want| s.state.as_str() == want)
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => from_job_error(e),
    }
}

async fn detail(State(api): State<Api>, Path(id): Path<String>) -> Response {
    match (api.store.state(&id), api.store.spec(&id)) {
        (Ok(state), Ok(spec)) => Json(json!({ "state": state, "spec": spec })).into_response(),
        (Err(e), _) | (_, Err(e)) => from_job_error(e),
    }
}

async fn cancel(State(api): State<Api>, Path(id): Path<String>) -> Response {
    match api.store.cancel(&id) {
        Ok(state) => (StatusCode::ACCEPTED, Json(state)).into_response(),
        Err(e) => from_job_error(e),
    }
}

#[derive(Deserialize)]
struct LogQuery {
    stream: Option<String>,
    #[serde(default)]
    follow: bool,
}

async fn logs(
    State(api): State<Api>,
    Path(id): Path<String>,
    Query(q): Query<LogQuery>,
) -> Response {
    let stream = q.stream.unwrap_or_else(|| "stdout".into());
    if stream != "stdout" && stream != "stderr" {
        return error(StatusCode::BAD_REQUEST, "stream is stdout or stderr");
    }
    if let Err(e) = api.store.state(&id) {
        return from_job_error(e);
    }
    let path = api.store.log_path(&id, &stream);
    if !q.follow {
        return match tokio::fs::read(&path).await {
            Ok(bytes) => {
                ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], bytes).into_response()
            }
            Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
        };
    }
    // Follow: send what is there, then what is appended, until the job ends
    // and the log has been read to its end once more after that.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(16);
    let store = api.store.clone();
    tokio::spawn(async move {
        let mut sent: u64 = 0;
        loop {
            let ended = store
                .state(&id)
                .map_or(true, |s| s.state.is_final() || s.state == Phase::Cancelled);
            match tokio::fs::read(&path).await {
                Ok(bytes) => {
                    let len = bytes.len() as u64;
                    if len > sent {
                        let chunk = bytes[usize::try_from(sent).unwrap_or(usize::MAX)..].to_vec();
                        sent = len;
                        if tx.send(Ok(chunk)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
            if ended {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn app(dir: &std::path::Path, token: Option<&str>) -> (Store, Router) {
        let store = Store::open(dir).unwrap();
        let r = router(store.clone(), token.map(str::to_string));
        (store, r)
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
        token: Option<&str>,
    ) -> (StatusCode, String) {
        let mut b = HttpRequest::builder().method(method).uri(uri);
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let req = match body {
            Some(json) => b
                .header("content-type", "application/json")
                .body(Body::from(json.to_string())),
            None => b.body(Body::empty()),
        }
        .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn submit_list_detail_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let (store, app) = app(dir.path(), None);
        let (s, body) = call(
            &app,
            "POST",
            "/api/v1/jobs",
            Some(r#"{"command":["x"],"labels":["gpu"],"not_before_ms":18446744073709551615}"#),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (s, body) = call(&app, "GET", "/api/v1/jobs?state=queued", None, None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(body.contains(&id));
        let (_, body) = call(&app, "GET", "/api/v1/jobs?state=running", None, None).await;
        assert_eq!(body, "[]");

        let (s, body) = call(&app, "GET", &format!("/api/v1/jobs/{id}"), None, None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(body.contains("\"gpu\""), "{body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["spec"]["not_before_ms"].as_u64(), Some(u64::MAX));
        assert!(store.claim("worker", &["gpu".into()]).unwrap().is_none());

        let (s, body) = call(
            &app,
            "POST",
            &format!("/api/v1/jobs/{id}/cancel"),
            None,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::ACCEPTED, "{body}");
        assert!(body.contains("cancelled"), "{body}");
        let (s, _) = call(
            &app,
            "POST",
            &format!("/api/v1/jobs/{id}/cancel"),
            None,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);

        let (s, body) = call(&app, "GET", &format!("/api/v1/jobs/{id}/logs"), None, None).await;
        assert_eq!((s, body.as_str()), (StatusCode::OK, ""));
    }

    #[tokio::test]
    async fn calendar_routes_publish_and_cancel_fold_history() {
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = app(dir.path(), Some("calendar-token"));
        let token = Some("calendar-token");
        let spec = r#"{"first_ms":1793520000000,"cron":{"expression":"30 1 * * *","timezone":"America/Los_Angeles"},"job":{"command":["must-not-run"]}}"#;
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/v1/schedules/calendar",
                Some(spec),
                token
            )
            .await
            .0,
            StatusCode::CREATED
        );
        // The horizon is the server's clock. The first two occurrences are due
        // on any date after the second one, so the expected records hold.
        let body = r#"{"limit":2}"#;
        let (status, records) = call(
            &app,
            "POST",
            "/api/v1/schedules/calendar/publish",
            Some(body),
            token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let records: serde_json::Value = serde_json::from_str(&records).unwrap();
        assert_eq!(records[0]["scheduled_ms"], 1793521800000_u64);
        assert_eq!(records[1]["scheduled_ms"], 1793525400000_u64);
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/v1/schedules/calendar/cancel",
                None,
                token
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/v1/schedules/calendar/publish",
                Some(body),
                token
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        let (status, history) = call(
            &app,
            "GET",
            "/api/v1/schedules/calendar/occurrences",
            None,
            token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&history).unwrap(),
            records
        );
    }

    #[tokio::test]
    async fn schedule_receipts_recover_unresolved_and_completed_work() {
        let dir = tempfile::tempdir().unwrap();
        let (store, app) = app(dir.path(), Some("receipt-token"));
        let schedule = serde_json::from_value(json!({"first_ms":100,"every_ms":10,
            "vm":{"sandbox_id":"guest","connection_profile":"local","timeout_secs":30},
            "job":{"command":["true"]}}))
        .unwrap();
        store
            .create_interval_schedule("recover", &schedule)
            .unwrap();
        store.materialize_interval("recover", 100, 1).unwrap();
        let path = "/api/v1/schedules/recover/receipts/100";
        let token = Some("receipt-token");
        assert_eq!(
            call(&app, "GET", path, None, token).await.0,
            StatusCode::NOT_FOUND
        );
        let claim = store.claim_vm_occurrence("recover", 100, "worker").unwrap();
        for presented in [None, Some("wrong")] {
            let (status, body) = call(&app, "GET", path, None, presented).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(!body.contains(&claim.token));
        }
        let (status, body) = call(&app, "GET", path, None, token).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !body.contains(&claim.token),
            "receipt leaked the token: {body}"
        );
        let state: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(state["claim"].get("token").is_none(), "{body}");
        assert_eq!(state["claim"]["worker"], "worker");
        assert_eq!(state["claim"]["occurrence"]["scheduled_ms"], 100);
        assert!(state["completion"].is_null());
        let mut result = json!({"origin":"api_response","claim_token":"wrong","exit_code":7,"timed_out":false,
            "stdout":"durable output","stderr":"","stdout_truncated":false});
        for presented in [None, Some("wrong")] {
            assert_eq!(
                call(&app, "POST", path, Some(&result.to_string()), presented)
                    .await
                    .0,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            call(&app, "POST", path, Some(&result.to_string()), token)
                .await
                .0,
            StatusCode::CONFLICT
        );
        assert!(store
            .vm_dispatch_state("recover", 100)
            .unwrap()
            .completion
            .is_none());
        result["claim_token"] = json!(claim.token);
        result["stdout"] = json!("x".repeat(crate::dispatch::MAX_RECEIPT_OUTPUT_BYTES + 1));
        assert_eq!(
            call(&app, "POST", path, Some(&result.to_string()), token)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        result["stdout"] = json!("durable output");
        assert_eq!(
            call(&app, "POST", path, Some(&result.to_string()), token)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "POST", path, Some(&result.to_string()), token)
                .await
                .0,
            StatusCode::OK
        );
        result["exit_code"] = json!(0);
        assert_eq!(
            call(&app, "POST", path, Some(&result.to_string()), token)
                .await
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/v1/schedules/recover/receipts/110",
                Some(&result.to_string()),
                token
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        store.cancel_interval_schedule("recover").unwrap();
        let reopened = router(
            Store::open(dir.path()).unwrap(),
            Some("receipt-token".into()),
        );
        let (status, body) = call(&reopened, "GET", path, None, token).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !body.contains(&claim.token),
            "receipt leaked the token: {body}"
        );
        let state: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["completion"]["origin"], "operator_recorded");
        assert_eq!(state["completion"]["stdout"], "durable output");
        assert_eq!(state["completion"]["exit_code"], 7);
        assert_eq!(
            call(&reopened, "DELETE", path, None, token).await.0,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            call(
                &reopened,
                "GET",
                "/api/v1/schedules/recover/receipts/invalid",
                None,
                token
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn schedule_routes_authenticate_publish_and_recover_pages() {
        let dir = tempfile::tempdir().unwrap();
        let (store, app) = app(dir.path(), Some("schedule-token"));
        for (method, path) in [
            ("GET", "/api/v1/schedules"),
            ("POST", "/api/v1/schedules/test"),
            ("GET", "/api/v1/schedules/test"),
            ("POST", "/api/v1/schedules/test/publish"),
            ("POST", "/api/v1/schedules/test/cancel"),
            ("GET", "/api/v1/schedules/test/occurrences"),
            ("GET", "/api/v1/schedules/test/receipts/100"),
            ("POST", "/api/v1/schedules/test/receipts/100"),
        ] {
            for token in [None, Some("wrong")] {
                assert_eq!(
                    call(&app, method, path, Some("{}"), token).await.0,
                    StatusCode::UNAUTHORIZED
                );
            }
        }
        let token = Some("schedule-token");
        assert_eq!(
            call(&app, "GET", "/api/v1/schedules", None, token).await,
            (StatusCode::OK, "[]".into())
        );
        let spec = r#"{"first_ms":100,"every_ms":10,"job":{"command":["must-not-execute"]}}"#;
        assert_eq!(
            call(&app, "POST", "/api/v1/schedules/test", Some(spec), token)
                .await
                .0,
            StatusCode::CREATED
        );
        assert_eq!(
            call(&app, "POST", "/api/v1/schedules/test", Some(spec), token)
                .await
                .0,
            StatusCode::CONFLICT
        );
        // A caller-chosen horizon is refused (422, an unknown field), and commits nothing.
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/v1/schedules/test/publish",
                Some(r#"{"now_ms":135,"limit":2}"#),
                token
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(store
            .committed_interval_occurrences("test", None, 1)
            .unwrap()
            .is_empty());
        let (status, body) = call(
            &app,
            "POST",
            "/api/v1/schedules/test/publish",
            Some(r#"{"limit":2}"#),
            token,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let records: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(records.as_array().unwrap().len(), 2);
        assert_eq!(records[1]["scheduled_ms"], 110);
        let (status, body) = call(&app, "GET", "/api/v1/schedules/test", None, token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["publication_through_ms"],
            110
        );
        let (status, body) = call(
            &app,
            "GET",
            "/api/v1/schedules/test/occurrences?after_ms=100&limit=1",
            None,
            token,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()[0]["scheduled_ms"],
            110
        );
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/v1/schedules/test/publish",
                Some(r#"{"limit":0}"#),
                token
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
        assert!(call(
            &app,
            "POST",
            "/api/v1/schedules/test/publish",
            Some(r#"{"typo":1}"#),
            token
        )
        .await
        .0
        .is_client_error());
        assert_eq!(
            call(&app, "GET", "/api/v1/schedules/missing", None, token)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert!(store.list().unwrap().is_empty());
        assert!(store.claim("worker", &[]).unwrap().is_none());
        assert_eq!(
            call(&app, "GET", "/api/v1/schedules?limit=1", None, token).await,
            (StatusCode::OK, "[\"test\"]".into())
        );
        assert_eq!(
            call(&app, "POST", "/api/v1/schedules/test/cancel", None, token)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/v1/schedules/test/publish",
                Some("{}"),
                token
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
    }

    fn read_tree(
        root: &std::path::Path,
    ) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
        let mut files = std::collections::BTreeMap::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        files
    }

    #[tokio::test]
    async fn get_routes_leave_the_store_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        // Every running job is already past its lease, so any reaping a GET
        // did would requeue or fail it.
        store.lease = Duration::ZERO;
        let spec = serde_json::from_str::<JobSpec>(r#"{"command":["x"]}"#).unwrap();
        store.submit(&spec).unwrap();
        let running = store.claim("lost-worker", &[]).unwrap().unwrap().id;
        let schedule = json!({"first_ms":100,"every_ms":10,
            "vm":{"sandbox_id":"guest","connection_profile":"local","timeout_secs":30},
            "job":{"command":["true"]}});
        store
            .create_interval_schedule("snap", &serde_json::from_value(schedule).unwrap())
            .unwrap();
        store.materialize_interval("snap", 100, 1).unwrap();
        store.claim_vm_occurrence("snap", 100, "worker").unwrap();
        let app = router(store.clone(), None);
        let before = read_tree(dir.path());
        for _ in 0..2 {
            for uri in [
                "/api/v1/jobs".to_string(),
                "/api/v1/jobs?state=running".to_string(),
                format!("/api/v1/jobs/{running}"),
                format!("/api/v1/jobs/{running}/logs"),
                "/api/v1/schedules".to_string(),
                "/api/v1/schedules/snap".to_string(),
                "/api/v1/schedules/snap/occurrences".to_string(),
                "/api/v1/schedules/snap/receipts/100".to_string(),
            ] {
                let (status, body) = call(&app, "GET", &uri, None, None).await;
                assert_eq!(status, StatusCode::OK, "GET {uri}: {body}");
            }
        }
        assert_eq!(read_tree(dir.path()), before, "a GET changed the store");
        let (_, body) = call(&app, "GET", "/api/v1/jobs?state=running", None, None).await;
        assert!(body.contains(&running), "{body}");
    }

    #[tokio::test]
    async fn publish_horizon_is_the_servers_clock() {
        let dir = tempfile::tempdir().unwrap();
        let (store, app) = app(dir.path(), None);
        let spec = format!(
            r#"{{"first_ms":{},"every_ms":10,"job":{{"command":["x"]}}}}"#,
            crate::now_ms() + 3_600_000
        );
        assert_eq!(
            call(&app, "POST", "/api/v1/schedules/later", Some(&spec), None)
                .await
                .0,
            StatusCode::CREATED
        );
        // The first occurrence is an hour away by the server's clock.
        let (status, body) = call(
            &app,
            "POST",
            "/api/v1/schedules/later/publish",
            Some(r#"{"limit":5}"#),
            None,
        )
        .await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "[]"));
        // A request-supplied clock is refused, not used.
        for horizon in ["0", "18446744073709551615"] {
            let body = format!(r#"{{"now_ms":{horizon}}}"#);
            assert_eq!(
                call(
                    &app,
                    "POST",
                    "/api/v1/schedules/later/publish",
                    Some(&body),
                    None
                )
                .await
                .0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        assert!(store
            .committed_interval_occurrences("later", None, 1)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn bad_specs_and_unknown_jobs_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, app) = app(dir.path(), None);
        let (s, _) = call(
            &app,
            "POST",
            "/api/v1/jobs",
            Some(r#"{"command":[]}"#),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, _) = call(
            &app,
            "POST",
            "/api/v1/jobs",
            Some(r#"{"command":["x"],"nope":1}"#),
            None,
        )
        .await;
        assert!(s.is_client_error());
        let (s, _) = call(&app, "GET", "/api/v1/jobs/j000-nothere", None, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) = call(&app, "GET", "/api/v1/jobs/..%2F..%2Fetc/logs", None, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn with_a_token_every_route_requires_it() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, app) = app(dir.path(), Some("s3cret"));
        for (m, uri, body) in [
            ("GET", "/api/v1/jobs", None),
            ("POST", "/api/v1/jobs", Some(r#"{"command":["x"]}"#)),
        ] {
            let (s, _) = call(&app, m, uri, body, None).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {uri}");
            let (s, _) = call(&app, m, uri, body, Some("wrong!")).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {uri}");
        }
        let (s, _) = call(&app, "GET", "/api/v1/jobs", None, Some("s3cret")).await;
        assert_eq!(s, StatusCode::OK);
    }

    /// The shield routes sit behind the store's token, take `x-api-key` as
    /// `hm shield` sends it, and report the workers' hits with the node's.
    #[tokio::test]
    async fn shields_are_served_behind_the_token_with_the_workers_hits() {
        let dir = tempfile::tempdir().unwrap();
        let shields_dir = dir.path().join("shields");
        let node = hv2_shield::node::NodeShields::open(
            &hv2_shield::node::NodeOptions {
                dir: Some(shields_dir.clone()),
                policy: hv2_shield::registry::Policy::default(),
            },
            Workers::of(&shields_dir),
        )
        .unwrap();
        let worker = hv2_shield::Live::default();
        worker.record_lost(5);
        hv2_shield::dir::write_hits(&shields_dir, "host-1", &worker.hits()).unwrap();

        let store = Store::open(dir.path().join("store")).unwrap();
        let app = router_with_shields(
            store,
            Some("s3cret".into()),
            Some(std::sync::Arc::new(node)),
        );
        let (status, _) = call(&app, "GET", "/shields", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let req = HttpRequest::builder()
            .uri("/shields")
            .header("x-api-key", "s3cret")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let listed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(listed["persistent"], true);
        assert_eq!(listed["workers"][0]["name"], "host-1");

        let (status, body) = call(&app, "GET", "/shields/hits", None, Some("s3cret")).await;
        assert_eq!(status, StatusCode::OK);
        let hits: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(hits["lost"], 5, "{body}");
    }
}
