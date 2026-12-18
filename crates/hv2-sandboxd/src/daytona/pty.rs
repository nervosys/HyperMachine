//! Daytona terminal IDs are scoped to a sandbox. The agent owns the
//! terminal and buffers its output between WebSocket connections.

use super::{
    dt, env_of, guest_error, guest_path, json_body, new_id, ok, unsupported_v0, ActivityGuard,
    AgentVM, ApiError, Arc, Call, Facts, HashMap, IntoResponse, LazyLock, Mutex, Response,
    StatusCode, Value, FS_TIMEOUT,
};
use hv2_agent::PtySize;
use serde_json::json;

#[derive(Clone)]
struct Terminal {
    pid: Option<u32>,
    operations: Arc<tokio::sync::Mutex<()>>,
    info: Value,
}

type Key = (String, String);
static TERMINALS: LazyLock<Mutex<HashMap<Key, Terminal>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn forget(sandbox: &str) {
    TERMINALS.lock().retain(|(id, _), _| id != sandbox);
}

fn size(body: &Value, create: bool) -> Result<PtySize, ApiError> {
    let dimension = |key: &str, default| {
        if create && body[key].is_null() {
            return Ok(default);
        }
        body[key]
            .as_u64()
            .filter(|n| (1..=1000).contains(n))
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| ApiError::new(400, format!("{key} must be 1 to 1000")))
    };
    Ok(PtySize {
        rows: dimension("rows", 24)?,
        cols: dimension("cols", 80)?,
    })
}

fn missing() -> ApiError {
    ApiError::new(404, "no such PTY session")
}

fn remove(key: &Key, pid: Option<u32>) {
    let mut all = TERMINALS.lock();
    if all.get(key).is_some_and(|t| t.pid == pid) {
        all.remove(key);
    }
}

async fn create(
    sandbox: &str,
    vm: &AgentVM,
    facts: &Facts,
    body: &Value,
) -> Result<Response, ApiError> {
    let id = body["id"].as_str().map_or_else(new_id, str::to_owned);
    if id.is_empty() || id.len() > 256 || id.contains('/') {
        return Err(ApiError::new(400, "invalid PTY id"));
    }
    let lazy = body["lazyStart"].as_bool().unwrap_or(false);
    let key = (sandbox.to_owned(), id.clone());
    let duplicate = || ApiError::new(409, "PTY session already exists");
    if TERMINALS.lock().contains_key(&key) {
        return Err(duplicate());
    }
    let size = size(body, true)?;
    let cwd = guest_path(facts, body["cwd"].as_str().unwrap_or("."));
    let envs = env_of(body.get("envs"));
    let info = json!({
        "id":id, "cwd":cwd, "envs":envs, "rows":size.rows, "cols":size.cols,
        "active":!lazy, "lazyStart":lazy, "createdAt":dt::v0_time(crate::now_ms())
    });
    let pid = if lazy {
        None
    } else {
        Some(start(vm, facts, &info).await?)
    };
    {
        let mut all = TERMINALS.lock();
        if let std::collections::hash_map::Entry::Vacant(entry) = all.entry(key) {
            entry.insert(Terminal {
                pid,
                info,
                operations: Arc::default(),
            });
            return Ok((StatusCode::CREATED, axum::Json(json!({"sessionId":id}))).into_response());
        }
    }
    // Another create won the race while the agent was starting the shell.
    if let Some(pid) = pid {
        let _ = vm.signal_in_guest(pid, 9, FS_TIMEOUT).await;
    }
    Err(duplicate())
}

async fn start(vm: &AgentVM, facts: &Facts, info: &Value) -> Result<u32, ApiError> {
    vm.start_in_guest(
        &facts.shell,
        &["-i".into()],
        info["cwd"].as_str(),
        &env_of(info.get("envs")),
        Some(size(info, false)?),
        FS_TIMEOUT,
    )
    .await
    .map_err(|e| guest_error("starting terminal", &e))
}

async fn exchange(vm: &AgentVM, key: &Key, pid: u32, input: &str) -> Result<Value, ApiError> {
    if TERMINALS.lock().get(key).is_none_or(|t| t.pid != Some(pid)) {
        return Err(missing());
    }
    if !input.is_empty() {
        vm.write_stdin_in_guest(pid, input, false, FS_TIMEOUT)
            .await
            .map_err(|e| guest_error("writing terminal input", &e))?;
    }
    let output = vm
        .poll_in_guest(pid, FS_TIMEOUT)
        .await
        .map_err(|e| guest_error("reading terminal", &e))?;
    let mut result = json!({"output":output.stdout});
    if !output.running {
        result["exitCode"] = json!(output.exit_code.unwrap_or(128 + output.signal.unwrap_or(9)));
        remove(key, Some(pid));
    }
    Ok(result)
}

pub(super) async fn route(
    sandbox: &str,
    vm: Arc<AgentVM>,
    active: ActivityGuard,
    facts: &Facts,
    call: Call,
) -> Result<Response, ApiError> {
    let parts: Vec<&str> = call.parts.iter().skip(2).map(String::as_str).collect();
    let method = call.method.as_str();
    match (method, parts.as_slice()) {
        ("POST", []) => return create(sandbox, &vm, facts, &json_body(&call)?).await,
        ("GET", []) => {
            let sessions: Vec<_> = TERMINALS
                .lock()
                .iter()
                .filter(|((id, _), _)| id == sandbox)
                .map(|(_, t)| t.info.clone())
                .collect();
            return Ok(ok(json!({"sessions":sessions})));
        }
        _ => {}
    }
    let Some((id, rest)) = parts.split_first() else {
        return Err(unsupported_v0(&call));
    };
    let key = (sandbox.to_owned(), (*id).to_owned());
    let operations = TERMINALS
        .lock()
        .get(&key)
        .map(|t| t.operations.clone())
        .ok_or_else(missing)?;
    // The first connection starts a lazy shell exactly once, even if a
    // resize or a second connection arrives during startup.
    let _operation = operations.lock().await;
    let terminal = TERMINALS
        .lock()
        .get(&key)
        .filter(|t| Arc::ptr_eq(&operations, &t.operations))
        .cloned()
        .ok_or_else(missing)?;
    let pid = terminal.pid;
    match (method, rest) {
        ("GET", []) => Ok(ok(terminal.info)),
        ("DELETE", []) => {
            if let Some(pid) = pid {
                if let Err(e) = vm.signal_in_guest(pid, 9, FS_TIMEOUT).await {
                    tracing::debug!("signaling pty pid {pid} on delete: {e}");
                }
            }
            remove(&key, pid);
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        ("POST", ["resize"]) => {
            let size = size(&json_body(&call)?, false)?;
            let (rows, cols) = (size.rows, size.cols);
            if let Some(pid) = pid {
                vm.resize_pty_in_guest(pid, size, FS_TIMEOUT)
                    .await
                    .map_err(|e| guest_error("resizing terminal", &e))?;
            }
            let mut all = TERMINALS.lock();
            let t = all
                .get_mut(&key)
                .filter(|t| t.pid == pid)
                .ok_or_else(missing)?;
            t.info["rows"] = json!(rows);
            t.info["cols"] = json!(cols);
            Ok(ok(t.info.clone()))
        }
        ("GET" | "POST", ["connect"]) => {
            if method == "GET" && call.upgrade.is_none() {
                return Err(ApiError::new(400, "WebSocket upgrade required"));
            }
            let pid = if let Some(pid) = pid {
                pid
            } else {
                let pid = start(&vm, facts, &terminal.info).await?;
                let mut all = TERMINALS.lock();
                let t = all.get_mut(&key).ok_or_else(missing)?;
                t.pid = Some(pid);
                t.info["active"] = json!(true);
                pid
            };
            if method == "POST" {
                let body = json_body(&call)?;
                return exchange(&vm, &key, pid, body["input"].as_str().unwrap_or(""))
                    .await
                    .map(ok);
            }
            let upgrade = call
                .upgrade
                .ok_or_else(|| ApiError::new(400, "WebSocket upgrade required"))?;
            Ok(upgrade.on_upgrade(move |socket| async move {
                let _active = active;
                let (vm, key) = (&*vm, &key);
                dt::pty_socket(socket, |input| async move {
                    exchange(vm, key, pid, &input).await
                })
                .await;
            }))
        }
        _ => Err(unsupported_v0(&call)),
    }
}
