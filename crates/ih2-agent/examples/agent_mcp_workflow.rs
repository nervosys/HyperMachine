//! Example: an AI agent driving a complete VM workload via MCP tools.
//!
//! This is the control loop IronHypervisor is built for. An agent is given a
//! capability-scoped session, discovers the typed tools available to it, and
//! then provisions, boots, runs a workload, snapshots, scales, restores, and
//! tears down a VM — entirely through structured tool calls. Every call is
//! recorded in a tamper-evident audit log.
//!
//! These are the exact tools an LLM drives through the OpenAI / Anthropic /
//! Gemini tool-use formats (see the `llm_tool_schemas` example for how the
//! same surface is exported to each provider).
//!
//! Run with:
//! ```bash
//! cargo run -p ih2-agent --example agent_mcp_workflow
//! ```

use ih2_agent::{AgentCapabilities, McpServer};
use serde_json::{json, Value};

/// Invoke an MCP tool, print the call, and assert it succeeded.
///
/// Written as a macro so it expands inline in the async `main` (keeping the
/// `.await` in scope) without needing to name internal session types.
/// A call that is *expected* to be refused, and prints the refusal.
///
/// `call!` asserts success, which is right for a tool that works. It is wrong
/// for one the project deliberately refuses: the panic hides the reason, which
/// is the only interesting thing about it.
macro_rules! try_call {
    ($server:expr, $session:expr, $tool:expr, $params:expr) => {{
        let response = $session.call_tool(&$server, $tool, $params).await;
        if response.success {
            println!(
                "  → {:<16} {}",
                $tool,
                response.result.clone().unwrap_or(Value::Null)
            );
        } else {
            println!(
                "  → {:<16} refused: {}",
                $tool,
                response.error.clone().unwrap_or_default()
            );
        }
        response
    }};
}

macro_rules! call {
    ($server:expr, $session:expr, $tool:expr, $params:expr) => {{
        let response = $session.call_tool(&$server, $tool, $params).await;
        assert!(
            response.success,
            "tool `{}` failed: {:?}",
            $tool, response.error
        );
        let result = response.result.unwrap_or(Value::Null);
        println!("  → {:<16} {}", $tool, result);
        result
    }};
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!(
        "🤖 IronHypervisor — agent-driven VM workload over MCP\n{}",
        "=".repeat(60)
    );

    // The MCP server hosts the tool registry and the audit log.
    let server = McpServer::new();

    // The agent is issued a *capability-scoped* session. `full()` permits guest
    // execution and networking in addition to VM management; a read-only monitor
    // agent would get `AgentCapabilities::read_only()` and never see write tools.
    let session = server
        .create_session("workload-agent", AgentCapabilities::full())
        .map_err(|e| format!("failed to create session: {e}"))?;

    // 1. Discovery — exactly the tool list an LLM receives up front.
    let tools = session.list_tools(&server);
    let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    names.sort_unstable();
    println!(
        "\n[discovery] {} tools available to this agent:",
        tools.len()
    );
    println!("  {}", names.join(", "));

    // 2. Provision a GPU-backed sandbox.
    println!("\n[provision]");
    let created = call!(
        server,
        session,
        "vm.create",
        json!({ "name": "ml-sandbox", "cpu_cores": 8, "memory_gb": 32, "gpu_enabled": true })
    );
    let vm_id = created["vm_id"]
        .as_str()
        .expect("vm.create returns a vm_id")
        .to_string();

    // 3. Boot it.
    println!("\n[boot]");
    call!(server, session, "vm.start", json!({ "vm_id": vm_id }));

    // 4. Run a workload in the guest, then poll it to completion — a full
    //    guest-agent round-trip. In a real deployment the guest agent is
    //    installed in the image and its channel delivers the result; here we
    //    mark the channel connected and deliver the result via the same API the
    //    transport uses (`deliver_guest_response`).
    println!("\n[run workload]");
    session.set_state(
        &format!("guest_agent:{vm_id}"),
        json!({ "connected": true }),
    );
    let submitted = call!(
        server,
        session,
        "guest.exec",
        json!({ "vm_id": vm_id, "command": "python", "args": ["train.py", "--epochs", "1"] })
    );
    let request_id = submitted["request_id"]
        .as_str()
        .expect("guest.exec returns a request_id")
        .to_string();

    // The guest agent finishes the command and returns its result.
    session.deliver_guest_response(
        &request_id,
        json!({ "exit_code": 0, "stdout": "epoch 1/1  loss=0.118\n", "stderr": "" }),
    );

    // The agent polls until the result is ready.
    call!(
        server,
        session,
        "guest.exec.status",
        json!({ "request_id": request_id })
    );

    // 5. Observe.
    println!("\n[observe]");
    call!(server, session, "vm.metrics", json!({ "vm_id": vm_id }));
    call!(server, session, "vm.status", json!({ "vm_id": vm_id }));

    // 6. Snapshot before a risky change -- and this is where the workflow
    //    stops being a demonstration and becomes a finding.
    //
    //    There is no snapshot host in this project. `snapshot.create` used to
    //    mint an identifier, record a name and a timestamp, and capture no
    //    memory, no disk and no device state; the id looked real enough to hand
    //    to `snapshot.restore`. So the agent plan below -- snapshot, try the
    //    risky thing, roll back if it fails -- was a no-op that reported
    //    success at every step, which is worse than not having it.
    //
    //    It refuses now, and the refusal is the thing worth showing.
    println!("\n[snapshot]");
    let snap = try_call!(
        server,
        session,
        "snapshot.create",
        json!({ "vm_id": vm_id, "snapshot_name": "pre-scale" })
    );
    let snapshot_id = snap
        .result
        .as_ref()
        .and_then(|r| r["snapshot_id"].as_str())
        .unwrap_or("no-snapshot-was-taken")
        .to_string();

    // 7. Scale up, then attempt the rollback. The resize is real; the
    //    rollback is refused for the reason above, so what this section
    //    actually demonstrates is that a change made here is *not* reversible
    //    on this build. An agent planning around that needs to know it.
    println!("\n[scale + rollback]");
    call!(
        server,
        session,
        "vm.resize",
        json!({ "vm_id": vm_id, "cpu_cores": 16, "memory_gb": 64 })
    );
    try_call!(
        server,
        session,
        "snapshot.restore",
        json!({ "snapshot_id": snapshot_id })
    );

    // 8. Tear down.
    println!("\n[teardown]");
    call!(server, session, "vm.stop", json!({ "vm_id": vm_id }));
    call!(server, session, "vm.delete", json!({ "vm_id": vm_id }));

    // 9. Audit trail — every action the agent took, in order.
    let audit = server.get_audit_log(100);
    println!("\n[audit] {} recorded actions:", audit.len());
    for entry in &audit {
        println!(
            "  {:<14} {:<16} ok={}",
            entry.agent_id, entry.tool, entry.success
        );
    }

    // Deliberately not a tick. The workflow ran end to end and two of its
    // steps were refused, which the audit above records as ok=false. A
    // closing line claiming it "snapshotted and rolled back" would
    // contradict the log printed immediately before it, which is the exact
    // failure this example now exists to show rather than commit.
    let refused = audit.iter().filter(|e| !e.success).count();
    println!(
        "\nworkload complete \u{2014} provisioned, ran, scaled and cleaned up; {refused} of {} steps refused, and nothing was rolled back because nothing was captured.",
        audit.len()
    );
    Ok(())
}
