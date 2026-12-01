//! Daytona's API, as a node (`hv2-sandboxd`: `daytona.rs`, over
//! `hv2_cluster::daytona`) serves it: the main API of the 0.x protocol
//! under `/api` and of the 2.x protocol under `/api/v2`, and each
//! sandbox's toolbox under both. The official `daytona` SDKs work against
//! it unmodified. Modelled as data: `hv2-api` depends on neither crate.
//!
//! The main API lists, makes and ends every tenant's sandboxes on the node,
//! so it is for a node used alone, behind its cluster token; a request the
//! control plane makes for a team is refused there. The toolbox serves a
//! team's request only for that team's sandbox.

use super::spec::{capability, fail, ok, path_param, plain, query_param, Spec};
use super::{
    Capability, Guardrail, GuardrailSeverity, HyperMachineOntology, Operation, OperationResponse,
};
use serde_json::{json, Value};

/// A sandbox as 0.x describes one.
fn sandbox_v0_schema() -> Value {
    json!({ "type": "object", "properties": {
        "id": { "type": "string", "description": "the HyperMachine sandbox ID" },
        "name": { "type": "string", "description": "the name given at create, or the ID" },
        "organizationId": { "type": "string", "description": "the sandbox's team, or `hypermachine`" },
        "snapshot": { "type": "string", "description": "the template it was made from" },
        "state": { "type": "string", "enum": ["started", "stopped", "destroyed"] },
        "cpu": { "type": "integer" },
        "memory": { "type": "integer", "description": "GiB, rounded up" },
        "labels": { "type": "object", "description": "the sandbox's metadata, without HyperMachine's own `daytona.*` keys" },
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
        &format!("{description} (2.x envelope: `{{code, message, source: \"hypermachine\"}}`)"),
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

/// Who may use the main API, on a node or on the control plane.
fn main_api(node: bool) -> &'static str {
    if node {
        "Main API of a node used alone: it acts on every tenant's sandboxes on the node, \
         behind only the node's cluster token (a node started with no token answers \
         everyone). A request carrying the control plane's team header is refused (403): in \
         a cluster, use the control plane."
    } else {
        "Needs an API key with the `sandboxes` scope, as `x-api-key` or as \
         `Authorization: Bearer <key>` (which the SDKs send); a signed-in member's session \
         bearer works too. A caller sees and reaches only its team's sandboxes (or, for a \
         key with a principal and no team, its own); another's reads as 404."
    }
}

/// Where a create's sandbox comes from.
fn create_sources(node: bool) -> &'static str {
    if node {
        "The source is a template this node has (by name, as a 0.x `snapshot` or a 2.x \
         `image`), else a registry image (built into a template `daytona-<hash>` once, which \
         needs a node started with --guest-kit and takes minutes the first time; concurrent \
         creates of one image wait on one build), else a Dockerfile: of a single `FROM`, that image (or template); of more than \
         `FROM`, read as `hm build` reads one and built into a template `daytona-<hash>` \
         once (ENV, WORKDIR, USER, RUN and the rest; a `FROM` that names a template builds \
         on it), which needs --guest-kit. A Dockerfile with several stages, or a COPY or \
         ADD of local files, is 501, and one that does not parse is 400. A create \
         carries the sandbox for 24 hours \
         at most (Daytona has no lifetime; HyperMachine caps every sandbox at its \
         86400-second maximum) and pauses it, not ends it, when idle."
    } else {
        "The source is a template a live node offers to the caller (by name, as a 0.x \
         `snapshot` or a 2.x `image`; a team's own template of that name first), else a \
         registry image, built into the caller's template `daytona-<hash>` on every node \
         with --guest-kit before the sandbox is placed: the create waits up to 30 minutes \
         for it, and needs the `templates` scope as well (403 without it), else a \
         Dockerfile: of a single `FROM`, that image; of more than `FROM`, read as `hm build` \
         reads one and built as the caller's template `daytona-<hash>` on one node, by \
         its steps (the same scope, and the same wait). A Dockerfile with several stages, \
         or a COPY or ADD of local files, is 501, and one that does not parse is 400. The \
         sandbox is placed as an E2B create is (the least loaded node with the template), \
         owned by the caller's team. It lives 24 hours at most (HyperMachine's maximum) and \
         pauses, not ends, when idle."
    }
}

/// How the toolbox runs commands, and who reaches it.
fn toolbox_note(node: bool) -> String {
    let common = "Each command runs through the guest agent as one shell script (bash where \
         the guest has it, else sh), as root, with the sandbox's create-time variables. A \
         session keeps its shell state (exports, the working directory, under bash its \
         functions) in the guest under /tmp/.hm-daytona/sessions/, so it survives a pause and \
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

impl HyperMachineOntology {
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
                "Make a sandbox from a Daytona 0.x CreateSandbox body: `snapshot`, `image` or \
                 `buildInfo.dockerfileContent`; `cpu`, `memory` (GiB), `env`, `labels` \
                 (kept as the sandbox's metadata), `autoStopInterval` (minutes idle before \
                 a pause; 15 by default, 0 for never). `gpu` and `volumes` are 400, a build \
                 context (`contextHashes`) 501. {sources} {main} Not \
                 idempotent: each call makes a sandbox."
            ))
            .takes(
                json!({ "type": "object", "properties": {
                    "snapshot": { "type": "string" }, "image": { "type": "string" },
                    "buildInfo": { "type": "object", "properties": { "dockerfileContent": { "type": "string" } } },
                    "cpu": { "type": "integer" }, "memory": { "type": "integer", "description": "GiB" },
                    "env": { "type": "object" }, "labels": { "type": "object" },
                    "autoStopInterval": { "type": "integer", "description": "minutes" } } }),
                true,
            )
            .answers(ok(200, "The sandbox, started.", Some(sandbox_v0_schema())))
            .answers(v0_error(
                400,
                "a refused field, no source, or a failed image build",
            ))
            .answers(v0_error(
                501,
                "a build context, or a Dockerfile of several stages or with a COPY or ADD of local files",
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
                "Every sandbox on the node, running or stopped (paused), oldest first, as a \
                 JSON array; `labels` narrows it to those carrying every label given. \
                 {main} Read-only."
            ))
            .with(labels_query())
            .answers(ok(
                200,
                "The sandboxes.",
                Some(json!({ "type": "array", "items": sandbox_v0_schema() })),
            ))
            .answers(v0_error(400, "`labels` is not a JSON object of strings"))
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
                "Stop, Start Or Locate A Sandbox's Toolbox (Daytona 0.x)",
                "ANY",
                "/api/sandbox/{id}/{action}",
            )
            .about(format!(
                "`POST stop` pauses the sandbox (its memory and disk kept, its processes \
                 frozen; in a store when the node has one), `POST start` resumes it; either \
                 on a sandbox already so is a no-op. `GET toolbox-proxy-url` answers \
                 `{{url}}`, the toolbox's base. Any other action or method is 501. \
                 {main}"
            ))
            .with(sandbox_id())
            .with(path_param(
                "action",
                "`stop`, `start` or `toolbox-proxy-url`",
                json!({ "type": "string", "enum": ["stop", "start", "toolbox-proxy-url"] }),
            ))
            .answers(ok(
                200,
                "The sandbox after the action, or `{url}`.",
                Some(sandbox_v0_schema()),
            ))
            .answers(v0_error(404, &format!("no such sandbox {on}")))
            .answers(v0_error(
                409,
                "the pause or resume could not be made (the node's own reason)",
            ))
            .answers(v0_error(501, "an action HyperMachine does not support"))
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
            .answers(v0_error(501, "a setting HyperMachine does not know"))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_push_access",
                "Object Storage For Build Contexts (Daytona 0.x, Unsupported)",
                "ANY",
                "/api/object-storage/push-access",
            )
            .about(format!(
                "Always 501: images built from local files (build contexts) are not \
                 supported; use a registry image or a Dockerfile with no local COPY or \
                 ADD. Present so the SDK gets a clear answer. {main}"
            ))
            .answers(v0_error(501, "always"))
            .answers_all(refused_team_v0())
            .answers_all(gate())
            .repeatable(),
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
                 files/folder?path=&mode=`, `DELETE files?path=&recursive=`; `GET \
                 work-dir`, `user-home-dir`, `version`. A relative path is the template's \
                 working directory's. Anything else is 501. {tools} Writes and deletes \
                 change the guest irreversibly; a command can do anything root in the \
                 guest can."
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
            .answers(v0_error(413, "a body over 512 MiB"))
            .answers(v0_error(501, "a toolbox path HyperMachine does not serve"))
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
            .answers(v2_error(400, "a refused field, or a failed image build"))
            .answers(v2_error(404, "an `img_` ID not registered with this server (each node and control plane keeps its own)"))
            .answers(v2_error(501, "a Dockerfile of several stages, or with a COPY or ADD of local files"))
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
            .answers(v2_error(501, "an action HyperMachine does not support"))
            .answers_all(refused_team_v2())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_create_image",
                "Register An Image (Daytona 2.x)",
                "POST",
                "/api/v2/images",
            )
            .about(format!(
                "Keep a `dockerfile`, or a registry `source.ref` (as `FROM <ref>`), under an \
                 `img_` ID derived from it, for a later create; the same Dockerfile is the \
                 same ID. The Dockerfile is parsed here (400 if it does not parse; 501 for \
                 several stages or a COPY or ADD of local files), but nothing is built: the \
                 build happens at the first create that names it, so `status` is `ready` at \
                 once and a step that fails, fails that create. Kept in memory, the newest \
                 10000, gone on a daemon restart. A build context (`context_upload_id`) is \
                 501. {main} Idempotent."
            ))
            .takes(
                json!({ "type": "object", "properties": {
                    "dockerfile": { "type": "string" },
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
                "neither a dockerfile nor a source, or a Dockerfile that does not parse",
            ))
            .answers(v2_error(
                501,
                "a build context, several stages, or a COPY or ADD of local files",
            ))
            .answers_all(refused_team_v2())
            .answers_all(gate())
            .repeatable(),
            Spec::new(
                "daytona_v2_get_image",
                "Get An Image (Daytona 2.x)",
                "GET",
                "/api/v2/images/{id}",
            )
            .about(format!(
                "An image registered here, always `ready`. {main} Read-only."
            ))
            .with(path_param(
                "id",
                "The `img_` ID",
                json!({ "type": "string" }),
            ))
            .answers(ok(200, "The image.", None))
            .answers(v2_error(404, "no such image registered with this server"))
            .answers_all(refused_team_v2())
            .answers_all(gate())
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
            .answers(v2_error(501, "a toolbox path or process kind HyperMachine does not serve"))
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
            "daytona_toolbox",
            "daytona_v2_create_sandbox",
            "daytona_v2_list_sandboxes",
            "daytona_v2_search_sandboxes",
            "daytona_v2_get_sandbox",
            "daytona_v2_delete_sandbox",
            "daytona_v2_sandbox_action",
            "daytona_v2_create_image",
            "daytona_v2_get_image",
            "daytona_v2_toolbox",
        ];
        let what = "so the official `daytona` SDKs drive HyperMachine sandboxes unmodified: \
             create from a template, a registry image or a Dockerfile (one stage, no local \
             files); stop \
             (pause) and start (resume); exec, sessions whose shell state survives a pause, \
             background commands with logs over a WebSocket (0.x) or server-sent events \
             (2.x); files. Not supported: volumes, GPUs, ports, secrets, build contexts, \
             multi-stage Dockerfiles, stdin to a process, streamed (rather than whole) \
             output, and the lifecycle setters (accepted, not applied). Command records are \
             in the node's memory. See docs/DAYTONA.md and crates/hv2-cluster/src/daytona.rs";
        vec![
            capability(
                "daytona",
                "Daytona API (control plane)",
                &format!(
                    "Daytona's 0.x (`/api`) and 2.x (`/api/v2`) APIs on the control plane, \
                     {what}. An API key with the `sandboxes` scope, sent as a bearer as the \
                     SDKs do; a caller sees only its team's sandboxes, which are placed as an \
                     E2B create is; building an image also needs `templates`. The toolbox is \
                     relayed to each sandbox's node. Also crates/hv2-cluster/src/control/\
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
                     crates/hv2-sandboxd/src/daytona.rs"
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
        ]
    }
}
