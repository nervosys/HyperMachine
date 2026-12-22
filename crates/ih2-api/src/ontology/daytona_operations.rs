//! Daytona's API, as a node (`ih2-sandboxd`: `daytona.rs`, over
//! `ih2_cluster::daytona`) serves it: the main API of the 0.x protocol
//! under `/api` and of the 2.x protocol under `/api/v2`, and each
//! sandbox's toolbox under both. The official `daytona` SDKs work against
//! it unmodified. Modelled as data: `ih2-api` depends on neither crate.
//!
//! The main API lists, makes and ends every tenant's sandboxes on the node,
//! so it is for a node used alone, behind its cluster token; a request the
//! control plane makes for a team is refused there. The toolbox serves a
//! team's request only for that team's sandbox.

use super::network_operations::control_plane_gate;
use super::spec::{capability, fail, ok, path_param, plain, query_param, Spec};
use super::{
    Capability, Guardrail, GuardrailSeverity, IronHypervisorOntology, Operation, OperationResponse,
};
use serde_json::{json, Value};

/// A sandbox as 0.x describes one.
fn sandbox_v0_schema() -> Value {
    json!({ "type": "object", "properties": {
        "id": { "type": "string", "description": "the IronHypervisor sandbox ID" },
        "name": { "type": "string", "description": "the name given at create, or the ID" },
        "organizationId": { "type": "string", "description": "the sandbox's team, or `ironhypervisor`" },
        "snapshot": { "type": "string", "description": "the template it was made from" },
        "state": { "type": "string", "enum": ["pending_build", "building_snapshot", "build_failed", "started", "stopped", "destroyed"] },
        "cpu": { "type": "integer" },
        "memory": { "type": "integer", "description": "GiB, rounded up" },
        "labels": { "type": "object", "description": "the sandbox's metadata, without IronHypervisor's own `daytona.*` keys" },
        "env": { "type": "object" },
        "toolboxProxyUrl": { "type": "string", "description": "`<scheme>://<host>/api/toolbox`, from the request's Host (or X-Forwarded-Host/-Proto)" },
        "createdAt": { "type": "string" },
        "autoStopInterval": { "type": "integer", "description": "minutes; 0 when the sandbox never idles out" } } })
}

/// A sandbox as 2.x describes one.
fn sandbox_v2_schema() -> Value {
    json!({ "type": "object", "properties": {
        "id": { "type": "string" },
        "name": { "type": "string" },
        "status": { "type": "string", "enum": ["running", "stopped"] },
        "image_ref": { "type": "string", "description": "the template or image it was made from" },
        "labels": { "type": "object" },
        "toolbox_url": { "type": "string" },
        "created_at": { "type": "string" } } })
}

fn v0_error(status: u16, description: &str) -> OperationResponse {
    fail(
        status,
        &format!("{description} (0.x envelope: `{{statusCode, message, error}}`)"),
    )
}

fn v2_error(status: u16, description: &str) -> OperationResponse {
    fail(
        status,
        &format!("{description} (2.x envelope: `{{code, message, source: \"ironhypervisor\"}}`)"),
    )
}

fn sandbox_id() -> super::Parameter {
    path_param(
        "id",
        "The sandbox's ID, from a create or a list",
        json!({ "type": "string" }),
    )
}

fn labels_query() -> super::Parameter {
    query_param(
        "labels",
        "A JSON object of labels a sandbox must all carry, e.g. `{\"team\":\"a\"}`",
        json!({ "type": "string" }),
    )
}

/// Who may use the main API for a given control-plane scope (`sandboxes`,
/// `templates`, or `volumes`), on a node or on the control plane.
fn main_api_scoped(node: bool, scope: &str, resource: &str) -> String {
    if node {
        "Main API of a node used alone: it acts on every tenant's resources on the node, \
         behind only the node's cluster token (a node started with no token answers \
         everyone). A request carrying the control plane's team header is refused (403): in \
         a cluster, use the control plane."
            .to_string()
    } else {
        format!(
            "Needs an API key with the `{scope}` scope, as `x-api-key` or as \
             `Authorization: Bearer <key>` (which the SDKs send); a signed-in member's session \
             bearer works too. A caller sees and reaches only its team's {resource} (or, for a \
             key with a principal and no team, its own); another's reads as 404."
        )
    }
}

/// Who may use the main API, on a node or on the control plane.
fn main_api(node: bool) -> String {
    main_api_scoped(node, "sandboxes", "sandboxes")
}

/// Where a create's sandbox comes from.
fn create_sources(node: bool) -> &'static str {
    if node {
        "The source is a template this node has (by name, as a 0.x `snapshot` or a 2.x \
         `image`), else a registry image (built into a template `daytona-<hash>` once, which \
         needs --backend process or --guest-kit and takes minutes the first time; concurrent \
         creates of one image wait on one build), else a Dockerfile: of a single `FROM`, that \
         image (or template); of more than `FROM`, read as `ih build` reads one and built \
         into a template `daytona-<hash>` once (ENV, WORKDIR, USER, RUN, local COPY/ADD with \
         uploaded build contexts, and multi-stage FROM ... AS / COPY --from with temporary \
         stage cleanup). A Dockerfile that does not parse, references an unknown stage, or \
         uses local COPY/ADD without an uploaded context is 400; a missing/expired build \
         context is 404. A create carries the sandbox for 24 hours \
         at most (Daytona has no lifetime; IronHypervisor caps every sandbox at its \
         86400-second maximum) and pauses it, not ends it, when idle."
    } else {
        "The source is a template a live node offers to the caller (by name, as a 0.x \
         `snapshot` or a 2.x `image`; a team's own template of that name first), else a \
         registry image, built into the caller's template `daytona-<hash>` on every node \
         that can build images before the sandbox is placed: the create waits up to 30 \
         minutes for it, and needs the `templates` scope as well (403 without it), else a \
         Dockerfile: of a single `FROM`, that image; of more than `FROM`, read as `ih build` \
         reads one and built as the caller's template `daytona-<hash>` on one node, including \
         team-scoped uploaded build contexts and multi-stage FROM ... AS / COPY --from stages \
         with temporary stage cleanup (the same scope, and the same wait). A Dockerfile that \
         does not parse, references an unknown stage, or uses local COPY/ADD without an \
         uploaded context is 400; a missing, expired, or another team's context is 404. The \
         sandbox is placed as an E2B create is (the least loaded node with the template), \
         owned by the caller's team. It lives 24 hours at most (IronHypervisor's maximum) and \
         pauses, not ends, when idle."
    }
}

/// How the toolbox runs commands, and who reaches it.
fn toolbox_note(node: bool) -> String {
    let common = "Each command runs through the guest agent as one shell script (bash where \
         the guest has it, else sh), as root, with the sandbox's create-time variables. A \
         session keeps its shell state (exports, the working directory, under bash its \
         functions) in the guest under /tmp/.ih-daytona/sessions/, so it survives a pause and \
         a resume elsewhere; it is not one long-lived shell, so a background job a command \
         leaves running is not the next command's job, and a guest program can read or change \
         the saved state. Records of commands (their output, exit codes) and of sessions are \
         kept by the sandbox's node in memory: the newest 20000 across sandboxes, gone when \
         the sandbox ends or the node's daemon restarts. A command's output is whole, not \
         streamed: logs arrive once it ends. A stopped sandbox is 409: start it first.";
    if node {
        format!(
            "{common} A request carrying the control plane's team header reaches only that \
             team's sandbox; another's reads as 404."
        )
    } else {
        format!(
            "{common} Relayed to the sandbox's node once the caller is known to see the \
             sandbox (another's reads as 404); the 0.x log WebSocket is answered by the \
             control plane, which asks the node every 500 ms until the command ends."
        )
    }
}

impl IronHypervisorOntology {
    /// The node's Daytona routes.
    pub(super) fn build_daytona_node_operations() -> Vec<Operation> {
        Self::daytona_specs(true)
            .into_iter()
            .map(|s| s.build(true))
            .collect()
    }

    /// The control plane's Daytona routes.
    pub(super) fn build_daytona_control_plane_operations() -> Vec<Operation> {
        Self::daytona_specs(false)
            .into_iter()
            .map(|s| s.build(false))
            .collect()
    }

    /// Both components' Daytona routes: the same paths, described for each.
    #[allow(clippy::too_many_lines)]
    fn daytona_specs(node: bool) -> Vec<Spec> {
        let gate = || Self::sandbox_access_responses(node, false);
        let template_gate = || {
            if node {
                Self::sandbox_access_responses(true, false)
            } else {
                control_plane_gate("templates", false)
            }
        };
        let volume_gate = || {
            if node {
                Self::sandbox_access_responses(true, false)
            } else {
                control_plane_gate("volumes", false)
            }
        };
        let only_node = |r: Vec<OperationResponse>| if node { r } else { vec![] };
        let only_control = |r: Vec<OperationResponse>| if node { vec![] } else { r };
        let refused_team_v0 = || {
            only_node(vec![v0_error(
                403,
                "the request carries the control plane's team header",
            )])
        };
        let refused_team_v2 = || {
            only_node(vec![v2_error(
                403,
                "the request carries the control plane's team header",
            )])
        };
        let builds_v0 = || {
            only_control(vec![
                v0_error(
                    403,
                    "the image must be built and the caller lacks the `templates` scope",
                ),
                v0_error(502, "no node would build the image (none has --guest-kit)"),
                v0_error(504, "the image took longer than 30 minutes to build"),
            ])
        };
        let builds_v2 = || {
            only_control(vec![
                v2_error(
                    403,
                    "the image must be built and the caller lacks the `templates` scope",
                ),
                v2_error(502, "no node would build the image (none has --guest-kit)"),
                v2_error(504, "the image took longer than 30 minutes to build"),
            ])
        };
        let main = main_api(node);
        let main_templates = main_api_scoped(node, "templates", "build contexts and images");
        let main_volumes = main_api_scoped(node, "volumes", "volumes");
        let sources = create_sources(node);
        let tools = toolbox_note(node);
        let on = if node {
            "on this node"
        } else {
            "visible to the caller"
        };
        vec![
            // ------------------------------------------------ 0.x main API
            Spec::new(
                "daytona_create_sandbox",
                "Create A Sandbox (Daytona 0.x)",
                "POST",
                "/api/sandbox",
            )
            .about(format!(
                "Make a sandbox from a Daytona 0.x CreateSandbox body: `snapshot` or \
                 `buildInfo` (`dockerfileContent` plus optional `contextHashes` uploaded via \
                 `push-access`; defaults to snapshot `base` if omitted). \
                 Options include `cpu`, `memory` (GiB), `env`, `labels` \
                 (kept as the sandbox's metadata), `autoStopInterval` (minutes idle before \
                 a pause; 15 by default, 0 for never). `gpu` and `volumes` are 400. When \
                 `X-Daytona-SDK-Version` is sent with a Dockerfile on a standalone node, the \
                 create answers immediately with state `pending_build` and streams build logs \
                 under `build-logs-url` / `build-logs`. {sources} {main} Not \
                 idempotent: each call makes a sandbox."
            ))
            .takes(
                json!({ "type": "object", "properties": {
                    "snapshot": { "type": "string" },
                    "buildInfo": { "type": "object", "properties": {
                        "dockerfileContent": { "type": "string" },
                        "contextHashes": { "type": "array", "items": { "type": "string" } } } },
                    "cpu": { "type": "integer" }, "memory": { "type": "integer", "description": "GiB" },
                    "env": { "type": "object" }, "labels": { "type": "object" },
                    "autoStopInterval": { "type": "integer", "description": "minutes" } } }),
                true,
            )
            .answers(ok(200, "The sandbox, started or pending_build.", Some(sandbox_v0_schema())))
            .answers(v0_error(
                400,
                "a refused field, invalid Dockerfile or missing context for COPY/ADD, or a failed image build",
            ))
            .answers(v0_error(
                404,
                "an uploaded build context hash that is missing, expired, or belongs to another team",
            ))
            .answers_all(builds_v0())
            .answers_all(refused_team_v0())
            .answers_all(gate()),
            Spec::new(
                "daytona_list_sandboxes",
                "List Sandboxes (Daytona 0.x)",
                "GET",
                "/api/sandbox",
            )
            .about(format!(
                "Running and stopped sandboxes {on} matching every supplied label. Returns \
                 an array by default. With `limit`, a nonempty `cursor` or X-Daytona-SDK-Version \
                 0.180.0 or later, returns a page in id order. Pass nextCursor as cursor \
                 until nextCursor is null. \
                 {main} Read-only."
            ))
            .with(labels_query())
            .with(query_param("cursor", "Return ids after this id", json!({"type": "string"})))
            .with(query_param("limit", "Page size, capped at 1000", json!({
                "type": "integer", "minimum": 1, "default": 100
            })))
            .answers(ok(
                200,
                "The sandboxes or a cursor page.",
                Some(json!({"oneOf": [
                    {"type": "array", "items": sandbox_v0_schema()},
                    {"type": "object", "required": ["items", "nextCursor"], "properties": {
                        "items": {"type": "array", "items": sandbox_v0_schema()},
                        "nextCursor": {"type": ["string", "null"]}
                    }}
                ]})),
            ))
            .answers(v0_error(400, "invalid labels or non-positive or malformed limit"))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_list_sandboxes_paginated",
                "List Sandboxes In Pages (Daytona 0.x)",
                "GET",
                "/api/sandbox/paginated",
            )
            .about(format!(
                "As `daytona_list_sandboxes`, in the paginated envelope `{{items, total, \
                 page, totalPages}}`: always one page. {main} Read-only."
            ))
            .with(labels_query())
            .answers(ok(
                200,
                "One page of every sandbox.",
                Some(json!({ "type": "object", "properties": {
                    "items": { "type": "array", "items": sandbox_v0_schema() },
                    "total": { "type": "integer" }, "page": { "type": "integer" },
                    "totalPages": { "type": "integer" } } })),
            ))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_get_sandbox",
                "Get A Sandbox (Daytona 0.x)",
                "GET",
                "/api/sandbox/{id}",
            )
            .about(format!(
                "One sandbox, running or stopped. {main} Read-only."
            ))
            .with(sandbox_id())
            .answers(ok(200, "The sandbox.", Some(sandbox_v0_schema())))
            .answers(v0_error(404, &format!("no such sandbox {on}")))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_delete_sandbox",
                "Delete A Sandbox (Daytona 0.x)",
                "DELETE",
                "/api/sandbox/{id}",
            )
            .about(format!(
                "End a sandbox, running or stopped, and forget its command and session \
                 records. Irreversible: its guest's state is gone. Answers the sandbox as \
                 it was, with state `destroyed`. {main}"
            ))
            .with(sandbox_id())
            .answers(ok(200, "The sandbox, destroyed.", Some(sandbox_v0_schema())))
            .answers(v0_error(404, &format!("no such sandbox {on}")))
            .answers_all(refused_team_v0())
            .answers_all(gate()),
            Spec::new(
                "daytona_sandbox_action",
                "Stop, Start, Label Or Locate A Sandbox's Toolbox (Daytona 0.x)",
                "ANY",
                "/api/sandbox/{id}/{action}",
            )
            .about(format!(
                "`POST stop` pauses the sandbox (its memory and disk kept, its processes \
                 frozen; in a store when the node has one), `POST start` resumes it; either \
                 on a sandbox already so is a no-op. `GET toolbox-proxy-url` answers \
                 `{{url}}`, the toolbox's base. {}`PUT labels` (`{{labels}}`, an object of \
                 strings) replaces every label the sandbox has and answers `{{labels}}`; \
                 keys under `daytona.` are the server's and refused. Any other action or \
                 method is 501. {main}",
                if node {
                    "`GET build-logs-url` and `GET build-logs` return and stream live build \
                     output for an async Dockerfile build on this node. "
                } else {
                    ""
                }
            ))
            .with(sandbox_id())
            .with(path_param(
                "action",
                if node {
                    "`stop`, `start`, `labels`, `toolbox-proxy-url`, `build-logs-url` or `build-logs`"
                } else {
                    "`stop`, `start`, `labels`, or `toolbox-proxy-url`"
                },
                if node {
                    json!({ "type": "string",
                            "enum": ["stop", "start", "labels", "toolbox-proxy-url", "build-logs-url", "build-logs"] })
                } else {
                    json!({ "type": "string",
                            "enum": ["stop", "start", "labels", "toolbox-proxy-url"] })
                },
            ))
            .answers(ok(
                200,
                "The sandbox after the action, `{url}`, or `{labels}`.",
                Some(sandbox_v0_schema()),
            ))
            .answers(v0_error(
                400,
                "labels that are not an object of strings, or name a `daytona.` key",
            ))
            .answers(v0_error(404, &format!("no such sandbox {on}")))
            .answers(v0_error(
                409,
                "the pause or resume could not be made (the node's own reason)",
            ))
            .answers(v0_error(501, "an action IronHypervisor does not support"))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_sandbox_setting",
                "Set A Sandbox's Lifecycle (Daytona 0.x, Not Applied)",
                "ANY",
                "/api/sandbox/{id}/{action}/{arg}",
            )
            .about(format!(
                "`POST autostop|autoarchive|autodelete|autopause|ttl/<value>` is ACCEPTED \
                 AND NOT APPLIED, as in open-daytona: the lifecycle is fixed at create. It \
                 answers the sandbox unchanged. Do not rely on it to stop or end a \
                 sandbox; delete it. Anything else is 501. {main}"
            ))
            .with(sandbox_id())
            .with(path_param(
                "action",
                "the setting",
                json!({ "type": "string" }),
            ))
            .with(path_param(
                "arg",
                "its value, ignored",
                json!({ "type": "string" }),
            ))
            .answers(ok(200, "The sandbox, unchanged.", Some(sandbox_v0_schema())))
            .answers(v0_error(404, &format!("no such sandbox {on}")))
            .answers(v0_error(501, "a setting IronHypervisor does not know"))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_push_access",
                "Issue Object Storage Push Credentials For Build Contexts (Daytona 0.x)",
                "GET",
                "/api/object-storage/push-access",
            )
            .about(format!(
                "Issue short-lived S3-compatible push credentials (`storageUrl`, `accessKey`, \
                 `secret`, `sessionToken`, `bucket`, `organizationId`) scoped to the caller's \
                 team for uploading 0.x build context tarballs to \
                 `/api/object-storage/s3/{{bucket}}/{{org}}/{{hash}}/context.tar`. \
                 {main_templates}"
            ))
            .answers(ok(
                200,
                "Temporary push-access credentials.",
                Some(json!({ "type": "object", "properties": {
                    "storageUrl": { "type": "string" },
                    "accessKey": { "type": "string" },
                    "secret": { "type": "string" },
                    "sessionToken": { "type": "string" },
                    "bucket": { "type": "string" },
                    "organizationId": { "type": "string" } } })),
            ))
            .answers_all(refused_team_v0())
            .answers_all(template_gate())
            .repeatable(),
            Spec::new(
                "daytona_push_access_post",
                "Issue Object Storage Push Credentials For Build Contexts (Daytona 0.x POST)",
                "POST",
                "/api/object-storage/push-access",
            )
            .about(format!(
                "POST alias for `daytona_push_access` returning the same short-lived \
                 team-scoped S3 push credentials for uploading 0.x build contexts. \
                 {main_templates}"
            ))
            .answers(ok(
                200,
                "Temporary push-access credentials.",
                Some(json!({ "type": "object", "properties": {
                    "storageUrl": { "type": "string" },
                    "accessKey": { "type": "string" },
                    "secret": { "type": "string" },
                    "sessionToken": { "type": "string" },
                    "bucket": { "type": "string" },
                    "organizationId": { "type": "string" } } })),
            ))
            .answers_all(refused_team_v0())
            .answers_all(template_gate())
            .repeatable(),
            Spec::new(
                "daytona_s3_context_head",
                "Check Whether A Build Context Archive Exists (Daytona 0.x S3)",
                "HEAD",
                "/api/object-storage/s3/{bucket}/{*key}",
            )
            .about(
                "S3-compatible `HEAD` check for an uploaded 0.x build context at \
                 `{org}/{hash}/context.tar`. Authenticated outside the API key check by the \
                 short-lived `x-amz-security-token` returned by `daytona_push_access` and \
                 bound to the caller's team and organizationId.",
            )
            .with(path_param(
                "bucket",
                "The bucket returned by push-access (`daytona-volume-builds`)",
                json!({ "type": "string" }),
            ))
            .with(path_param(
                "key",
                "`{organizationId}/{contextHash}/context.tar`",
                json!({ "type": "string" }),
            ))
            .answers(plain(200, "Context is already uploaded, with ETag header."))
            .answers(v0_error(400, "invalid key"))
            .answers(v0_error(403, "missing, expired, or org-mismatched session token"))
            .answers(v0_error(404, "unknown bucket, or context not yet uploaded"))
            .repeatable(),
            Spec::new(
                "daytona_s3_context_put",
                "Upload A Build Context Archive (Daytona 0.x S3)",
                "PUT",
                "/api/object-storage/s3/{bucket}/{*key}",
            )
            .about(
                "S3-compatible `PUT` upload for a 0.x build context archive at \
                 `{org}/{hash}/context.tar`. Authenticated outside the API key check by the \
                 short-lived `x-amz-security-token` returned by `daytona_push_access` and \
                 bound to the caller's team and organizationId. Validates tar/tar.gz archives \
                 (64 MiB compressed, 256 MiB unpacked, 100k entries), rejects path/link escapes \
                 and special files (400), and verifies `x-amz-content-sha256` / \
                 `x-content-sha256` digests (422 on mismatch).",
            )
            .with(path_param(
                "bucket",
                "The bucket returned by push-access (`daytona-volume-builds`)",
                json!({ "type": "string" }),
            ))
            .with(path_param(
                "key",
                "`{organizationId}/{contextHash}/context.tar`",
                json!({ "type": "string" }),
            ))
            .answers(plain(200, "Uploaded, with ETag header."))
            .answers(v0_error(400, "invalid key or malformed/escaping tar archive"))
            .answers(v0_error(403, "missing, expired, or org-mismatched session token"))
            .answers(v0_error(404, "unknown bucket"))
            .answers(v0_error(413, "context exceeds archive or unpacked size/entry limits"))
            .answers(v0_error(422, "uploaded bytes do not match content SHA-256 header"))
            .answers(v0_error(507, "build context storage quota exhausted"))
            .repeatable(),
            Spec::new(
                "daytona_list_snapshots",
                "List Snapshots (Daytona 0.x)",
                "GET",
                "/api/snapshots",
            )
            .about(format!(
                "The templates a create may name, as Daytona snapshots (`{{id, name, \
                 state, cpu, mem, ...}}`, `id` and `name` both the template's name), \
                 by name, in pages: `{{items, total, page, totalPages}}`. `name` keeps \
                 those whose name holds it. {} {main} Read-only.",
                if node {
                    "The node's templates, and builds in progress (`building`) or failed \
                     (`build_failed`, with the reason)."
                } else {
                    "Those any live node offers the caller (an operator's, its team's own \
                     or one shared with it), a team's own without its prefix."
                }
            ))
            .with(query_param("page", "The page, from 1", json!({ "type": "integer" })))
            .with(query_param(
                "limit",
                "How many a page holds: 100 by default, at most 1000",
                json!({ "type": "integer" }),
            ))
            .with(query_param(
                "name",
                "Text a snapshot's name must hold",
                json!({ "type": "string" }),
            ))
            .answers(ok(200, "One page of snapshots.", None))
            .answers(v0_error(400, "a page or limit that is not a positive integer"))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_get_snapshot",
                "Get A Snapshot (Daytona 0.x)",
                "GET",
                "/api/snapshots/{id}",
            )
            .about(format!(
                "One snapshot, as `daytona_list_snapshots` lists it, by its name. {main} \
                 Read-only."
            ))
            .with(path_param(
                "id",
                "The snapshot's name (its id is the same)",
                json!({ "type": "string" }),
            ))
            .answers(ok(200, "The snapshot.", None))
            .answers(v0_error(404, "no such snapshot"))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_list_volumes",
                "List Volumes (Daytona 0.x)",
                "GET",
                "/api/volumes",
            )
            .about(format!(
                "IronHypervisor's volumes (E2B's, the same ones), as Daytona's `{{id, name, \
                 organizationId, state, createdAt, ...}}`, every one `ready`. {} {main_volumes} \
                 Read-only. Mounting one at create (`volumes`) is not supported yet: 400.",
                if node {
                    "Every volume on this node (Linux only; none elsewhere)."
                } else {
                    "Every live node's, once each: the caller's team's only, when it has \
                     one."
                }
            ))
            .answers(ok(200, "The volumes.", None))
            .answers_all(only_control(vec![v0_error(503, "no live node answered")]))
            .answers_all(refused_team_v0())
            .answers_all(volume_gate())
            .repeatable(),
            Spec::new(
                "daytona_create_volume",
                "Create A Volume (Daytona 0.x)",
                "POST",
                "/api/volumes",
            )
            .about(format!(
                "Make a volume `{{name}}` (letters, digits, `_` and `-`), as E2B's \
                 `POST /volumes` does, and answer it as Daytona's; its content token \
                 is not shown here (E2B's `GET /volumes/{{id}}` shows it). {main_volumes}"
            ))
            .answers(ok(200, "The volume, ready.", None))
            .answers(v0_error(400, "no name, or one with other characters"))
            .answers(v0_error(409, "a volume of that name exists"))
            .answers_all(only_node(vec![v0_error(501, "the node is not Linux")]))
            .answers_all(refused_team_v0())
            .answers_all(volume_gate()),
            Spec::new(
                "daytona_get_volume_by_name",
                "Get A Volume By Name (Daytona 0.x)",
                "GET",
                "/api/volumes/by-name/{name}",
            )
            .about(format!(
                "One volume, by name: the SDK's `volume.get(name, create=True)` asks this \
                 first and creates on 404. {main_volumes} Read-only."
            ))
            .with(path_param("name", "The volume's name", json!({ "type": "string" })))
            .answers(ok(200, "The volume.", None))
            .answers(v0_error(404, "no such volume (or another team's)"))
            .answers_all(refused_team_v0())
            .answers_all(volume_gate())
            .repeatable(),
            Spec::new(
                "daytona_get_volume",
                "Get A Volume (Daytona 0.x)",
                "GET",
                "/api/volumes/{id}",
            )
            .about(format!("One volume, by id. {main_volumes} Read-only."))
            .with(path_param("id", "The volume's id", json!({ "type": "string" })))
            .answers(ok(200, "The volume.", None))
            .answers(v0_error(404, "no such volume (or another team's)"))
            .answers_all(refused_team_v0())
            .answers_all(volume_gate())
            .repeatable(),
            Spec::new(
                "daytona_delete_volume",
                "Delete A Volume (Daytona 0.x)",
                "DELETE",
                "/api/volumes/{id}",
            )
            .about(format!(
                "Delete a volume and every file in it, as E2B's `DELETE /volumes/{{id}}`. \
                 IRREVERSIBLE, and sandboxes still mounting it see an empty directory \
                 from then on. {main_volumes}"
            ))
            .with(path_param("id", "The volume's id", json!({ "type": "string" })))
            .answers(plain(200, "Deleted."))
            .answers(v0_error(404, "no such volume (or another team's)"))
            .answers(v0_error(500, "deleted, but not every file could be removed"))
            .answers_all(only_node(vec![v0_error(501, "the node is not Linux")]))
            .answers_all(refused_team_v0())
            .answers_all(volume_gate()),
            Spec::new(
                "daytona_toolbox",
                "Use A Sandbox's Toolbox (Daytona 0.x)",
                "ANY",
                "/api/toolbox/{id}/{*rest}",
            )
            .about(format!(
                "A sandbox's 0.x toolbox, under `<toolboxProxyUrl>/<id>/`: `POST \
                 process/execute` (`{{command, cwd?, envs?, timeout?}}` -> `{{exitCode, \
                 result}}`, both streams merged); `process/session` (POST `{{sessionId}}` \
                 201, 409 if it exists; GET lists them), `process/session/<s>` (GET, \
                 DELETE), `POST process/session/<s>/exec` (`{{command, runAsync?}}`: \
                 waits and answers `{{cmdId, exitCode, output, stdout, stderr}}`, or \
                 answers `{{cmdId}}` at once), `GET \
                 process/session/<s>/command/<c>` and `.../logs` (`?follow=true` is a \
                 WebSocket sending `\\x01\\x01\\x01`-prefixed stdout and \
                 `\\x02\\x02\\x02`-prefixed stderr frames, then a close); files: `POST \
                 files/bulk-upload` (multipart `files[i].path` and `files[i].file`), \
                 `POST files/bulk-download` (`{{paths}}` -> multipart of `file` and \
                 `error` parts), `GET files/download|info|` (`?path=`), `POST \
                 files/folder?path=&mode=`, `DELETE files?path=&recursive=`, `GET \
                 files/find?path=&pattern=` (lines holding the literal text, binary files \
                 skipped -> `[{{file, line, content}}]`), `GET files/search?path=&pattern=` \
                 (paths whose base name matches the glob -> `{{files}}`), `POST \
                 files/replace` (`{{files, pattern, newValue}}`: every literal occurrence, \
                 one `{{file, success, error?}}` per file, always 200), `POST \
                 files/permissions?path=&mode=&owner=&group=` (octal mode, permission bits \
                 only), `POST files/move?source=&destination=` (409 if the destination \
                 exists); `POST process/code-run` (`{{code, language, argv?, envs?, \
                 timeout?}}`, language python, javascript or typescript, run by the \
                 guest's python3, node or npx ts-node -> `{{exitCode, result, \
                 artifacts?}}`, charts printed on Daytona's marker lines collected as \
                 `artifacts.charts`; out of time is 408). Python contexts: \
                 `POST process/interpreter/context` with optional cwd, `GET` there lists \
                 named contexts, `DELETE process/interpreter/context/{{id}}` ends one. \
                 `process/interpreter/execute` accepts code, contextId, envs and timeout \
                 over a WebSocket (one request, then stdout, stderr or error frames) or \
                 POST (an array of frames). Omitting contextId shares the default Python \
                 namespace. State lives only as long as the guest process. Python symbol \
                 queries: `POST lsp/start|stop|did-open|did-close`, `GET lsp/document-symbols` \
                 and `GET lsp/workspacesymbols` use languageId and pathToProject, plus \
                 uri for documents or query for workspace searches. Reads declarations \
                 from files in the guest. `POST process/pty` starts an interactive shell \
                 (optional id, cwd, envs, rows and cols), GET lists terminals. \
                 `GET|DELETE process/pty/{{id}}` reads or ends one, POST to its resize \
                 route changes rows and cols (1 to 1000), and its connect WebSocket \
                 carries UTF-8 input and merged terminal output. POST connect exchanges \
                 input and output for the control plane. Disconnecting leaves the shell \
                 running. Git uses the guest's git CLI \
                 with hooks, credential helpers and signing off: `POST git/clone` \
                 (`{{url, path, branch?, commit_id?, username?, password?}}`), `GET \
                 git/status|branches|history?path=`, `POST git/branches` (made from HEAD \
                 and checked out, 201), `DELETE git/branches` (204), `POST \
                 git/checkout|add|commit|pull|push` (commit answers `{{hash}}`; pull is \
                 fast-forward only); a git failure is 401, 403, 404, 409 or 500 with the \
                 tail of git's output, any password replaced by `***`; `GET work-dir`, \
                 `user-home-dir`, `version`. A relative path is the template's working \
                 directory's. Anything else is 501. {tools} Writes, deletes, moves, \
                 replaces and git changes alter the guest irreversibly; a command, code \
                 run or git operation can do anything root in the guest can, and reach \
                 whatever network the sandbox has."
            ))
            .with(sandbox_id())
            .with(path_param(
                "rest",
                "The toolbox path, e.g. `process/execute`",
                json!({ "type": "string" }),
            ))
            .answers(plain(
                200,
                "The toolbox's answer: JSON, a file's bytes, multipart, or a WebSocket.",
            ))
            .answers(plain(201, "a session made"))
            .answers(v0_error(
                400,
                "a missing field, an unreadable body or multipart, a bad mode",
            ))
            .answers(v0_error(
                404,
                "no such sandbox (or another team's), session, command or file",
            ))
            .answers(v0_error(
                409,
                "the sandbox is stopped, or the session exists",
            ))
            .answers(v0_error(401, "git: the remote wants credentials it was not given"))
            .answers(v0_error(403, "git: the remote refused the credentials"))
            .answers(v0_error(408, "code-run: the code ran past its timeout and was ended"))
            .answers(v0_error(413, "a body over 512 MiB"))
            .answers(v0_error(500, "git failed for another reason (its output's tail)"))
            .answers(v0_error(501, "a toolbox path IronHypervisor does not serve"))
            .answers(v0_error(502, "the guest agent did not answer"))
            .answers_all(gate()),
            // ------------------------------------------------ 2.x main API
            Spec::new(
                "daytona_v2_create_sandbox",
                "Create A Sandbox (Daytona 2.x)",
                "POST",
                "/api/v2/sandboxes",
            )
            .about(format!(
                "Make a sandbox from a 2.x body: `image` (default `debian:bookworm-slim`; \
                 an `img_` ID from `daytona_v2_create_image` is that image's Dockerfile), \
                 `name`, `labels`, `env`, `cpu`, `memory_mib`, \
                 `network_policy.block_all` (no internet), \
                 `lifecycle_policy.idle_expiry_seconds` (seconds idle before a pause). \
                 `ports`, `volumes` and `secrets` are 400. {sources} {main} \
                 Not idempotent."
            ))
            .takes(
                json!({ "type": "object", "properties": {
                    "image": { "type": "string" }, "name": { "type": "string" },
                    "labels": { "type": "object" }, "env": { "type": "object" },
                    "cpu": { "type": "integer" }, "memory_mib": { "type": "integer" },
                    "network_policy": { "type": "object", "properties": { "block_all": { "type": "boolean" } } },
                    "lifecycle_policy": { "type": "object", "properties": { "idle_expiry_seconds": { "type": "integer" } } } } }),
                true,
            )
            .answers(ok(200, "The sandbox, running.", Some(sandbox_v2_schema())))
            .answers(v2_error(400, "a refused field, invalid Dockerfile, or a failed image build"))
            .answers(v2_error(404, "an `img_` ID or context upload not registered for this team"))
            .answers_all(builds_v2())
            .answers_all(refused_team_v2())
            .answers_all(gate()),
            Spec::new(
                "daytona_v2_list_sandboxes",
                "List Sandboxes (Daytona 2.x)",
                "GET",
                "/api/v2/sandboxes",
            )
            .about(format!(
                "Every sandbox on the node as `{{items, next_cursor: null}}`; `labels` \
                 narrows it. {main} Read-only."
            ))
            .with(labels_query())
            .answers(ok(
                200,
                "The sandboxes.",
                Some(json!({ "type": "object", "properties": {
                    "items": { "type": "array", "items": sandbox_v2_schema() },
                    "next_cursor": { "type": "null" } } })),
            ))
            .answers(v2_error(400, "`labels` is not a JSON object of strings"))
            .answers_all(refused_team_v2())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_search_sandboxes",
                "Search Sandboxes (Daytona 2.x)",
                "GET",
                "/api/v2/sandboxes/search",
            )
            .about(format!(
                "As `daytona_v2_list_sandboxes`, as `{{sandboxes, total, total_relation: \
                 \"eq\", next_cursor: null}}`. {main} Read-only."
            ))
            .with(labels_query())
            .answers(ok(
                200,
                "The sandboxes found.",
                Some(json!({ "type": "object", "properties": {
                    "sandboxes": { "type": "array", "items": sandbox_v2_schema() },
                    "total": { "type": "integer" } } })),
            ))
            .answers_all(refused_team_v2())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_get_sandbox",
                "Get A Sandbox (Daytona 2.x)",
                "GET",
                "/api/v2/sandboxes/{id}",
            )
            .about(format!("One sandbox. {main} Read-only."))
            .with(sandbox_id())
            .answers(ok(200, "The sandbox.", Some(sandbox_v2_schema())))
            .answers(v2_error(404, &format!("no such sandbox {on}")))
            .answers_all(refused_team_v2())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_delete_sandbox",
                "Delete A Sandbox (Daytona 2.x)",
                "DELETE",
                "/api/v2/sandboxes/{id}",
            )
            .about(format!(
                "End a sandbox, running or stopped, and forget its records: `{{id, status: \
                 \"deleted\"}}`. Irreversible. {main}"
            ))
            .with(sandbox_id())
            .answers(ok(200, "Deleted.", None))
            .answers(v2_error(404, &format!("no such sandbox {on}")))
            .answers_all(refused_team_v2())
            .answers_all(gate()),
            Spec::new(
                "daytona_v2_sandbox_action",
                "Stop, Start Or Set A Sandbox's Lifecycle (Daytona 2.x)",
                "ANY",
                "/api/v2/sandboxes/{id}/{action}",
            )
            .about(format!(
                "`POST stop` pauses the sandbox and `POST start` resumes it (no-ops when \
                 already so). `POST reset-idle-timer` counts as activity. `PATCH \
                 lifecycle-policy` is ACCEPTED AND NOT APPLIED: it echoes the policy given; \
                 the lifecycle is fixed at create. Anything else is 501. {main}"
            ))
            .with(sandbox_id())
            .with(path_param(
                "action",
                "`stop`, `start`, `reset-idle-timer` or `lifecycle-policy`",
                json!({ "type": "string" }),
            ))
            .answers(ok(200, "The sandbox, or the echoed policy.", Some(sandbox_v2_schema())))
            .answers(v2_error(404, &format!("no such sandbox {on}")))
            .answers(v2_error(409, "the pause or resume could not be made"))
            .answers(v2_error(501, "an action IronHypervisor does not support"))
            .answers_all(refused_team_v2())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_create_context",
                "Create Or Upload A Build Context (Daytona 2.x)",
                "POST",
                "/api/v2/contexts",
            )
            .about(format!(
                "Create a team-scoped 2.x build context slot (with JSON body or empty body, \
                 returning `{{id, status: \"pending\", upload_url, created_at, expires_at}}` \
                 and optional pinned `expected_sha256`) or upload a tar/tar.gz directly as a \
                 binary body (returning `status: \"ready\"` with `sha256` and `size`). \
                 Enforces 64 MiB compressed, 256 MiB unpacked, 100k entry, and 1-hour expiry \
                 limits, and rejects path/symlink escapes and digest mismatches (422). \
                 {main_templates}"
            ))
            .answers(ok(201, "The created pending or ready build context.", None))
            .answers(v2_error(400, "malformed body or unsafe tar archive"))
            .answers(v2_error(413, "context exceeds archive or unpacked size/entry limits"))
            .answers(v2_error(422, "uploaded bytes do not match expected SHA-256"))
            .answers(v2_error(507, "build context storage quota exhausted"))
            .answers_all(refused_team_v2())
            .answers_all(template_gate()),
            Spec::new(
                "daytona_v2_get_context",
                "Get A Build Context (Daytona 2.x)",
                "GET",
                "/api/v2/contexts/{id}",
            )
            .about(format!(
                "Inspect a team-owned 2.x build context (`status`, `sha256`, `size`, \
                 `created_at`, `expires_at`). Another team's context reads as 404. \
                 {main_templates} Read-only."
            ))
            .with(path_param(
                "id",
                "The `ctx_` context upload ID",
                json!({ "type": "string" }),
            ))
            .answers(ok(200, "The context metadata.", None))
            .answers(v2_error(404, "no such context for this team, or expired"))
            .answers_all(refused_team_v2())
            .answers_all(template_gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_upload_context",
                "Upload Bytes Into A Pending Build Context (Daytona 2.x)",
                "PUT",
                "/api/v2/contexts/{id}",
            )
            .about(format!(
                "Upload tar/tar.gz bytes into a pending team-owned 2.x build context slot, \
                 verifying any pinned or header SHA-256 (422 on mismatch) and rejecting \
                 escaping paths, symlinks or oversized archives. {main_templates}"
            ))
            .with(path_param(
                "id",
                "The `ctx_` context upload ID",
                json!({ "type": "string" }),
            ))
            .answers(ok(200, "The ready context metadata.", None))
            .answers(v2_error(400, "malformed or escaping tar archive"))
            .answers(v2_error(404, "no such context for this team, or expired"))
            .answers(v2_error(413, "context exceeds archive or unpacked size/entry limits"))
            .answers(v2_error(422, "uploaded bytes do not match pinned/header SHA-256"))
            .answers(v2_error(507, "build context storage quota exhausted"))
            .answers_all(refused_team_v2())
            .answers_all(template_gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_delete_context",
                "Delete A Build Context (Daytona 2.x)",
                "DELETE",
                "/api/v2/contexts/{id}",
            )
            .about(format!(
                "Delete a team-owned 2.x build context and remove its backing file (204). \
                 Another team's context reads as 404. {main_templates}"
            ))
            .with(path_param(
                "id",
                "The `ctx_` context upload ID",
                json!({ "type": "string" }),
            ))
            .answers(plain(204, "Deleted."))
            .answers(v2_error(404, "no such context for this team, or expired"))
            .answers_all(refused_team_v2())
            .answers_all(template_gate()),
            Spec::new(
                "daytona_v2_create_image",
                "Register An Image (Daytona 2.x)",
                "POST",
                "/api/v2/images",
            )
            .about(format!(
                "Keep a `dockerfile`, or a registry `source.ref` (as `FROM <ref>`), with \
                 optional team-owned `context_upload_id` (or `context_upload_ids`), under an \
                 `img_` ID derived from the Dockerfile and uploaded context content digests. \
                 The Dockerfile (including multi-stage `FROM ... AS` and `COPY --from`) and \
                 context references are validated here (400 if invalid or missing context for \
                 local COPY/ADD; 404 if a context upload is missing, pending, expired, or \
                 another team's), while the build runs at first create. Kept per team in \
                 memory (newest 500 per team, 10000 total). {main_templates} Idempotent."
            ))
            .takes(
                json!({ "type": "object", "properties": {
                    "dockerfile": { "type": "string" },
                    "context_upload_id": { "type": "string" },
                    "context_upload_ids": { "type": "array", "items": { "type": "string" } },
                    "source": { "type": "object", "properties": { "ref": { "type": "string" } } } } }),
                true,
            )
            .answers(ok(
                200,
                "`{id, status: \"ready\"}`.",
                Some(json!({ "type": "object", "properties": {
                    "id": { "type": "string" }, "status": { "type": "string" } } })),
            ))
            .answers(v2_error(
                400,
                "neither a dockerfile nor a source, invalid Dockerfile/stage ref, or local COPY/ADD without a context",
            ))
            .answers(v2_error(
                404,
                "a context_upload_id that is missing, pending, expired, or belongs to another team",
            ))
            .answers_all(refused_team_v2())
            .answers_all(template_gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_get_image",
                "Get An Image (Daytona 2.x)",
                "GET",
                "/api/v2/images/{id}",
            )
            .about(format!(
                "An image registered here, always `ready`. {main_templates} Read-only."
            ))
            .with(path_param(
                "id",
                "The `img_` ID",
                json!({ "type": "string" }),
            ))
            .answers(ok(200, "The image.", None))
            .answers(v2_error(404, "no such image registered with this server"))
            .answers_all(refused_team_v2())
            .answers_all(template_gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_toolbox",
                "Use A Sandbox's Toolbox (Daytona 2.x)",
                "ANY",
                "/api/v2/toolbox/{id}/{*rest}",
            )
            .about(format!(
                "A sandbox's 2.x toolbox: `POST processes` (`{{kind: \"exec\", \
                 shellCommand | argv, cwd?, env?, timeoutMs?, sessionId?}}`, or `{{kind: \
                 \"session\", cwd?, env?}}` for a session whose commands name it; \
                 `?waitMs=` holds the answer until the process ends or that long, at most \
                 25 s, and `?logs=text` puts an ended process's logs in it; \
                 `stdin: \"open\"` and other kinds are 501), `GET processes/<p>`, `DELETE \
                 processes/<p>` (forgets the record or the session; does not kill a \
                 running command), `GET processes/<p>/wait?timeoutMs=` (`{{exitCode, \
                 reason}}`, or `{{reason: \"timed_out\"}}` if still running), `GET \
                 processes/<p>/logs?cursor=` (`{{eof, frames, nextCursor}}`; \
                 `follow=true` is server-sent events `log`, `state`, `eof`, sent once the \
                 process ends); files: `GET files/download|info|`, `POST files/upload` \
                 (multipart `file`), `POST files/folder`, `DELETE files` (all with \
                 `?path=`). An exit by timeout is code 124, by a signal 128+N. Anything \
                 else is 501. {tools} Writes and deletes change the guest \
                 irreversibly; a command can do anything root in the guest can."
            ))
            .with(sandbox_id())
            .with(path_param(
                "rest",
                "The toolbox path, e.g. `processes`",
                json!({ "type": "string" }),
            ))
            .answers(plain(
                200,
                "The toolbox's answer: JSON, a file's bytes, or an event stream.",
            ))
            .answers(v2_error(400, "a missing field or unreadable body"))
            .answers(v2_error(
                404,
                "no such sandbox (or another team's), process, session or file",
            ))
            .answers(v2_error(409, "the sandbox is stopped"))
            .answers(v2_error(413, "a body over 512 MiB"))
            .answers(v2_error(501, "a toolbox path or process kind IronHypervisor does not serve"))
            .answers(v2_error(502, "the guest agent did not answer"))
            .answers_all(gate()),
        ]
    }

    /// The capabilities over the Daytona routes: the control plane's and
    /// the node's.
    pub(super) fn build_daytona_capabilities() -> Vec<Capability> {
        let ids = [
            "daytona_create_sandbox",
            "daytona_list_sandboxes",
            "daytona_list_sandboxes_paginated",
            "daytona_get_sandbox",
            "daytona_delete_sandbox",
            "daytona_sandbox_action",
            "daytona_sandbox_setting",
            "daytona_push_access",
            "daytona_push_access_post",
            "daytona_s3_context_head",
            "daytona_s3_context_put",
            "daytona_list_snapshots",
            "daytona_get_snapshot",
            "daytona_list_volumes",
            "daytona_create_volume",
            "daytona_get_volume_by_name",
            "daytona_get_volume",
            "daytona_delete_volume",
            "daytona_toolbox",
            "daytona_v2_create_sandbox",
            "daytona_v2_list_sandboxes",
            "daytona_v2_search_sandboxes",
            "daytona_v2_get_sandbox",
            "daytona_v2_delete_sandbox",
            "daytona_v2_sandbox_action",
            "daytona_v2_create_context",
            "daytona_v2_get_context",
            "daytona_v2_upload_context",
            "daytona_v2_delete_context",
            "daytona_v2_create_image",
            "daytona_v2_get_image",
            "daytona_v2_toolbox",
        ];
        let what = "so the official `daytona` SDKs drive IronHypervisor sandboxes unmodified: \
             create from a template, a registry image, or a single-stage or multi-stage \
             Dockerfile (including uploaded build contexts for local COPY/ADD and streamed \
             build logs on 0.x SDK creates); stop \
             (pause) and start (resume); exec, sessions whose shell state survives a pause, \
             background commands with logs over a WebSocket (0.x) or server-sent events \
             (2.x); files. The 0.x API also supports snapshots, volume management, Git \
             and code execution. Not supported: volume mounts, GPUs, ports, secrets, \
             stdin to a process, streamed (rather than whole) \
             output, and the lifecycle setters (accepted, not applied). Command records are \
             in the node's memory. See docs/DAYTONA.md and crates/ih2-cluster/src/daytona.rs";
        vec![
            capability(
                "daytona",
                "Daytona API (control plane)",
                &format!(
                    "Daytona's 0.x (`/api`) and 2.x (`/api/v2`) APIs on the control plane, \
                     {what}. An API key with the `sandboxes` scope, sent as a bearer as the \
                     SDKs do; a caller sees only its team's sandboxes, which are placed as an \
                     E2B create is; building an image also needs `templates`. The toolbox is \
                     relayed to each sandbox's node. Also crates/ih2-cluster/src/control/\
                     daytona_api.rs"
                ),
                &ids,
                false,
                &["a template on a node, or nodes with --guest-kit to build one from an image"],
                &[
                    "API key with the sandboxes scope",
                    "templates scope to build an image",
                ],
            ),
            capability(
                "daytona",
                "Daytona API (node daemon)",
                &format!(
                    "Daytona's 0.x (`/api`) and 2.x (`/api/v2`) APIs on a node, {what}. The \
                     main API acts on every tenant's sandboxes on the node behind the cluster \
                     token alone, and refuses a request made for a team; the toolbox serves a \
                     team's request only for its own sandbox. Also \
                     crates/ih2-sandboxd/src/daytona.rs"
                ),
                &ids,
                true,
                &["a template on the node, or --guest-kit to build one from an image"],
                &["cluster token"],
            ),
        ]
    }

    /// What an agent using the Daytona API must know.
    pub(super) fn daytona_guardrails() -> Vec<Guardrail> {
        let main: Vec<String> = [
            "node_daytona_create_sandbox",
            "node_daytona_list_sandboxes",
            "node_daytona_list_sandboxes_paginated",
            "node_daytona_get_sandbox",
            "node_daytona_delete_sandbox",
            "node_daytona_sandbox_action",
            "node_daytona_list_volumes",
            "node_daytona_create_volume",
            "node_daytona_get_volume",
            "node_daytona_get_volume_by_name",
            "node_daytona_delete_volume",
            "node_daytona_v2_create_sandbox",
            "node_daytona_v2_list_sandboxes",
            "node_daytona_v2_search_sandboxes",
            "node_daytona_v2_get_sandbox",
            "node_daytona_v2_delete_sandbox",
            "node_daytona_v2_sandbox_action",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        vec![
            Guardrail {
                id: "daytona-node-main-api-is-every-tenants".to_string(),
                severity: GuardrailSeverity::Warning,
                title: "A node's Daytona main API reaches every sandbox on the node".to_string(),
                description: "The node's Daytona main API lists, stops and deletes any \
                    sandbox on the node, whoever made it, gated only by the node's cluster \
                    token; a node started with no token answers anyone who reaches its \
                    port. It refuses a request the control plane makes for a team, so a \
                    tenant cannot reach it through the control plane."
                    .to_string(),
                applies_to: main,
                condition: "A node is reachable by more than its operator, or runs with no \
                    cluster token."
                    .to_string(),
                mitigation: "Start nodes with --cluster-token (or mTLS) and keep their port \
                    private; give tenants the control plane, which scopes every request to \
                    its team."
                    .to_string(),
                reference: "docs/DAYTONA.md".to_string(),
            },
            Guardrail {
                id: "daytona-records-and-lifecycle".to_string(),
                severity: GuardrailSeverity::Info,
                title: "Daytona command records are in memory; lifecycle setters do nothing"
                    .to_string(),
                description: "What a command printed and how it ended and the session list \
                    are kept by the sandbox's node in memory, and 2.x images by whichever node \
                    or control plane registered them: a restart loses them (not the guest's \
                    state, nor a session's saved shell state), and an image registered with \
                    one control plane is unknown to another. Output \
                    arrives whole once a command ends, not streamed. The autostop, \
                    autoarchive, autodelete, autopause, ttl and lifecycle-policy setters \
                    are accepted and not applied."
                    .to_string(),
                applies_to: [
                    "daytona_toolbox",
                    "daytona_v2_toolbox",
                    "daytona_sandbox_setting",
                    "daytona_v2_sandbox_action",
                    "daytona_v2_create_image",
                ]
                .into_iter()
                .flat_map(|id| [id.to_string(), format!("node_{id}")])
                .collect(),
                condition: "A client polls a long command across a daemon restart, or \
                    relies on a lifecycle setter to stop or end a sandbox."
                    .to_string(),
                mitigation: "Write what must outlive a restart to a file in the guest; end \
                    a sandbox by deleting it, and set its idle timeout at create."
                    .to_string(),
                reference: "docs/DAYTONA.md".to_string(),
            },
            Guardrail {
                id: "daytona-git-credentials-enter-the-guest".to_string(),
                severity: GuardrailSeverity::Warning,
                title: "Git credentials given to the toolbox are handed to the guest".to_string(),
                description: "A `username` and `password` (or token) given to `git/clone`, \
                    `git/pull` or `git/push` are passed into the guest, in the environment \
                    of the git it runs, for an askpass helper to answer with: anything \
                    running as root in the guest meanwhile can read them, and so can the \
                    workload if it controls the repository's configuration. Git runs \
                    there with hooks, credential helpers and signing off, so a repository \
                    cannot run code through a hook, and a password is replaced by `***` in \
                    an error's output."
                    .to_string(),
                applies_to: ["daytona_toolbox"]
                    .into_iter()
                    .flat_map(|id| [id.to_string(), format!("node_{id}")])
                    .collect(),
                condition: "A client gives git credentials for a sandbox whose workload it \
                    does not trust."
                    .to_string(),
                mitigation: "Give a token scoped to the one repository and short-lived, or \
                    clone public repositories and push from outside the sandbox."
                    .to_string(),
                reference: "docs/DAYTONA.md".to_string(),
            },
        ]
    }
}
