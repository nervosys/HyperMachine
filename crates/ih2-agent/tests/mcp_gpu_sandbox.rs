//! `sandbox.gpu.*` over the MCP tool surface.
//!
//! Pins:
//! - fail-closed refusal when no `GpuSandboxHost` is installed
//! - HostExec capability gating (`AgentCapabilities::read_only()` refused)
//! - Windows WDDM / missing MPS refusal verbatim (`SandboxError::Unsupported`)
//! - mock GCPU CoW fork -> exec -> cubin -> diff -> enclave seal/unseal +
//!   IronCrypto ML-DSA-65 attestation verification & tamper refusal
//! - GCPU `1 non-MIG GPU context = 1 tenant` collision refusal vs MIG coexistence.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;

use base64::Engine as _;
use ih2_agent::gpu_sandbox_host::{GpuSandboxHost, LocalGpuSandboxHost};
use ih2_agent::mcp::{AgentCapabilities, AgentSession, McpServer};
use ih2_sandbox::{GcpuTransportConfig, GpuSandbox};
use serde_json::{json, Value};

fn session(server: &McpServer) -> Arc<AgentSession> {
    tenant_session(server, "tenant-a")
}

/// A session acts for its own agent, so a tenant is a session.
fn tenant_session(server: &McpServer, agent: &str) -> Arc<AgentSession> {
    server
        .create_session(agent, AgentCapabilities::full())
        .unwrap()
}

async fn call(
    server: &McpServer,
    session: &AgentSession,
    tool: &str,
    params: Value,
) -> Result<Value, String> {
    let response = session.call_tool(server, tool, params).await;
    if response.success {
        Ok(response.result.unwrap_or(Value::Null))
    } else {
        Err(response.error.unwrap_or_default())
    }
}

fn spawn_mock_gcpu<F>(handler: F) -> (SocketAddr, std::thread::JoinHandle<()>)
where
    F: Fn(&str, &str, Option<&str>, &str) -> (u16, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let handle = std::thread::spawn(move || {
        // Handle up to 16 sequential requests, enough for multi-step round-trips.
        for _ in 0..16 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let h = Arc::clone(&handler);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("GET");
            let path = parts.next().unwrap_or("/");

            let mut content_len = 0usize;
            let mut tenant: Option<String> = None;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line == "\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("x-tenant-id") {
                        tenant = Some(v.trim().to_string());
                    }
                }
            }
            let mut body_bytes = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body_bytes).unwrap();
            }
            let body = String::from_utf8_lossy(&body_bytes);
            let (status, resp_body) = h(method, path, tenant.as_deref(), &body);
            let reason = if status == 200 { "OK" } else { "ERROR" };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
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
    (addr, handle)
}

fn mock_linux_gcpu_host() -> (Arc<LocalGpuSandboxHost>, std::thread::JoinHandle<()>) {
    let (addr, handle) = spawn_mock_gcpu(|method, path, tenant, body| match (method, path) {
        ("GET", "/v1/sandbox/capabilities") => (
            200,
            json!({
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
                    "arch": "sm_90",
                    "cudaVersion": "12.8",
                    "vramTotalMib": 81920,
                    "sandboxVramFreeMib": 80000,
                    "mpsAvailable": true
                }
            })
            .to_string(),
        ),
        ("POST", "/v1/sandbox/fork") => {
            let parsed: Value = serde_json::from_str(body).unwrap_or_default();
            (
                200,
                json!({
                    "sandboxId": "sbx-gpu-cow-1",
                    "parentId": parsed["parentId"],
                    "cowOverlayBytes": 42,
                    "forkLatencyUs": 18,
                    "tenantId": tenant,
                    "device": {
                        "deviceId": "gpu-0",
                        "model": "NVIDIA H100 80GB HBM3",
                        "arch": "sm_90",
                        "mpsAvailable": true,
                        "trustDomainTenantId": tenant
                    }
                })
                .to_string(),
            )
        }
        ("POST", "/v1/sandbox/exec") => {
            let parsed: Value = serde_json::from_str(body).unwrap_or_default();
            (
                200,
                json!({
                    "sandboxId": parsed["sandboxId"].as_str().unwrap_or("sbx-gpu-cow-1"),
                    "exitCode": 0,
                    "stdout": format!("exec:{}", parsed["program"].as_str().unwrap_or("")),
                    "stderr": "",
                    "elapsedMs": 6,
                    "deadlineMs": parsed["deadlineMs"],
                    "device": {
                        "deviceId": "gpu-0",
                        "model": "NVIDIA H100 80GB HBM3",
                        "arch": "sm_90",
                        "mpsAvailable": true
                    }
                })
                .to_string(),
            )
        }
        ("POST", "/v1/sandbox/diff") => (
            200,
            json!({
                "sandboxId": "sbx-gpu-cow-1",
                "baseSandboxId": "base",
                "added": ["kernel_out.bin"],
                "modified": [],
                "deleted": [],
                "patch": "+verified\n",
                "diffLatencyMs": 3
            })
            .to_string(),
        ),
        ("POST", "/v1/cc/seal") => {
            let parsed: Value = serde_json::from_str(body).unwrap_or_default();
            (
                200,
                json!({
                    "keyId": "enclave-k-h100",
                    "nonce": "0102030405060708090a0b0c",
                    "ciphertextB64": parsed["plaintextB64"],
                    "tagB64": "dGFnLWhjbQ==",
                    "algorithm": "X25519+HKDF-SHA256+ChaCha20-Poly1305",
                    "hbmZeroHostPlaintext": true
                })
                .to_string(),
            )
        }
        ("POST", "/v1/cc/unseal") => {
            let parsed: Value = serde_json::from_str(body).unwrap_or_default();
            (
                200,
                json!({
                    "plaintextB64": parsed["ciphertextB64"],
                    "verified": true,
                    "hbmZeroHostPlaintext": true
                })
                .to_string(),
            )
        }
        _ => (404, r#"{"error":"not found"}"#.to_string()),
    });

    let transport = GcpuTransportConfig::LoopbackHttp {
        addr,
        bearer_token: Some("gcpu-mcp-tok".to_string()),
    };
    let sandbox = GpuSandbox::connect(transport).expect("connect mock GCPU worker");
    (
        Arc::new(LocalGpuSandboxHost::with_sandbox(Arc::new(sandbox))),
        handle,
    )
}

#[tokio::test]
async fn without_gpu_sandbox_host_tools_fail_closed() {
    let server = McpServer::new();
    let session = session(&server);

    let err = call(
        &server,
        &session,
        "sandbox.gpu.fork",
        json!({ "tenant_id": "tenant-a" }),
    )
    .await
    .expect_err("must refuse when no GPU sandbox host is installed");
    assert!(err.contains("no GPU sandbox host"), "got: {err}");
}

#[tokio::test]
async fn sandbox_gpu_tools_require_host_exec_capability() {
    let (host, _handle) = mock_linux_gcpu_host();
    let server = McpServer::new();
    server.set_gpu_sandbox_host(host);
    let read_only = server
        .create_session("readonly", AgentCapabilities::read_only())
        .unwrap();

    let err = call(
        &server,
        &read_only,
        "sandbox.gpu.fork",
        json!({ "tenant_id": "tenant-a" }),
    )
    .await
    .expect_err("read-only agent must be refused");
    assert!(!err.is_empty());
}

#[cfg(target_os = "windows")]
#[tokio::test]
async fn windows_local_gpu_host_refuses_with_sandbox_error_unsupported() {
    let server = McpServer::new();
    server.set_gpu_sandbox_host(Arc::new(LocalGpuSandboxHost::new()));
    let session = session(&server);

    let caps = call(&server, &session, "sandbox.gpu.capabilities", json!({}))
        .await
        .expect("capabilities query always succeeds");
    assert_eq!(caps["backend"], "gpu");
    assert_eq!(caps["os"], "windows");
    assert!(caps["enforced"].as_array().unwrap().is_empty());

    let err = call(
        &server,
        &session,
        "sandbox.gpu.fork",
        json!({ "tenant_id": "tenant-a" }),
    )
    .await
    .expect_err("Windows WDDM host must refuse local GCPU fork");
    assert!(err.contains("this host cannot enforce"), "got: {err}");

    let exec_err = call(
        &server,
        &session,
        "sandbox.gpu.exec",
        json!({ "tenant_id": "tenant-a", "program": "python3", "best_effort": true }),
    )
    .await
    .expect_err("Windows must refuse even with best_effort");
    assert!(
        exec_err.contains("this host cannot enforce"),
        "got: {exec_err}"
    );
}

#[tokio::test]
async fn mock_cow_fork_exec_diff_enclave_pqc_and_multi_tenant_refusal() {
    let (host, _handle) = mock_linux_gcpu_host();
    let server = McpServer::new();
    server.set_gpu_sandbox_host(Arc::clone(&host) as Arc<dyn GpuSandboxHost>);
    let session = tenant_session(&server, "tenant-alpha");
    let beta = tenant_session(&server, "tenant-beta");

    let caps = call(&server, &session, "sandbox.gpu.capabilities", json!({}))
        .await
        .expect("capabilities");
    assert_eq!(caps["pqcAttestationAlgorithm"], "ML-DSA-65");
    assert!(caps["mpsAvailable"].as_bool().unwrap());

    // 1. Tenant Alpha CoW fork succeeds.
    let forked = call(
        &server,
        &session,
        "sandbox.gpu.fork",
        json!({
            "tenant_id": "tenant-alpha",
            "vram_arena_bytes": 268435456,
            "encrypted_enclave": true
        }),
    )
    .await
    .expect("tenant-alpha fork");
    let sandbox_id = forked["sandboxId"].as_str().unwrap().to_string();
    assert_eq!(sandbox_id, "sbx-gpu-cow-1");

    // 2. Tenant Beta attempting to co-locate on the same non-MIG physical GPU MUST be refused.
    let collision = call(
        &server,
        &beta,
        "sandbox.gpu.fork",
        json!({
            "tenant_id": "tenant-beta",
            "device_id": "gpu-0"
        }),
    )
    .await
    .expect_err("1 non-MIG GPU context = 1 tenant must refuse tenant-beta");
    assert!(collision.contains("tenant-alpha"), "got: {collision}");
    assert!(collision.contains("tenant-beta"), "got: {collision}");

    // 3. Tenant Alpha executes inside the forked sandbox.
    let exec_res = call(
        &server,
        &session,
        "sandbox.gpu.exec",
        json!({
            "tenant_id": "tenant-alpha",
            "sandbox_id": sandbox_id,
            "program": "ptx-runner",
            "encrypted_enclave": true
        }),
    )
    .await
    .expect("exec");
    assert_eq!(exec_res["exitCode"], 0);
    assert_eq!(exec_res["stdout"], "exec:ptx-runner");

    // 4. CoW diff succeeds for owning tenant and refuses competing tenant.
    let diff = call(
        &server,
        &session,
        "sandbox.gpu.diff",
        json!({
            "tenant_id": "tenant-alpha",
            "sandbox_id": sandbox_id
        }),
    )
    .await
    .expect("diff");
    assert_eq!(diff["added"], json!(["kernel_out.bin"]));

    // 5. HBM --cc-explicit seal + IronCrypto ML-DSA-65 PQC attestation round-trip.
    let plain_b64 = base64::engine::general_purpose::STANDARD.encode(b"qwen-weight-slice");
    let sealed = call(
        &server,
        &session,
        "sandbox.gpu.enclave_seal",
        json!({
            "tenant_id": "tenant-alpha",
            "sandbox_id": sandbox_id,
            "plaintext_b64": plain_b64
        }),
    )
    .await
    .expect("enclave_seal");
    assert_eq!(sealed["pqcAttestation"]["algorithm"], "ML-DSA-65");

    let unsealed = call(
        &server,
        &session,
        "sandbox.gpu.enclave_unseal",
        json!({
            "tenant_id": "tenant-alpha",
            "sandbox_id": sandbox_id,
            "key_id": sealed["keyId"],
            "nonce": sealed["nonce"],
            "ciphertext_b64": sealed["ciphertextB64"],
            "tag_b64": sealed["tagB64"],
            "pqc_attestation": sealed["pqcAttestation"]
        }),
    )
    .await
    .expect("enclave_unseal");
    assert!(unsealed["verified"].as_bool().unwrap());
    assert!(unsealed["pqcVerified"].as_bool().unwrap());
    assert_eq!(unsealed["plaintextB64"], plain_b64);

    // 6. Tampered PQC digest/transcript MUST fail before reaching enclave_unseal.
    let mut tampered = sealed["pqcAttestation"].clone();
    tampered["digestHex"] = json!("0".repeat(64));
    let tampered_err = call(
        &server,
        &session,
        "sandbox.gpu.enclave_unseal",
        json!({
            "tenant_id": "tenant-alpha",
            "sandbox_id": sandbox_id,
            "key_id": sealed["keyId"],
            "nonce": sealed["nonce"],
            "ciphertext_b64": sealed["ciphertextB64"],
            "tag_b64": sealed["tagB64"],
            "pqc_attestation": tampered
        }),
    )
    .await
    .expect_err("tampered PQC attestation must be rejected");
    assert!(tampered_err.contains("mismatch"), "got: {tampered_err}");
}

#[tokio::test]
async fn a_session_cannot_name_another_tenant() {
    let (host, _handle) = mock_linux_gcpu_host();
    let server = McpServer::new();
    server.set_gpu_sandbox_host(host);
    let beta = tenant_session(&server, "tenant-beta");

    for (tool, params) in [
        ("sandbox.gpu.fork", json!({ "tenant_id": "tenant-alpha" })),
        (
            "sandbox.gpu.exec",
            json!({ "tenant_id": "tenant-alpha", "sandbox_id": "sbx-gpu-cow-1", "program": "x" }),
        ),
        (
            "sandbox.gpu.diff",
            json!({ "tenant_id": "tenant-alpha", "sandbox_id": "sbx-gpu-cow-1" }),
        ),
        (
            "sandbox.gpu.enclave_unseal",
            json!({ "tenant_id": "tenant-alpha", "key_id": "k", "nonce": "n", "ciphertext_b64": "" }),
        ),
        ("sandbox.gpu.fork", json!({ "tenant_id": 7 })),
    ] {
        let err = call(&server, &beta, tool, params)
            .await
            .expect_err("a session must not act for another tenant");
        assert!(err.contains("not this session's tenant"), "{tool}: {err}");
    }

    // Leaving it out binds the session's own tenant.
    let forked = call(&server, &beta, "sandbox.gpu.fork", json!({}))
        .await
        .expect("fork as the session's own tenant");
    assert!(forked["sandboxId"].is_string(), "got: {forked}");
}
