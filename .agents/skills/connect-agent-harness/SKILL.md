---
name: connect-agent-harness
description: Connect an RL harness or AI agent client to IronHypervisor via the unmodified Daytona 0.x/2.x Python SDK, E2B SDK, MCP stdio/HTTP servers (ih sandbox vm mcp / mcp-http), or the Agentic Ontology API. Use when wiring Harbor, Daytona, E2B, or MCP tools against an IronHypervisor node or control plane.
---

# Connect an Agent or RL Harness to IronHypervisor

Choose the protocol your harness already speaks — IronHypervisor serves unmodified Daytona 0.x/2.x, unmodified E2B, MCP `2025-11-25` (stdio and Streamable HTTP), and a machine-readable Agentic Ontology.

## 1. Daytona Python SDK (0.x & 2.x — Harbor & RL Harnesses)

Unmodified `daytona==0.190.0` (0.x) and Daytona 2.x clients talk directly to `ih2-control-plane` (recommended for multi-tenant isolation) or a standalone `ih2-sandboxd`.

### Environment Variables

```sh
# Daytona 0.x SDK (daytona < 1, Harbor, standard RL harnesses)
export DAYTONA_API_URL="https://<control-plane>/api"
export DAYTONA_API_KEY="$IH2_API_KEY"
export DAYTONA_TARGET="us"

# Daytona 2.x SDK
export DAYTONA_V2_API_URL="https://<control-plane>/api/v2"
export DAYTONA_API_KEY="$IH2_API_KEY"
```

### Auth & Required API Key Scopes (`ih2-control-plane`)

The SDK sends `Authorization: Bearer "$DAYTONA_API_KEY"`, which the control plane maps to `x-api-key` on Daytona routes. Grant scopes based on what the harness uses:

- `sandboxes` — sandbox lifecycle (`POST /api/sandbox`, `POST /api/v2/sandboxes`, `DELETE /api/sandbox/{id}`, `DELETE /api/v2/sandboxes/{id}`) and toolbox operations (`/api/toolbox/{id}/{*rest}`, `/api/v2/toolbox/{id}/{*rest}`).
- `templates` — declarative image builds, `GET /api/object-storage/push-access`, `POST /api/v2/contexts`, and `POST /api/v2/images`.
- `volumes` — `GET /api/volumes`, `POST /api/volumes`, `GET /api/volumes/{id}`, `DELETE /api/volumes/{id}`.

### Verified Smoke Check (Daytona 0.x Python SDK)

```python
from daytona import Daytona, DaytonaConfig

daytona = Daytona(DaytonaConfig())
sb = daytona.create()
try:
    res = sb.process.exec("uname -a && id")
    assert res.exit_code == 0
    print(res.result)
finally:
    daytona.delete(sb)
```

### Operational Notes (`docs/DAYTONA.md`)

- **Build contexts & multi-stage Dockerfiles:** Both 0.x (`contextHashes` + `GET /api/object-storage/push-access` + `PUT /api/object-storage/s3/{bucket}/{*key}`) and 2.x (`POST /api/v2/contexts` + `PUT /api/v2/contexts/{id}`) are team-scoped with SHA-256 verification and automatic cleanup. Multi-stage `FROM ... AS` and `COPY --from` work on nodes and through the control plane.
- **Build-only egress on `--backend process`:** Set `IH2_PROCESS_BUILD_EGRESS` on the node if declarative images install packages during build while runtime sandboxes remain network-isolated.
- **Lifecycle differences:** Maximum sandbox lifetime is 24 h; command output arrives whole upon exit; lifecycle setters (`autostop`/`autoarchive`/etc.) are accepted as no-ops; on `--backend process`, pause keeps files and shell session state (under `/tmp/.ih-daytona/sessions/`) but stops running processes.

## 2. E2B SDK (Python & JavaScript/TypeScript)

Unmodified E2B SDKs (verified with `e2b==2.51.0`) connect via Connect/gRPC and REST:

```sh
export E2B_API_URL="http://<control-plane>:5980"
export E2B_SANDBOX_URL="http://<control-plane>:5981"
# Behind wildcard TLS ingress ({port}-{sandboxID}.{domain}), set E2B_DOMAIN instead of E2B_SANDBOX_URL:
# export E2B_DOMAIN="sandbox.example.com"
export E2B_API_KEY="$IH2_API_KEY"
```

Key REST endpoints on `ih2-control-plane` and `ih2-sandboxd`:
- Lifecycle: `POST /sandboxes`, `POST /v2/sandboxes`, `GET /sandboxes`, `GET /sandboxes/{id}`, `DELETE /sandboxes/{id}`
- Execution & state: `POST /sandboxes/{id}/exec`, `POST /sandboxes/{id}/pause`, `POST /sandboxes/{id}/resume`, `POST /sandboxes/{id}/fork`, `POST /sandboxes/{id}/checkpoints`, `POST /sandboxes/{id}/snapshots`
- Network policy: `PUT /sandboxes/{id}/network`, `GET /sandboxes/{id}/network/decisions`

**Egress allowlist pitfall (`egress-rules-replace-and-default-dependent`):** On nodes configured with `--egress-default allow`, sending `allowOut` alone does not block other traffic. Always send `denyOut: ["0.0.0.0/0", "::/0"]` together with `allowOut` when configuring a strict allowlist.

## 3. Handling Shared FIFO Admission Queues (`--admission-wait`)

When `ih2-control-plane` runs with `--admission-wait SECS` against Redis, creates arriving while the pool is full wait in strict FIFO order across all replicas (for E2B, Daytona 0.x, and Daytona 2.x):

1. Set `--admission-wait` lower than the harness's per-request HTTP timeout (for example `--admission-wait 30` with a 60 s client timeout).
2. If the pool stays full past `--admission-wait`, the control plane replies `503` with `x-ih-queue-ticket: <uuid>`, `Retry-After: 1`, and JSON `{"queueTicket": "<uuid>", ...}`.
3. On retry, send `x-ih-queue-ticket: <uuid>` back to any control-plane replica to keep your original FIFO rank instead of going to the back of the line.
4. Do **not** retry definitive client rejections: `400` (invalid CPU/name), `404` (unknown template), or `422` (requested CPU exceeds every live offering node's budget).

## 4. MCP Servers (`ih` Binary, Protocol `2025-11-25`)

### Stdio MCP (Claude Desktop, Claude Code, Cursor, local IDE agents)

```sh
IH2_API_KEY="$IH2_API_KEY" \
ih sandbox vm \
  --endpoint http://127.0.0.1:5980 \
  --request-timeout 120 \
  mcp \
  --envd-endpoint http://127.0.0.1:5981 \
  --envd-domain localhost
```

- Exposes 12 sandbox lifecycle/exec/checkpoint tools (`sandbox_create`, `sandbox_list`, `sandbox_inspect`, `sandbox_exec`, `sandbox_pause`, `sandbox_resume`, `sandbox_fork`, `sandbox_delete`, `checkpoint_save`, `checkpoint_list`, `checkpoint_restore`, `checkpoint_delete`), plus `file_upload` and `file_download` (up to 256 KiB base64) when `--envd-endpoint` is set.
- Automatically scrubs `envdAccessToken` and `accessToken` from tool responses.

### Authenticated Streamable HTTP MCP (Remote / Multi-Process Agents)

```sh
IH2_API_KEY="$IH2_API_KEY" \
IH_MCP_TOKEN="$IH_MCP_TOKEN" \
ih sandbox vm \
  --endpoint https://control.example.com \
  --api-ca-cert /srv/ironhypervisor/ca.pem \
  mcp-http \
  --listen 127.0.0.1:3985 \
  --envd-endpoint https://proxy.example.com \
  --envd-domain sandbox.example.com \
  --envd-ca-cert /srv/ironhypervisor/ca.pem
```

- Serves `POST /mcp` and `DELETE /mcp` on loopback only (place behind a TLS reverse proxy for remote access).
- Requires `IH_MCP_TOKEN` (32–4096 visible ASCII bytes) via `Authorization: Bearer "$IH_MCP_TOKEN"`, `Accept: application/json, text/event-stream`, and `mcp-session-id` after `initialize`.
- Guardrail (`mcp-http-single-shared-credential`): all callers sharing one `mcp-http` process share its single backend `IH2_API_KEY`; run one process per tenant for strict isolation.

## 5. Agentic Ontology & Tool Schema Discovery

For agents that inspect capabilities dynamically rather than hard-coding routes:

- `GET /agentic/ontology` — JSON-LD description of all capabilities, resources, operations, state machines, events, and 52 security guardrails.
- `GET /agentic/tools/openai`, `GET /agentic/tools/anthropic`, `GET /agentic/tools/gemini` — provider-formatted tool definitions.
- `GET /agentic/affordances/{resource_type}/{state}` — valid next actions for a resource state.
- `POST /agentic/plans/validate` and `POST /agentic/plans/execute` — plan validation and execution.
- Offline repository manifests: `docs/ontology-operations.json` and `.well-known/ironstack.json`.

For direct Machines API clients in Python/TypeScript/Node, install the in-repo packages (`sdk/python`, `sdk/typescript`, `sdk/node`).

## 6. Quick Troubleshooting Checklist

- **`401` / `403` on Daytona creates:** Check that `DAYTONA_API_KEY` has both `sandboxes` and (when building images or uploading contexts) `templates` scope on `ih2-control-plane`.
- **`422` immediately on create:** Requested `cpu` / `cpuCount` exceeds every live node's `allocatable_cores` (`IH2_NODE_CPU_BUDGET` on process/Slurm pilots).
- **`503` without `x-ih-queue-ticket`:** Either `--admission-wait` is off or `--admission-queue-max` (default `1024`) was reached; inspect `GET /metrics` (`ih2_control_admission_tickets`, `ih2_cluster_nodes`).
- **Standalone node auth mismatch:** Remember a standalone `ih2-sandboxd` checks `--cluster-token` (`x-ih2-cluster-token`) rather than `ih2-control-plane` API keys; point multi-tenant clients at `ih2-control-plane`.
