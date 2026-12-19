//! `hm sandbox exec`: the shipped binary, one JSON request in and one JSON
//! response out.
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

/// Run `hm sandbox exec` with `request` on its standard input.
fn exec(request: &str) -> (Option<i32>, Value, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hm"))
        .args(["sandbox", "exec"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start hm");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(request.as_bytes())
        .expect("write the request");
    let output = child.wait_with_output().expect("wait for hm");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let response = serde_json::from_str(stdout.trim()).unwrap_or(Value::Null);
    (
        output.status.code(),
        response,
        format!("{stdout}{}", String::from_utf8_lossy(&output.stderr)),
    )
}

/// A shell line, as this platform runs one, with the host's network so the
/// request asks for nothing a test machine may be unable to enforce.
fn shell(line: &str) -> Value {
    if cfg!(windows) {
        json!({
            "version": 1,
            "command": [r"C:\Windows\System32\cmd.exe", "/c", line],
            // The whole environment: without a PATH here, there is none.
            "env": { "SystemRoot": r"C:\Windows", "PATH": r"C:\Windows\System32" },
            "network": { "egress": "host" },
        })
    } else {
        json!({
            "version": 1,
            "command": ["/bin/sh", "-c", line],
            "env": { "PATH": "/usr/bin:/bin" },
            "network": { "egress": "host" },
        })
    }
}

#[test]
fn a_request_runs_and_the_response_carries_the_workloads_exit_and_output() {
    let line = if cfg!(windows) {
        "echo out& echo err 1>&2& exit 3"
    } else {
        "echo out; echo err >&2; exit 3"
    };
    let (code, response, raw) = exec(&shell(line).to_string());
    // The run happened, so `hm` itself succeeds; the workload's own exit is
    // in the response.
    assert_eq!(code, Some(0), "{raw}");
    assert_eq!(response["version"], 1, "{raw}");
    assert_eq!(response["exitCode"], 3, "{raw}");
    assert_eq!(
        response["stdout"].as_str().map(str::trim),
        Some("out"),
        "{raw}"
    );
    assert_eq!(
        response["stderr"].as_str().map(str::trim),
        Some("err"),
        "{raw}"
    );
    assert_eq!(response["killedBy"], Value::Null);
    assert_eq!(response["unenforced"], json!([]));
    assert_eq!(response["backend"], "process");
    assert!(response.get("error").is_none(), "{raw}");
    assert!(response.get("stdoutBase64").is_none(), "{raw}");
}

#[test]
fn standard_input_and_the_deadline_are_the_requests() {
    let mut request = shell(if cfg!(windows) { "findstr x" } else { "grep x" });
    request["stdin"] = json!("axb\nnone\n");
    let (code, response, raw) = exec(&request.to_string());
    assert_eq!(code, Some(0), "{raw}");
    assert_eq!(
        response["stdout"].as_str().map(str::trim),
        Some("axb"),
        "{raw}"
    );

    let mut request = shell(if cfg!(windows) {
        "for /l %i in () do @rem"
    } else {
        "sleep 30"
    });
    request["limits"] = json!({ "timeoutMs": 500 });
    let (code, response, raw) = exec(&request.to_string());
    assert_eq!(code, Some(0), "{raw}");
    assert_eq!(response["killedBy"], "wall-clock deadline", "{raw}");
}

#[test]
fn a_request_that_does_not_run_answers_with_why_and_exits_two() {
    for (request, kind, says) in [
        ("not json".to_string(), "invalid", "request:"),
        (
            json!({"version": 9, "command": ["x"]}).to_string(),
            "invalid",
            "version 9",
        ),
        (
            json!({"version": 1, "command": ["x"], "netwrok": {}}).to_string(),
            "invalid",
            "netwrok",
        ),
        (
            json!({"version": 1, "command": ["x"], "network": {"egress": "host"},
                   "filesystem": {"readOnly": ["relative/path"]}})
            .to_string(),
            "invalid",
            "granted path",
        ),
        (
            json!({"version": 1, "command": ["/no/such/program-anywhere"],
                   "network": {"egress": "host"}})
            .to_string(),
            "spawn",
            "program-anywhere",
        ),
    ] {
        let (code, response, raw) = exec(&request);
        assert_eq!(code, Some(2), "{request}: {raw}");
        assert_eq!(response["version"], 1, "{request}: {raw}");
        assert_eq!(response["error"]["kind"], kind, "{request}: {raw}");
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(says), "{request}: {message}");
        assert!(response.get("exitCode").is_none(), "{request}: {raw}");
    }
}

/// A request that asks for no network and does not say best effort is run
/// with none or refused, never run with the host's: whichever this machine
/// does, the response says so.
/// A request with allowed hosts gives its workload `hm`'s proxy and
/// nothing else. The workload finds the proxy from its environment, asks it
/// for a host that is not on the list, and is told no by the proxy itself;
/// and a port of the host's loopback that is not the proxy's is not there.
///
/// Where the host cannot keep a process to one port the request is refused,
/// which is checked instead: it must not run with the host's network.
#[cfg(unix)]
#[test]
fn allowed_hosts_are_a_proxy_that_refuses_the_rest() {
    let other = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let elsewhere = other.local_addr().expect("address").port();
    other.set_nonblocking(true).expect("nonblocking");
    let line = format!(
        "port=${{HTTPS_PROXY##*:}}; exec 3<>/dev/tcp/127.0.0.1/$port || exit 9; \
         printf 'CONNECT not-allowed.invalid:443 HTTP/1.1\\r\\n\\r\\n' >&3; head -n1 <&3; \
         if (echo > /dev/tcp/127.0.0.1/{elsewhere}) 2>/dev/null; then echo OPEN; else echo CLOSED; fi"
    );
    let request = json!({
        "version": 1,
        "command": ["/bin/bash", "-c", line],
        "env": { "PATH": "/usr/bin:/bin" },
        "limits": { "timeoutMs": 30000 },
        "network": { "allow": ["example.com"] },
    });
    let (code, response, raw) = exec(&request.to_string());
    let proxied = response["controls"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["control"] == "network through a proxy")
        .unwrap_or_else(|| panic!("the request did not ask for a proxied network: {raw}"));
    if proxied["enforced"] == true {
        assert_eq!(code, Some(0), "{raw}");
        let said = response["stdout"].as_str().unwrap_or_default();
        let mut lines = said.lines().map(str::trim);
        assert_eq!(lines.next(), Some("HTTP/1.1 403 Forbidden"), "{raw}");
        assert_eq!(lines.next(), Some("CLOSED"), "{raw}");
        assert!(other.accept().is_err(), "the workload reached another port");
    } else {
        eprintln!("NOT VERIFIED here: {}", proxied["reason"]);
        assert_eq!(code, Some(2), "{raw}");
        assert_eq!(response["error"]["kind"], "unsupported", "{raw}");
    }

    // A list on top of the host's network is a contradiction, and says so.
    let both = json!({
        "version": 1,
        "command": ["/bin/true"],
        "network": { "egress": "host", "allow": ["example.com"] },
    });
    let (code, response, raw) = exec(&both.to_string());
    assert_eq!(code, Some(2), "{raw}");
    assert_eq!(response["error"]["kind"], "invalid", "{raw}");
}

#[test]
fn no_network_is_enforced_or_refused_never_dropped_quietly() {
    let mut request = shell("echo ran");
    request["network"] = json!({ "egress": "deny" });
    let (code, response, raw) = exec(&request.to_string());
    match code {
        Some(0) => {
            assert_eq!(response["unenforced"], json!([]), "{raw}");
            let enforced = response["controls"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| c["control"] == "network isolation" && c["enforced"] == true);
            assert!(enforced, "{raw}");
        }
        Some(2) => {
            assert_eq!(response["error"]["kind"], "unsupported", "{raw}");
            let message = response["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains("network isolation"), "{message}");
        }
        other => panic!("exit {other:?}: {raw}"),
    }
}

fn exec_with_args(args: &[&str], stdin_payload: Option<&str>) -> (Option<i32>, Value, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hm"));
    cmd.args(["sandbox", "exec"]);
    cmd.args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("start hm");
    if let Some(payload) = stdin_payload {
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(payload.as_bytes())
            .expect("write stdin");
    }
    let output = child.wait_with_output().expect("wait for hm");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let response = serde_json::from_str(stdout.trim()).unwrap_or(Value::Null);
    (
        output.status.code(),
        response,
        format!("{stdout}{}", String::from_utf8_lossy(&output.stderr)),
    )
}

#[test]
fn process_backend_refuses_cubin_flag_as_invalid() {
    let (code, response, raw) = exec_with_args(&["--cubin", "kernel.cubin"], None);
    assert_eq!(code, Some(2), "{raw}");
    assert_eq!(response["error"]["kind"], "invalid", "{raw}");
}

#[cfg(target_os = "windows")]
#[test]
fn gpu_backend_refuses_locally_on_windows_with_unsupported_and_exit_two() {
    let tmp_cubin = std::env::temp_dir().join(format!("hm-cli-win-{}.cubin", std::process::id()));
    std::fs::write(&tmp_cubin, b"\x7fELFstub").unwrap();
    let cubin_str = tmp_cubin.to_string_lossy().into_owned();

    let (code, response, raw) = exec_with_args(
        &[
            "--backend",
            "gpu",
            "--cubin",
            &cubin_str,
            "--cubin-arch",
            "sm_80",
            "--timeout-ms",
            "1500",
        ],
        None,
    );
    let _ = std::fs::remove_file(&tmp_cubin);

    assert_eq!(code, Some(2), "{raw}");
    assert_eq!(response["backend"], "gpu", "{raw}");
    assert_eq!(response["os"], "windows", "{raw}");
    assert_eq!(response["error"]["kind"], "unsupported", "{raw}");
    assert_eq!(response["deadlineMs"], 1500, "{raw}");
    // Never claim Linux filesystem/process controls on GPU backend.
    for row in response["controls"].as_array().into_iter().flatten() {
        let name = row["control"].as_str().unwrap_or("");
        assert!(!name.contains("filesystem"), "{raw}");
        assert!(!name.contains("process"), "{raw}");
    }
}

#[test]
fn gpu_backend_execs_cubin_and_refuses_linux_controls_against_mock_gcpu() {
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        // 1) GET capabilities + 1) POST cubin + 1) GET capabilities for negative test
        for _ in 0..3 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("GET");
            let path = parts.next().unwrap_or("/");
            let mut content_len = 0usize;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h == "\r\n" || h == "\n" || h.is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body_bytes = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body_bytes).unwrap();
            }
            let body = String::from_utf8_lossy(&body_bytes);
            let resp_json = match (method, path) {
                ("GET", "/v1/sandbox/capabilities") => json!({
                    "os": "linux",
                    "arch": "x86_64",
                    "isWsl2": false,
                    "cudaDriverAvailable": true,
                    "cudaVersion": "12.8",
                    "mpsAvailable": true,
                    "ccExplicitAvailable": true,
                    "trustDomainIsolated": true,
                    "device": {
                        "deviceId": "gpu-0",
                        "model": "NVIDIA H100 80GB HBM3",
                        "arch": "sm_80",
                        "cudaVersion": "12.8",
                        "vramTotalMib": 81920,
                        "sandboxVramFreeMib": 81000,
                        "mpsAvailable": true
                    }
                })
                .to_string(),
                ("POST", "/v1/sandbox/cubin") => {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                    json!({
                        "sandboxId": "sbx-cubin-cli",
                        "exitCode": 0,
                        "stdout": format!(
                            "ok:{}:{}:{}",
                            parsed["arch"].as_str().unwrap_or(""),
                            parsed["entry"].as_str().unwrap_or(""),
                            parsed["tenantId"].as_str().unwrap_or("")
                        ),
                        "stderr": "",
                        "elapsedMs": 3,
                        "deadlineMs": parsed["deadlineMs"],
                        "device": {
                            "deviceId": "gpu-0",
                            "model": "NVIDIA H100 80GB HBM3",
                            "arch": "sm_80",
                            "mpsAvailable": true
                        }
                    })
                    .to_string()
                }
                _ => json!({"error": "unexpected"}).to_string(),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_json.len(),
                resp_json
            );
            let _ = stream.write_all(resp.as_bytes());
            // Close the way a server should: say we are done writing, then
            // wait for the client to hang up. Dropping a socket outright can
            // reset it on Windows, and a reset may discard the reply before
            // the client has read it.
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut sink = [0u8; 512];
            while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
        }
    });

    let endpoint = format!("http://{addr}");
    let tmp_cubin = std::env::temp_dir().join(format!("hm-cli-ok-{}.cubin", std::process::id()));
    std::fs::write(&tmp_cubin, b"\x7fELFcubin-sm80").unwrap();
    let cubin_str = tmp_cubin.to_string_lossy().into_owned();

    let (code, response, raw) = exec_with_args(
        &[
            "--backend",
            "gpu",
            "--gcpu-endpoint",
            &endpoint,
            "--gcpu-token",
            "tok",
            "--cubin",
            &cubin_str,
            "--cubin-arch",
            "sm_80",
            "--cubin-entry",
            "tile_matmul",
            "--cubin-grid",
            "8,1,1",
            "--cubin-block",
            "128,1,1",
            "--timeout-ms",
            "2000",
            "--tenant-id",
            "abinitio-conformance",
            "--enclave",
        ],
        None,
    );
    let _ = std::fs::remove_file(&tmp_cubin);

    assert_eq!(code, Some(0), "{raw}");
    assert_eq!(response["backend"], "gpu", "{raw}");
    assert_eq!(response["exitCode"], 0, "{raw}");
    assert_eq!(response["deadlineMs"], 2000, "{raw}");
    assert_eq!(response["device"]["arch"], "sm_80", "{raw}");
    assert_eq!(
        response["stdout"], "ok:sm_80:tile_matmul:abinitio-conformance",
        "{raw}"
    );
    assert_eq!(response["unenforced"], json!([]), "{raw}");

    // Asking for Linux process isolation on --backend gpu MUST fail closed with exit 2.
    let linux_controls_req = json!({
        "version": 1,
        "command": ["python3"],
        "isolateProcesses": true,
        "network": { "egress": "deny" }
    })
    .to_string();
    let (bad_code, bad_resp, bad_raw) = exec_with_args(
        &[
            "--backend",
            "gpu",
            "--gcpu-endpoint",
            &endpoint,
            "--gcpu-token",
            "tok",
        ],
        Some(&linux_controls_req),
    );
    assert_eq!(bad_code, Some(2), "{bad_raw}");
    assert_eq!(bad_resp["error"]["kind"], "unsupported", "{bad_raw}");

    server.join().unwrap();
}
