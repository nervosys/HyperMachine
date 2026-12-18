//! The Daytona toolbox's file, code and git routes, run in the guest with
//! its own tools (`grep`, `find`, `chmod`, `mv`, `git`, the language's
//! interpreter), answering as Daytona's toolbox answers: the same statuses
//! (201 for a new branch, 204 for a deleted one, 409 for a move onto an
//! existing path, 408 for code that ran out of time), the same shapes, and
//! the same error texts where an SDK may read them.
//!
//! Behaviour follows Daytona's toolbox API (its OpenAPI description and how
//! its daemon behaves); nothing here is taken from its source.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hv2_agent::AgentVM;
use hv2_cluster::daytona::{self as dt, ApiError};
use serde_json::{json, Value};

use super::{
    guest_path, json_body, ok, run, stat, Call, Facts, Ran, FILE_TIMEOUT, FS_TIMEOUT, READ_LIMIT,
};

/// What a git command may take: a clone of a large repository.
const GIT_TIMEOUT: Duration = Duration::from_secs(600);

/// The line a chart is printed on, by Daytona's matplotlib hook, for
/// `code-run` to collect and strip from the output.
const ARTIFACT_MARKER: &str = "dtn_artifact_k39fd2:";

/// Whether these routes answer `method` on `parts`.
pub(super) fn handles(method: &str, parts: &[&str]) -> bool {
    matches!(
        (method, parts),
        ("GET", ["files", "find" | "search"])
            | ("GET", ["lsp", "document-symbols" | "workspacesymbols"])
            | ("POST", ["lsp", "start" | "stop" | "did-open" | "did-close"])
            | ("GET" | "POST", ["process", "interpreter", "context"])
            | ("DELETE", ["process", "interpreter", "context", _])
            | ("POST", ["process", "interpreter", "execute"])
            | ("POST", ["files", "replace" | "permissions" | "move"])
            | ("POST", ["process", "code-run"])
            | ("GET", ["git", "status" | "branches" | "history"])
            | (
                "POST",
                [
                    "git",
                    "clone" | "branches" | "checkout" | "add" | "commit" | "pull" | "push"
                ]
            )
            | ("DELETE", ["git", "branches"])
    )
}

pub(super) async fn call_v0(
    vm: &AgentVM,
    facts: &Facts,
    call: &Call,
) -> Result<Response, ApiError> {
    let parts: Vec<&str> = call.parts.iter().map(String::as_str).collect();
    match (call.method.as_str(), parts.as_slice()) {
        (method, ["lsp", op]) => {
            let args = if method == "GET" {
                json!(call.query)
            } else {
                json_body(call)?
            };
            let data = args.to_string();
            if data.len() > 32768 {
                return Err(ApiError::new(413, "symbol query too large"));
            }
            python(vm, facts, include_str!("symbols.py"), op, &data, FS_TIMEOUT)
                .await
                .map(ok)
        }
        ("GET", ["process", "interpreter", "context"]) => {
            interpreter(vm, facts, "list", json!({})).await.map(ok)
        }
        ("POST", ["process", "interpreter", "context"]) => {
            let mut body = json_body(call)?;
            if !body.is_object() {
                return Err(ApiError::new(400, "expected an object"));
            }
            body["contextId"] = json!(super::new_id());
            interpreter(vm, facts, "create", body).await.map(ok)
        }
        ("DELETE", ["process", "interpreter", "context", id]) => {
            interpreter(vm, facts, "delete", json!({"contextId": id})).await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        ("POST", ["process", "interpreter", "execute"]) => {
            interpreter(vm, facts, "execute", json_body(call)?)
                .await
                .map(ok)
        }
        ("GET", ["files", "find"]) => find(vm, facts, call).await,
        ("GET", ["files", "search"]) => search(vm, facts, call).await,
        ("POST", ["files", "replace"]) => replace(vm, facts, call).await,
        ("POST", ["files", "permissions"]) => permissions(vm, facts, call).await,
        ("POST", ["files", "move"]) => move_path(vm, facts, call).await,
        ("POST", ["process", "code-run"]) => code_run(vm, facts, call).await,
        (method, ["git", what]) => git(vm, facts, call, method, what).await,
        _ => Err(ApiError::new(404, "no such toolbox route")),
    }
}

async fn python(
    vm: &AgentVM,
    facts: &Facts,
    source: &str,
    op: &str,
    argument: &str,
    timeout: Duration,
) -> Result<Value, ApiError> {
    let script = format!(
        "python3 -I -c {} {} {}",
        dt::sh_quote(source),
        dt::sh_quote(op),
        dt::sh_quote(argument)
    );
    let ran = run(vm, facts, script, timeout).await?;
    if ran.timed_out {
        return Err(ApiError::new(408, "Python operation timed out"));
    }
    let (status, result): (u16, Value) = serde_json::from_str(&ran.stdout)
        .map_err(|_| ApiError::new(502, format!("guest Python: {}", ran.stderr.trim())))?;
    if status != 200 {
        return Err(ApiError::new(
            status,
            result.as_str().unwrap_or("guest Python failed"),
        ));
    }
    Ok(result)
}

pub(super) async fn interpreter(
    vm: &AgentVM,
    facts: &Facts,
    op: &str,
    mut body: Value,
) -> Result<Value, ApiError> {
    if op == "execute" && !body["code"].is_string() {
        return Err(ApiError::new(400, "expected a code string"));
    }
    let timeout = if op == "execute" {
        super::command_timeout(Some(body["timeout"].as_u64().unwrap_or(600)))
    } else {
        FS_TIMEOUT
    };
    body["timeout"] = json!(timeout.as_secs());
    let file = format!("/tmp/.hv2-interpreter-{}", super::new_id());
    vm.write_file_in_guest(&file, body.to_string().into_bytes(), FILE_TIMEOUT)
        .await
        .map_err(|e| ApiError::new(500, format!("writing interpreter request: {e}")))?;
    let result = python(
        vm,
        facts,
        include_str!("interpreter.py"),
        op,
        &file,
        timeout + Duration::from_secs(3),
    )
    .await;
    if result.is_err() {
        let _ = vm.remove_in_guest(&file, false, true, FS_TIMEOUT).await;
    }
    result
}

/// An empty 200, as Daytona answers a change that has nothing to report.
fn done() -> Response {
    StatusCode::OK.into_response()
}

fn required<'a>(call: &'a Call, name: &str) -> Result<&'a str, ApiError> {
    call.query
        .get(name)
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::new(400, format!("bad request: {name} is required")))
}

/// A shell command line of `words`, each quoted.
fn line(words: &[&str]) -> String {
    words
        .iter()
        .map(|w| dt::sh_quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

// ------------------------------------------------------------------ files

/// `GET /files/find?path=&pattern=`: lines holding `pattern`, a literal and
/// case-sensitive substring, in every file under `path` that is not binary;
/// hidden files included, links not followed, line numbers from 1. A path
/// that does not exist finds nothing.
async fn find(vm: &AgentVM, facts: &Facts, call: &Call) -> Result<Response, ApiError> {
    let path = guest_path(facts, required(call, "path")?);
    let pattern = required(call, "pattern")?;
    // -I skips binary files, -Z ends each file name with a NUL so a name
    // with a colon in it is still read right.
    let script = format!(
        "grep -rnFIZ -e {} -- {} 2>/dev/null; true",
        dt::sh_quote(pattern),
        dt::sh_quote(&path)
    );
    let ran = run(vm, facts, script, FS_TIMEOUT).await?;
    Ok(ok(Value::Array(parse_grep(&ran.stdout))))
}

/// `grep -nZ` output: `file NUL line:content` per line.
fn parse_grep(out: &str) -> Vec<Value> {
    out.lines()
        .filter_map(|l| {
            let (file, rest) = l.split_once('\0')?;
            let (number, content) = rest.split_once(':')?;
            let line: u64 = number.parse().ok()?;
            Some(json!({ "file": file, "line": line, "content": content }))
        })
        .collect()
}

/// `GET /files/search?path=&pattern=`: every path under `path`, itself
/// included, whose base name matches the glob `pattern`.
async fn search(vm: &AgentVM, facts: &Facts, call: &Call) -> Result<Response, ApiError> {
    let path = guest_path(facts, required(call, "path")?);
    let pattern = required(call, "pattern")?;
    let script = format!(
        "find {} -name {} -print0 2>/dev/null; true",
        dt::sh_quote(&path),
        dt::sh_quote(pattern)
    );
    let ran = run(vm, facts, script, FS_TIMEOUT).await?;
    let files: Vec<&str> = ran.stdout.split('\0').filter(|f| !f.is_empty()).collect();
    Ok(ok(json!({ "files": files })))
}

/// `POST /files/replace`: every literal occurrence of `pattern` in each file
/// becomes `newValue`; one result per file, in order, always 200.
async fn replace(vm: &AgentVM, facts: &Facts, call: &Call) -> Result<Response, ApiError> {
    let body = json_body(call)?;
    let invalid = || {
        ApiError::new(
            400,
            "invalid body request: give files, pattern and newValue",
        )
    };
    let files = body
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let pattern = body
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(invalid)?;
    let new_value = body
        .get("newValue")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let mut results = Vec::with_capacity(files.len());
    for file in files.iter().filter_map(Value::as_str) {
        let path = guest_path(facts, file);
        // Read first: a write would make a file that is not there.
        let outcome = match vm.read_file_in_guest(&path, READ_LIMIT, FILE_TIMEOUT).await {
            Err(e) => Err(format!("open {file}: {e}")),
            Ok(data) => {
                match replace_all(&data, pattern.as_bytes(), new_value.as_bytes(), READ_LIMIT) {
                    Err(e) => Err(format!("replace {file}: {e}")),
                    Ok(replaced) => vm
                        .write_file_in_guest(&path, replaced, FILE_TIMEOUT)
                        .await
                        .map_err(|e| format!("write {file}: {e}")),
                }
            }
        };
        results.push(match outcome {
            Ok(()) => json!({ "file": file, "success": true }),
            Err(error) => json!({ "file": file, "success": false, "error": error }),
        });
    }
    Ok(ok(Value::Array(results)))
}

fn replace_all(
    data: &[u8],
    pattern: &[u8],
    with: &[u8],
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let mut out = Vec::with_capacity(data.len().min(cap));
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(pattern) {
            if out.len().saturating_add(with.len()) > cap {
                return Err(format!("replacement output exceeds {max_bytes} byte limit"));
            }
            out.extend_from_slice(with);
            i += pattern.len();
        } else {
            if out.len().saturating_add(1) > cap {
                return Err(format!("replacement output exceeds {max_bytes} byte limit"));
            }
            out.push(data[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// `POST /files/permissions?path=&mode=&owner=&group=`: `mode` octal (`644`
/// or `0644`, the permission bits only), `owner` and `group` names or ids.
async fn permissions(vm: &AgentVM, facts: &Facts, call: &Call) -> Result<Response, ApiError> {
    let path = guest_path(facts, required(call, "path")?);
    stat(vm, &path).await?;
    let given = |name: &str| {
        call.query
            .get(name)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    };
    let mut script = String::new();
    if let Some(mode) = given("mode") {
        let bits = u32::from_str_radix(mode, 8)
            .ok()
            .filter(|m| *m <= 0o7777)
            .ok_or_else(|| ApiError::new(400, format!("invalid mode format: {mode}")))?;
        script.push_str(&line(&[
            "chmod",
            &format!("{:o}", bits & 0o777),
            "--",
            &path,
        ]));
        script.push_str(" || exit 1\n");
    }
    let owner = given("owner");
    let group = given("group");
    for name in owner.iter().chain(group.iter()) {
        if name.starts_with('-') || name.contains(':') {
            return Err(ApiError::new(
                400,
                format!("bad request: invalid owner or group: {name}"),
            ));
        }
    }
    let spec = match (owner, group) {
        (Some(o), Some(g)) => Some(format!("{o}:{g}")),
        (Some(o), None) => Some(o.to_string()),
        (None, Some(g)) => Some(format!(":{g}")),
        (None, None) => None,
    };
    if let Some(spec) = spec {
        script.push_str(&line(&["chown", &spec, "--", &path]));
        script.push('\n');
    }
    if script.is_empty() {
        return Ok(done());
    }
    let ran = run(vm, facts, format!("exec 2>&1\n{script}"), FS_TIMEOUT).await?;
    if ran.exit_code != 0 {
        return Err(ApiError::new(400, ran.stdout.trim().to_string()));
    }
    Ok(done())
}

/// `POST /files/move?source=&destination=`: 404 for a source or a
/// destination directory that is not there, 409 for a destination that is.
async fn move_path(vm: &AgentVM, facts: &Facts, call: &Call) -> Result<Response, ApiError> {
    let source = guest_path(facts, required(call, "source")?);
    let destination = guest_path(facts, required(call, "destination")?);
    stat(vm, &source).await?;
    let parent = match destination.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) | None => "/".to_string(),
        Some((dir, _)) => dir.to_string(),
    };
    stat(vm, &parent).await?;
    if stat(vm, &destination).await.is_ok() {
        return Err(ApiError::new(
            409,
            format!("conflict: destination already exists: {destination}"),
        ));
    }
    // mv copies and removes where a rename cannot cross file systems.
    let ran = run(
        vm,
        facts,
        format!("exec 2>&1\n{}", line(&["mv", "--", &source, &destination])),
        FS_TIMEOUT,
    )
    .await?;
    if ran.exit_code != 0 {
        return Err(ApiError::new(400, ran.stdout.trim().to_string()));
    }
    Ok(done())
}

// ------------------------------------------------------------------- code

/// `POST /process/code-run`: `code` in `language` (python, javascript or
/// typescript), with `argv` after it and `envs` set; stdout and stderr
/// together as `result`, charts printed on marker lines collected as
/// `artifacts` and taken out of it. Out of time is 408, not an exit code.
async fn code_run(vm: &AgentVM, facts: &Facts, call: &Call) -> Result<Response, ApiError> {
    let body = json_body(call)?;
    let code = body
        .get("code")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .ok_or_else(|| ApiError::new(400, "invalid body request: give code and language"))?;
    let language = body
        .get("language")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::new(400, "invalid body request: give code and language"))?;
    let mut env = BTreeMap::new();
    if let Some(envs) = body.get("envs").and_then(Value::as_object) {
        for (name, value) in envs {
            if !dt::valid_env_name(name) {
                return Err(ApiError::new(
                    400,
                    format!("bad request: invalid environment variable name: '{name}'"),
                ));
            }
            env.insert(name.clone(), value.as_str().unwrap_or_default().to_string());
        }
    }
    let argv: Vec<String> = body
        .get("argv")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(dt::sh_quote)
        .collect();
    let argv = argv.join(" ");
    let file = format!("/tmp/.hv2-code-{}", super::new_id());
    // Each as Daytona runs it: the program on stdin, so it sees itself as
    // `-`; JavaScript's argv made to start at the arguments.
    let (source, command) = match language {
        "python" => (code.to_string(), format!("python3 -u - {argv} < {file}")),
        "javascript" => (
            format!("process.argv.splice(1, 1);\n{code}"),
            format!("node - {argv} < {file}"),
        ),
        "typescript" => (
            format!("process.argv.splice(1, 1);\n{code}"),
            format!(
                "mv {file} {file}.ts && file={file}.ts && npm_config_loglevel=error npx ts-node -T \
                 --ignore-diagnostics 5107 -O '{{\"module\":\"CommonJS\"}}' \"$file\" {argv}"
            ),
        ),
        other => {
            return Err(ApiError::new(
                400,
                format!("bad request: unsupported language: {other}"),
            ))
        }
    };
    vm.write_file_in_guest(&file, source.into_bytes(), FILE_TIMEOUT)
        .await
        .map_err(|e| ApiError::new(500, format!("writing the code: {e}")))?;
    let script = dt::oneoff_script(
        &format!("{command}\nrc=$?\nrm -f {file} {file}.ts\nexit $rc"),
        None,
        &env,
        true,
    );
    let timeout = super::command_timeout(body.get("timeout").and_then(Value::as_u64));
    let ran: Ran = run(vm, facts, script, timeout).await?;
    if ran.timed_out {
        let _ = vm.remove_in_guest(&file, false, true, FS_TIMEOUT).await;
        return Err(ApiError::new(
            408,
            "request timeout: command execution timeout",
        ));
    }
    let (result, charts) = take_artifacts(&ran.stdout);
    let mut answer = json!({ "exitCode": ran.exit_code, "result": result });
    if !charts.is_empty() {
        answer["artifacts"] = json!({ "charts": charts });
    }
    Ok(ok(answer))
}

/// The output without its marker lines, and the charts they carried.
fn take_artifacts(out: &str) -> (String, Vec<Value>) {
    let mut kept = Vec::new();
    let mut charts = Vec::new();
    for l in out.split('\n') {
        match l.strip_prefix(ARTIFACT_MARKER) {
            Some(payload) => {
                if let Ok(artifact) = serde_json::from_str::<Value>(payload.trim()) {
                    if artifact.get("type").and_then(Value::as_str) == Some("chart") {
                        if let Some(chart) = artifact.get("value") {
                            charts.push(chart.clone());
                        }
                    }
                }
            }
            None => kept.push(l),
        }
    }
    (kept.join("\n"), charts)
}

// -------------------------------------------------------------------- git

/// The git CLI with no hooks, no credential helper and no prompt: a
/// repository the workload cloned cannot run code through a hook here, and
/// a missing credential fails rather than waits.
const GIT: &str = "git -c core.hooksPath=/dev/null -c credential.helper= -c commit.gpgsign=false";

async fn git(
    vm: &AgentVM,
    facts: &Facts,
    call: &Call,
    method: &str,
    what: &str,
) -> Result<Response, ApiError> {
    // Reads name the repository in the query, changes in the body.
    let body = if method == "GET" {
        Value::Null
    } else {
        json_body(call)?
    };
    let field = |name: &str| -> Option<&str> {
        body.get(name)
            .and_then(Value::as_str)
            .or_else(|| call.query.get(name).map(String::as_str))
            .filter(|v| !v.is_empty())
    };
    let need = |name: &str| {
        field(name).ok_or_else(|| {
            ApiError::new(
                400,
                format!("invalid body request: invalid request body: {name} is required"),
            )
        })
    };
    let path = guest_path(facts, need("path")?);
    let repo = |args: &[&str]| {
        let mut words = vec!["-C", path.as_str()];
        words.extend_from_slice(args);
        format!("{GIT} {}", line(&words))
    };
    match (method, what) {
        ("POST", "clone") => {
            let url = need("url")?;
            let url = if url.contains("://") || url.contains('@') {
                url.to_string()
            } else {
                format!("https://{url}")
            };
            let mut words = vec![];
            if body.get("insecure_skip_tls").and_then(Value::as_bool) == Some(true) {
                words.extend(["-c", "http.sslVerify=false"]);
            }
            words.extend(["clone", "--single-branch"]);
            let branch = field("branch");
            if let Some(branch) = branch {
                words.extend(["--branch", branch]);
            }
            words.extend(["--", url.as_str(), path.as_str()]);
            let mut script = format!("{GIT} {}", line(&words));
            if let Some(commit) = field("commit_id") {
                script.push_str(&format!(" && {}", repo(&["checkout", commit])));
            }
            git_run(vm, facts, &body, "clone", &script).await?;
            Ok(done())
        }
        ("GET", "status") => status(vm, facts, &repo).await,
        ("GET", "branches") => {
            let out = git_run(
                vm,
                facts,
                &body,
                "branch",
                &repo(&["for-each-ref", "--format=%(refname:short)", "refs/heads"]),
            )
            .await?;
            let branches: Vec<&str> = out.lines().filter(|l| !l.is_empty()).collect();
            // Daytona's toolbox answers null, not [], for a repository with
            // no branches yet.
            Ok(ok(json!({
                "branches": if branches.is_empty() { Value::Null } else { json!(branches) }
            })))
        }
        ("POST", "branches") => {
            let name = need("name")?;
            // Made from HEAD, and checked out, as Daytona's toolbox does.
            git_run(vm, facts, &body, "branch", &repo(&["checkout", "-b", name])).await?;
            Ok(StatusCode::CREATED.into_response())
        }
        ("DELETE", "branches") => {
            let name = need("name")?;
            git_run(
                vm,
                facts,
                &body,
                "branch",
                &repo(&["update-ref", "-d", &format!("refs/heads/{name}")]),
            )
            .await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        ("POST", "checkout") => {
            let branch = need("branch")?;
            git_run(
                vm,
                facts,
                &body,
                "checkout",
                &repo(&["checkout", branch, "--"]),
            )
            .await
            .map_err(|e| {
                ApiError::new(
                    e.status,
                    format!(
                        "failed to checkout branch or commit '{branch}': {}",
                        e.message
                    ),
                )
            })?;
            Ok(done())
        }
        ("POST", "add") => {
            let files: Vec<&str> = body
                .get("files")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ApiError::new(
                        400,
                        "invalid body request: invalid request body: files is required",
                    )
                })?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            let mut args = vec!["add", "--"];
            args.extend(files);
            git_run(vm, facts, &body, "add", &repo(&args)).await?;
            Ok(done())
        }
        ("POST", "commit") => {
            let message = need("message")?;
            let author = need("author")?;
            let email = need("email")?;
            let name_cfg = format!("user.name={author}");
            let email_cfg = format!("user.email={email}");
            let mut args = vec!["-c", &name_cfg, "-c", &email_cfg, "commit", "-m", message];
            if body.get("allow_empty").and_then(Value::as_bool) == Some(true) {
                args.push("--allow-empty");
            }
            let script = format!(
                "{} >/dev/null && {}",
                repo(&args),
                repo(&["rev-parse", "HEAD"])
            );
            let out = git_run(vm, facts, &body, "commit", &script).await?;
            Ok(ok(json!({ "hash": out.trim() })))
        }
        ("GET", "history") => {
            let out = git_run(
                vm,
                facts,
                &body,
                "log",
                &repo(&["log", "--format=%H%x00%an%x00%ae%x00%aI%x00%B%x1e"]),
            )
            .await?;
            Ok(ok(Value::Array(parse_log(&out))))
        }
        ("POST", "pull") => {
            git_run(
                vm,
                facts,
                &body,
                "pull",
                &repo(&["pull", "--ff-only", "origin"]),
            )
            .await?;
            Ok(done())
        }
        ("POST", "push") => {
            let head = git_run(vm, facts, &body, "push", &repo(&["symbolic-ref", "HEAD"])).await?;
            let head = head.trim();
            let refspec = format!("{head}:{head}");
            git_run(
                vm,
                facts,
                &body,
                "push",
                &repo(&["push", "origin", &refspec]),
            )
            .await?;
            Ok(done())
        }
        _ => Err(ApiError::new(404, "no such toolbox route")),
    }
}

/// `GET /git/status`: the branch (`HEAD` when detached), each changed path
/// with its index and worktree states in Daytona's words, and how far the
/// branch is from its upstream.
async fn status(
    vm: &AgentVM,
    facts: &Facts,
    repo: &(dyn Fn(&[&str]) -> String + Sync),
) -> Result<Response, ApiError> {
    let body = Value::Null;
    let branch = git_run(
        vm,
        facts,
        &body,
        "status",
        &repo(&["rev-parse", "--abbrev-ref", "HEAD"]),
    )
    .await?
    .trim()
    .to_string();
    let porcelain = git_run(
        vm,
        facts,
        &body,
        "status",
        &repo(&["status", "--porcelain=v1", "-z", "--untracked-files=all"]),
    )
    .await?;
    // Best effort, as Daytona's: no upstream is unpublished, 0 and 0.
    let upstream = run(
        vm,
        facts,
        format!(
            "{} 2>/dev/null && {} 2>/dev/null",
            repo(&[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}"
            ]),
            repo(&["rev-list", "--left-right", "--count", "@{upstream}...HEAD"])
        ),
        FS_TIMEOUT,
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| r.stdout);
    let (published, behind, ahead) =
        match upstream.as_deref().map(|o| o.lines().collect::<Vec<_>>()) {
            Some(lines) if lines.len() >= 2 && !lines[0].trim().is_empty() => {
                let mut counts = lines[1]
                    .split_whitespace()
                    .map(|n| n.parse::<u64>().unwrap_or(0));
                (true, counts.next().unwrap_or(0), counts.next().unwrap_or(0))
            }
            _ => (false, 0, 0),
        };
    Ok(ok(json!({
        "currentBranch": branch,
        "fileStatus": parse_porcelain(&porcelain),
        "branchPublished": published,
        "ahead": ahead,
        "behind": behind,
    })))
}

/// `git status --porcelain=v1 -z` entries, as Daytona names their states.
fn parse_porcelain(out: &str) -> Vec<Value> {
    let state = |c: char| match c {
        ' ' => "Unmodified",
        '?' => "Untracked",
        'A' => "Added",
        'D' => "Deleted",
        'R' => "Renamed",
        'C' => "Copied",
        'U' => "Updated but unmerged",
        _ => "Modified",
    };
    let mut entries = out.split('\0').filter(|e| !e.is_empty());
    let mut files = Vec::new();
    while let Some(entry) = entries.next() {
        let mut chars = entry.chars();
        let (Some(index), Some(worktree)) = (chars.next(), chars.next()) else {
            continue;
        };
        let name = entry.get(3..).unwrap_or_default();
        // A rename or copy names where it came from next.
        let extra = if matches!(index, 'R' | 'C') {
            entries.next().unwrap_or_default()
        } else {
            ""
        };
        files.push(json!({
            "name": name,
            "extra": extra,
            "staging": state(index),
            "worktree": state(worktree),
        }));
    }
    files
}

/// `git log` with NUL between fields and RS after each commit.
fn parse_log(out: &str) -> Vec<Value> {
    out.split('\u{1e}')
        .filter_map(|record| {
            let record = record.strip_prefix('\n').unwrap_or(record);
            let mut fields = record.splitn(5, '\0');
            let hash = fields.next().filter(|h| !h.is_empty())?;
            let author = fields.next()?;
            let email = fields.next()?;
            let time = fields.next()?;
            let message = fields.next().unwrap_or_default();
            // UTC as Go writes it.
            let timestamp = time
                .strip_suffix("+00:00")
                .map_or_else(|| time.to_string(), |t| format!("{t}Z"));
            Some(json!({
                "hash": hash,
                "author": author,
                "email": email,
                "message": message,
                "timestamp": timestamp,
            }))
        })
        .collect()
}

/// Run a git `script` in the guest with `body`'s `username` and `password`,
/// if both are given, answered through `GIT_ASKPASS`; its stdout, or the
/// failure as Daytona's status for it with the output's tail, the password
/// hidden.
async fn git_run(
    vm: &AgentVM,
    facts: &Facts,
    body: &Value,
    op: &str,
    script: &str,
) -> Result<String, ApiError> {
    let user = body
        .get("username")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty());
    let pass = body
        .get("password")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty());
    let mut full = String::from("export GIT_TERMINAL_PROMPT=0\n");
    if let (Some(user), Some(pass)) = (user, pass) {
        full.push_str(&format!(
            "export GIT_USERNAME={} GIT_PASSWORD={}\n\
             askpass=$(mktemp) || exit 1\n\
             trap 'rm -f \"$askpass\"' EXIT\n\
             printf '%s\\n' '#!/bin/sh' 'case \"$1\" in Username*) printf %s \"$GIT_USERNAME\";; \
             *) printf %s \"$GIT_PASSWORD\";; esac' > \"$askpass\" && chmod 700 \"$askpass\" || exit 1\n\
             export GIT_ASKPASS=\"$askpass\"\n",
            dt::sh_quote(user),
            dt::sh_quote(pass)
        ));
    }
    full.push_str(script);
    full.push('\n');
    let ran = run(vm, facts, full, GIT_TIMEOUT).await?;
    if ran.exit_code == 0 && !ran.timed_out {
        return Ok(ran.stdout);
    }
    let mut output = format!("{}{}", ran.stdout, ran.stderr);
    if let Some(pass) = pass {
        output = output.replace(pass, "***");
    }
    let tail: String = {
        let chars: Vec<char> = output.chars().collect();
        chars[chars.len().saturating_sub(64 * 1024)..]
            .iter()
            .collect()
    };
    Err(ApiError::new(
        git_status_of(&tail),
        format!(
            "git {op} exited with status {}\n--- git output (tail) ---\n{}",
            ran.exit_code,
            tail.trim_end()
        ),
    ))
}

/// The HTTP status Daytona's toolbox gives a git failure with this output.
fn git_status_of(output: &str) -> u16 {
    let o = output.to_ascii_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|n| o.contains(n));
    if any(&[
        "authentication failed",
        "could not read username",
        "terminal prompts disabled",
    ]) {
        401
    } else if o.contains("returned error: 403")
        || (o.contains("remote: permission") && o.contains("denied"))
    {
        403
    } else if any(&[
        "repository not found",
        "returned error: 404",
        "does not appear to be a git repository",
        "not a git repository",
        "did not match any",
        "not currently on a branch",
        "unknown revision",
        "ambiguous argument 'head'",
        "invalid reference",
    ]) {
        404
    } else if any(&[
        "non-fast-forward",
        "fetch first",
        "updates were rejected",
        "stale info",
        "would be overwritten",
        "commit your changes or stash",
        "needs merge",
        "already exists",
    ]) {
        409
    } else {
        500
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grep_output_is_read_as_matches_even_with_colons_in_names() {
        let out = "/w/a:b.txt\u{0}3:hello: world\n/w/c.txt\u{0}10:say hello\n";
        let found = parse_grep(out);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["file"], "/w/a:b.txt");
        assert_eq!(found[0]["line"], 3);
        assert_eq!(found[0]["content"], "hello: world");
        assert_eq!(found[1]["line"], 10);
    }

    #[test]
    fn every_occurrence_is_replaced_and_nothing_else() {
        assert_eq!(
            replace_all(b"aXbXXc", b"X", b"yy", READ_LIMIT).unwrap(),
            b"ayybyyyyc"
        );
        assert_eq!(
            replace_all(b"old_value here", b"old_value", b"new_value", READ_LIMIT).unwrap(),
            b"new_value here"
        );
        assert_eq!(
            replace_all(b"none", b"zz", b"q", READ_LIMIT).unwrap(),
            b"none"
        );
    }

    #[test]
    fn chart_lines_are_collected_and_taken_out_of_the_output() {
        let out = format!(
            "before\n{ARTIFACT_MARKER}{{\"type\":\"chart\",\"value\":{{\"title\":\"t\"}}}}\n\
             {ARTIFACT_MARKER}not json\nafter\n"
        );
        let (result, charts) = take_artifacts(&out);
        assert_eq!(result, "before\nafter\n");
        assert_eq!(charts, vec![json!({ "title": "t" })]);
    }

    #[test]
    fn porcelain_states_are_named_as_daytona_names_them() {
        let out = "?? new.txt\u{0}M  staged.txt\u{0} M changed.txt\u{0}R  to.txt\u{0}from.txt\u{0}";
        let files = parse_porcelain(out);
        assert_eq!(files.len(), 4);
        assert_eq!(files[0]["staging"], "Untracked");
        assert_eq!(files[0]["worktree"], "Untracked");
        assert_eq!(files[1]["staging"], "Modified");
        assert_eq!(files[1]["worktree"], "Unmodified");
        assert_eq!(files[2]["staging"], "Unmodified");
        assert_eq!(files[2]["worktree"], "Modified");
        assert_eq!(files[3]["name"], "to.txt");
        assert_eq!(files[3]["extra"], "from.txt");
        assert_eq!(files[3]["staging"], "Renamed");
    }

    #[test]
    fn log_records_keep_their_messages_and_utc_reads_as_z() {
        let out = "abc\u{0}Ann\u{0}a@x\u{0}2025-01-02T15:04:05+00:00\u{0}first\n\u{1e}\n\
                   def\u{0}Bo\u{0}b@x\u{0}2025-01-01T10:00:00+01:00\u{0}second line\n\nbody\n\u{1e}\n";
        let log = parse_log(out);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0]["timestamp"], "2025-01-02T15:04:05Z");
        assert_eq!(log[0]["message"], "first\n");
        assert_eq!(log[1]["timestamp"], "2025-01-01T10:00:00+01:00");
        assert_eq!(log[1]["message"], "second line\n\nbody\n");
    }

    #[test]
    fn git_failures_map_to_daytonas_statuses() {
        assert_eq!(git_status_of("fatal: Authentication failed for 'x'"), 401);
        assert_eq!(git_status_of("remote: Repository not found."), 404);
        assert_eq!(
            git_status_of("error: pathspec 'nope' did not match any file(s)"),
            404
        );
        assert_eq!(git_status_of("! [rejected] (non-fast-forward)"), 409);
        assert_eq!(
            git_status_of("fatal: a branch named 'x' already exists"),
            409
        );
        assert_eq!(git_status_of("something else"), 500);
    }

    #[test]
    fn replace_all_enforces_output_cap() {
        let data = b"aaaa";
        assert_eq!(
            replace_all(data, b"a", b"bb", 8).unwrap(),
            b"bbbbbbbb".to_vec()
        );
        assert!(replace_all(data, b"a", b"bbb", 8).is_err());
    }
}
