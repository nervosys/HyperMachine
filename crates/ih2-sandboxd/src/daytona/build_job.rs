//! Daytona 0.x image creation publishes a sandbox ID before its build ends.
//! This holds the pending status and the build engine's output until the
//! actual sandbox with that ID is ready.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use ih2_cluster::daytona::{self as dt, ApiError, CreatePlan};
use ih2_cluster::model::SandboxRecord;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use super::{not_found, v0_error, AppState};

const MAX_JOBS: usize = 128;
const RETENTION: Duration = Duration::from_secs(3600);
const MAX_LINES: usize = 2048;
const MAX_LINE_BYTES: usize = 1024;

static JOBS: LazyLock<Mutex<HashMap<String, Arc<Job>>>> = LazyLock::new(Mutex::default);

#[derive(Clone, Default)]
enum Outcome {
    #[default]
    Building,
    Ready,
    Failed(String),
    Canceled,
}

struct Job {
    record: SandboxRecord,
    started: Instant,
    log: Arc<BuildLog>,
}

#[derive(Default)]
struct Output {
    outcome: Outcome,
    lines: VecDeque<Bytes>,
    end: u64,
}

#[derive(Default)]
pub(crate) struct BuildLog {
    output: Mutex<Output>,
    revision: watch::Sender<u64>,
    canceled: watch::Sender<bool>,
}

impl BuildLog {
    pub(crate) fn push(&self, text: &str) {
        let mut output = self.output.lock();
        if !matches!(output.outcome, Outcome::Building) {
            return;
        }
        let mut pushed = false;
        for part in text.split('\n') {
            let line = part.trim_end_matches('\r');
            let mut until = line.len().min(MAX_LINE_BYTES);
            while !line.is_char_boundary(until) {
                until -= 1;
            }
            if output.lines.len() == MAX_LINES {
                output.lines.pop_front();
            }
            output
                .lines
                .push_back(Bytes::from(format!("{}\n", &line[..until])));
            output.end += 1;
            pushed = true;
        }
        if pushed {
            self.revision.send_replace(output.end);
        }
    }

    pub(crate) fn is_canceled(&self) -> bool {
        *self.canceled.borrow()
    }

    pub(crate) async fn wait_canceled(&self) {
        let mut rx = self.canceled.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow_and_update() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }

    /// A delete wins over a build outcome that has not been published yet.
    fn finish(&self, outcome: Outcome) -> bool {
        let is_cancel = matches!(outcome, Outcome::Canceled);
        let mut output = self.output.lock();
        if !matches!(output.outcome, Outcome::Building) {
            return false;
        }
        output.outcome = outcome;
        if is_cancel {
            self.canceled.send_replace(true);
        }
        self.revision.send_replace(output.end);
        true
    }
}

pub(super) fn start(
    state: Arc<AppState>,
    plan: CreatePlan,
    toolbox: &str,
) -> Result<Value, ApiError> {
    let id = crate::new_sandbox_id();
    let now = crate::now_ms();
    let sizes = crate::Sizes::of(&state.opts);
    let record = SandboxRecord {
        sandbox_id: id.clone(),
        owner_id: None,
        team_id: None,
        node_id: state.node_id.clone(),
        template_id: String::new(),
        started_at_ms: now,
        end_at_ms: now,
        cpu_count: sizes.cpus,
        memory_mb: sizes.memory_mb,
        metadata: serde_json::from_value(plan.sandbox["metadata"].clone()).unwrap_or_default(),
        envd_version: String::new(),
        descriptor: Value::Null,
        paused: false,
        portable: false,
        volume_mounts: Vec::new(),
        wasm: crate::is_wasm(&state),
    };
    let pending = dt::sandbox_v0(&record, toolbox, Some("pending_build"));
    let job = Arc::new(Job {
        record,
        started: Instant::now(),
        log: Arc::default(),
    });
    {
        let mut jobs = JOBS.lock();
        jobs.retain(|_, existing| {
            existing.started.elapsed() < RETENTION
                || matches!(existing.log.output.lock().outcome, Outcome::Building)
        });
        if jobs.len() == MAX_JOBS {
            let oldest = jobs
                .iter()
                .filter(|(_, job)| !matches!(job.log.output.lock().outcome, Outcome::Building))
                .min_by_key(|(_, job)| job.started)
                .map(|(id, _)| id.clone())
                .ok_or_else(|| ApiError::new(503, "too many active Daytona image builds"))?;
            jobs.remove(&oldest);
        }
        jobs.insert(id.clone(), Arc::clone(&job));
    }
    tokio::spawn(async move {
        match super::create_with_log(&state, plan, id.clone(), Some(Arc::clone(&job.log))).await {
            Ok(_) if !job.log.finish(Outcome::Ready) => {
                let _ = super::delete(&state, &id).await;
            }
            Ok(_) => {}
            Err(error) => {
                if !job.log.is_canceled() {
                    job.log.push(&error.message);
                    job.log.finish(Outcome::Failed(error.message));
                }
            }
        }
    });
    Ok(pending)
}

pub(super) fn descriptor(id: &str, toolbox: &str) -> Option<Value> {
    let job = JOBS.lock().get(id).cloned()?;
    let outcome = job.log.output.lock().outcome.clone();
    match outcome {
        Outcome::Building => Some(dt::sandbox_v0(
            &job.record,
            toolbox,
            Some("building_snapshot"),
        )),
        Outcome::Failed(reason) => {
            let mut value = dt::sandbox_v0(&job.record, toolbox, Some("build_failed"));
            value["errorReason"] = json!(reason);
            Some(value)
        }
        Outcome::Ready | Outcome::Canceled => None,
    }
}

pub(super) fn cancel(id: &str, toolbox: &str) -> Option<Value> {
    let job = JOBS.lock().get(id).cloned()?;
    if job.log.finish(Outcome::Canceled) {
        return Some(dt::sandbox_v0(&job.record, toolbox, Some("destroyed")));
    }
    None
}

pub(super) fn has_logs(id: &str) -> bool {
    JOBS.lock().contains_key(id)
}

pub(super) fn logs(id: &str) -> Response {
    let Some(job) = JOBS.lock().get(id).cloned() else {
        return v0_error(&not_found(id));
    };
    let (sender, receiver) = mpsc::channel::<Result<Bytes, std::convert::Infallible>>(16);
    tokio::spawn(async move {
        let mut cursor = 0u64;
        let mut revision = job.log.revision.subscribe();
        loop {
            let (lines, end, done) = {
                let output = job.log.output.lock();
                let available = output.end.saturating_sub(output.lines.len() as u64);
                let skip = cursor.saturating_sub(available) as usize;
                let lines = output.lines.iter().skip(skip).cloned().collect::<Vec<_>>();
                (
                    lines,
                    output.end,
                    !matches!(output.outcome, Outcome::Building),
                )
            };
            for line in lines {
                if sender.send(Ok(line)).await.is_err() {
                    return;
                }
            }
            if done {
                return;
            }
            cursor = end;
            tokio::select! {
                _ = sender.closed() => return,
                _ = revision.changed() => {}
            }
        }
    });
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(receiver)),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_wakes_waiter_and_blocks_ready_publication() {
        let log = Arc::new(BuildLog::default());
        log.push("step 1\nstep 2");
        let waiter = Arc::clone(&log);
        let handle = tokio::spawn(async move {
            waiter.wait_canceled().await;
            waiter.is_canceled()
        });
        assert!(log.finish(Outcome::Canceled));
        assert!(handle.await.unwrap());
        assert!(!log.finish(Outcome::Ready));
        log.push("ignored after cancel");
        let output = log.output.lock();
        assert_eq!(output.lines.len(), 2);
        assert_eq!(output.lines[0].as_ref(), b"step 1\n");
        assert_eq!(output.lines[1].as_ref(), b"step 2\n");
    }

    #[tokio::test]
    async fn logs_stream_delivers_lines_and_closes_on_failure() {
        let id = format!("test-job-{}", uuid::Uuid::new_v4().simple());
        let record = SandboxRecord {
            sandbox_id: id.clone(),
            owner_id: None,
            team_id: None,
            node_id: "node-1".into(),
            template_id: String::new(),
            started_at_ms: 0,
            end_at_ms: 0,
            cpu_count: 1,
            memory_mb: 512,
            metadata: Default::default(),
            envd_version: String::new(),
            descriptor: Value::Null,
            paused: false,
            portable: false,
            volume_mounts: Vec::new(),
            wasm: false,
        };
        let job = Arc::new(Job {
            record,
            started: Instant::now(),
            log: Arc::default(),
        });
        JOBS.lock().insert(id.clone(), Arc::clone(&job));
        assert_eq!(
            descriptor(&id, "http://t").unwrap()["state"],
            "building_snapshot"
        );
        let response = logs(&id);
        let writer = Arc::clone(&job);
        tokio::spawn(async move {
            writer.log.push("[1/1] RUN false");
            writer.log.push("step 1: failed");
            writer.log.finish(Outcome::Failed("step 1: failed".into()));
        });
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(body.contains("[1/1] RUN false\n"), "{body:?}");
        assert!(body.contains("step 1: failed\n"), "{body:?}");
        let desc = descriptor(&id, "http://t").unwrap();
        assert_eq!(desc["state"], "build_failed");
        assert_eq!(desc["errorReason"], "step 1: failed");
        JOBS.lock().remove(&id);
    }
}
