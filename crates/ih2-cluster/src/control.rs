//! The control plane: E2B's API for a whole cluster.
//!
//! Stateless, in CubeMaster's sense: everything it knows is in the
//! [`ClusterStore`], so any number of instances can run behind a load
//! balancer, any of them can serve any request, and losing one loses
//! nothing. Creation is scheduled onto a node and forwarded there; every
//! per-sandbox call is forwarded to the node that owns the sandbox; listing
//! and detail are answered from the store. Envd traffic goes through
//! [`ClusterRoutes`], which routes a sandbox's calls to its node's proxy.
//!
//! # Trust
//!
//! Clients authenticate with `X-API-Key`, as E2B's SDK sends it. The control
//! plane authenticates to nodes with a shared cluster token, and a node in a
//! cluster refuses its API to anything without it -- so reaching a node's
//! port directly does not bypass the key.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Extension, Json, Router};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::domains::{DomainBinding, DomainName};
use crate::metrics::{self, Counter, Exposition, Histogram};
use crate::model::{metadata_matches, parse_metadata_query, ClusterEvent, NodeInfo, SandboxRecord};
use crate::names::{NameReservation, SandboxName, NAME_OPERATION_HEADER};
use crate::scheduler::candidates;
use crate::store::{ClusterStore, DomainClaim};

mod daytona_api;
mod key_api;

/// The header a node reads the cluster token from.
pub const CLUSTER_TOKEN_HEADER: &str = "x-ih2-cluster-token";

/// How a control plane runs.
#[derive(Debug, Clone)]
pub struct ControlConfig {
    /// Required from clients as `X-API-Key`, when set.
    pub api_key: Option<String>,
    /// Additional operator-provisioned expiring keys with capability scopes.
    pub api_keys: Vec<crate::keys::ApiKeyPolicy>,
    /// Optional synced admission/completion log for protected API routes.
    pub access_audit: Option<Arc<crate::audit::AccessAudit>>,
    /// Sent to nodes, when set.
    pub cluster_token: Option<String>,
    /// This instance's envd proxy port, written into descriptors so a client
    /// told where to send envd traffic is told this instance, not a node.
    pub proxy_port: u16,
    /// How long a node may take to boot a sandbox.
    pub create_timeout: Duration,
    /// The URL sandboxes' workload tokens name as their issuer, and where
    /// this serves OIDC discovery for them; nodes must be given the same.
    pub identity_issuer: Option<String>,
}

pub struct ControlPlane {
    store: Arc<dyn ClusterStore>,
    http: reqwest::Client,
    tcp_http: reqwest::Client,
    config: ControlConfig,
    api_keys: parking_lot::RwLock<Vec<crate::keys::ApiKeyPolicy>>,
    /// The longest a key made through `POST /keys` may live, in seconds.
    managed_key_max_ttl_secs: std::sync::atomic::AtomicU64,
    /// The most unexpired keys made through `POST /keys` the store may hold.
    managed_key_limit: std::sync::atomic::AtomicUsize,
    /// What managed keys are sealed with; none, and managed keys are off.
    managed_key_secret: parking_lot::RwLock<Option<Arc<crate::keys::ManagedKeySecret>>>,
    domain_verification:
        parking_lot::RwLock<Option<Arc<crate::domain_verification::DomainVerification>>>,
    native_port_range: parking_lot::RwLock<Option<crate::ports::PublicPortRange>>,
    /// Single sign-on, when an operator configured a provider.
    sso: parking_lot::RwLock<Option<Arc<crate::sso_login::SsoLogin>>>,
    /// What teams' own telemetry may be sent to, and how it went.
    team_telemetry: Arc<crate::team_telemetry::Shared>,
    /// The line creates wait in when no node has room; none, and such a
    /// create is refused at once.
    admission: parking_lot::RwLock<Option<Arc<crate::admission::AdmissionQueue>>>,
    /// Team-scoped Daytona build context uploads (0.x `push-access` + 2.x `/api/v2/contexts`).
    daytona_contexts: crate::daytona_contexts::ContextStore,
    /// Team-scoped Daytona 2.x registered images (`POST /api/v2/images`).
    daytona_images: parking_lot::Mutex<BTreeMap<(String, String), daytona_api::BuiltImage>>,
    metrics: ControlMetrics,
}

/// What `/metrics` reports beyond the store's gauges.
#[derive(Default)]
struct ControlMetrics {
    creates_ok: Counter,
    /// No node had room.
    creates_full: Counter,
    /// The request was refused as the client's fault (4xx).
    creates_rejected: Counter,
    creates_error: Counter,
    /// Creations that waited in the admission queue, whatever came of it.
    creates_queued: Counter,
    create_latency: Histogram,
    reaped: Counter,
}

impl ControlPlane {
    /// Enable owner-only reservation APIs for one fixed operator allocation window.
    /// The gateway publishes these reservations asynchronously.
    pub fn configure_public_ports(
        &self,
        range: crate::ports::PublicPortRange,
    ) -> Result<(), String> {
        let mut active = self.native_port_range.write();
        if active.is_some() {
            return Err("public port range already configured".into());
        }
        *active = Some(range);
        Ok(())
    }

    /// Make creates that find no node with room wait in line, first in first
    /// out, instead of being refused at once; see [`crate::admission`].
    ///
    /// # Errors
    ///
    /// Limits [`crate::admission::AdmissionConfig::validate`] refuses, or a
    /// second installation.
    pub fn enable_admission_queue(
        &self,
        config: crate::admission::AdmissionConfig,
    ) -> Result<(), String> {
        config.validate()?;
        let mut active = self.admission.write();
        if active.is_some() {
            return Err("the admission queue is already enabled".into());
        }
        *active = Some(crate::admission::AdmissionQueue::new(config));
        Ok(())
    }

    /// Enable DNS ownership verification before serving domain management requests.
    /// The policy cannot be disabled or replaced while this instance is running.
    ///
    /// # Errors
    /// Reject a second installation; use a coordinated restart for key rotation.
    pub fn require_domain_verification(
        &self,
        policy: Arc<crate::domain_verification::DomainVerification>,
    ) -> Result<(), String> {
        let mut active = self.domain_verification.write();
        if active.is_some() {
            return Err("DNS verification policy is already installed".into());
        }
        *active = Some(policy);
        Ok(())
    }
    /// Sign people in through an OpenID Connect provider. Once enabled, a
    /// request with neither a key nor a session is refused, even where no API
    /// keys are configured.
    ///
    /// # Errors
    /// Reject a second installation.
    pub fn enable_sso(&self, sso: Arc<crate::sso_login::SsoLogin>) -> Result<(), String> {
        let mut active = self.sso.write();
        if active.is_some() {
            return Err("single sign-on is already configured".into());
        }
        *active = Some(sso);
        Ok(())
    }

    pub(crate) fn sso(&self) -> Option<Arc<crate::sso_login::SsoLogin>> {
        self.sso.read().clone()
    }

    pub(crate) fn store(&self) -> &Arc<dyn ClusterStore> {
        &self.store
    }

    /// Atomically replace scoped policies after validating the full JSON array.
    /// Rejected replacements leave active policies unchanged. In-flight requests
    /// retain their original authorization; new requests use the replacement.
    ///
    /// # Errors
    /// Reject invalid policies or a collision with the legacy admin credential.
    pub fn replace_api_key_policies(&self, json: &str) -> Result<(), String> {
        let policies = crate::keys::ApiKeyPolicy::from_json(json)?;
        crate::keys::ApiKeyPolicy::validate_legacy_admin(
            &policies,
            self.config.api_key.as_deref(),
        )?;
        *self.api_keys.write() = policies;
        Ok(())
    }

    #[must_use]
    pub fn new(store: Arc<dyn ClusterStore>, config: ControlConfig) -> Arc<Self> {
        // No global timeout: a streaming or long request is the caller's
        // business. Creation gets its own below.
        let http = ih2_tls::http_client(None)
            .unwrap_or_default()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        let tcp_http = ih2_tls::http_client(None)
            .unwrap_or_default()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("HTTP/1 TCP tunnel client configuration");
        Self::with_clients(store, config, http, tcp_http)
    }

    /// [`Self::new`], reaching nodes through `http` -- one built by
    /// [`crate::mtls::Mtls::http_client`], for nodes that require a client
    /// certificate.
    #[must_use]
    pub fn with_client(
        store: Arc<dyn ClusterStore>,
        config: ControlConfig,
        http: reqwest::Client,
    ) -> Arc<Self> {
        Self::with_clients(store, config, http.clone(), http)
    }

    /// Custom clients, including an HTTP/1-only client for TCP upgrades.
    /// Supply the same TLS identity and trust policy to both clients.
    #[must_use]
    pub fn with_clients(
        store: Arc<dyn ClusterStore>,
        config: ControlConfig,
        http: reqwest::Client,
        tcp_http: reqwest::Client,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            http,
            tcp_http,
            api_keys: parking_lot::RwLock::new(config.api_keys.clone()),
            managed_key_max_ttl_secs: std::sync::atomic::AtomicU64::new(
                key_api::DEFAULT_MAX_KEY_TTL_SECS,
            ),
            managed_key_limit: std::sync::atomic::AtomicUsize::new(
                key_api::DEFAULT_MANAGED_KEY_LIMIT,
            ),
            managed_key_secret: parking_lot::RwLock::new(None),
            domain_verification: parking_lot::RwLock::new(None),
            config,
            native_port_range: parking_lot::RwLock::new(None),
            sso: parking_lot::RwLock::new(None),
            team_telemetry: Arc::default(),
            admission: parking_lot::RwLock::new(None),
            daytona_contexts: crate::daytona_contexts::ContextStore::new(),
            daytona_images: parking_lot::Mutex::new(BTreeMap::new()),
            metrics: ControlMetrics::default(),
        })
    }
}

impl ControlPlane {
    /// Let teams send their own telemetry to destinations under `prefixes`.
    /// With none, a team cannot set a destination and nothing is sent.
    pub fn allow_team_telemetry(&self, prefixes: Vec<String>) {
        self.team_telemetry.allow(prefixes);
    }
}

/// Push each team's numbers to the destination it set, for as long as this
/// runs; see [`crate::team_telemetry`].
pub async fn push_team_telemetry(control: Arc<ControlPlane>) {
    crate::team_telemetry::run(
        Arc::clone(&control.store),
        Arc::clone(&control.team_telemetry),
    )
    .await;
}

/// E2B's error shape, which the SDK parses before it looks at the status.
fn api_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (
        status,
        Json(json!({ "code": status.as_u16(), "message": message.to_string() })),
    )
        .into_response()
}

/// An error whose detail stays on the server: a store's or a node's own
/// words can carry a Redis address or a node URL, which no client needs. The
/// detail goes to the log; the client gets the status and a plain message.
pub(crate) fn hidden(status: StatusCode, detail: impl std::fmt::Display) -> Response {
    tracing::warn!(%status, error = %detail, "request failed");
    let message = match status {
        StatusCode::SERVICE_UNAVAILABLE => "the cluster store is unavailable",
        StatusCode::BAD_GATEWAY => "a node did not answer",
        _ => "internal error",
    };
    api_error(status, message)
}

/// A node's URL for `segments`, each one path segment: percent-encoded, so a
/// value that came from a request can never add a segment, climb out of the
/// path with `..`, or reach another route. An empty, `.` or `..` segment is
/// refused outright rather than dropped.
///
/// # Errors
/// A node URL that cannot take a path, or an unusable segment.
pub(crate) fn node_url(base: &str, segments: &[&str]) -> Result<reqwest::Url, &'static str> {
    let mut url = reqwest::Url::parse(base).map_err(|_| "the node's URL is not valid")?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| "the node's URL cannot take a path")?;
        path.pop_if_empty();
        for segment in segments {
            if matches!(*segment, "" | "." | "..") {
                return Err("a path segment is empty or a dot segment");
            }
            path.push(segment);
        }
    }
    Ok(url)
}

/// Whether `path_and_query`, a client's request target about to be repeated to
/// a node verbatim, stays where it says it does. URL parsers resolve `.` and
/// `..` segments, in any percent-encoding, and treat `\` as `/`, so a path
/// that routed here as one thing would reach the node as another.
pub(crate) fn forwards_verbatim(path_and_query: &str) -> bool {
    let path = path_and_query
        .split_once(['?', '#'])
        .map_or(path_and_query, |(path, _)| path);
    path.starts_with('/')
        && !path.bytes().any(|b| b.is_ascii_control() || b == b'\\')
        && path.split('/').all(|segment| !is_dot_segment(segment))
}

/// Whether a path segment is `.` or `..` once percent-decoded.
fn is_dot_segment(segment: &str) -> bool {
    let hex = |b: u8| {
        char::from(b)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    };
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let (b'%', Some(high), Some(low)) = (
            bytes[i],
            bytes.get(i + 1).copied().and_then(hex),
            bytes.get(i + 2).copied().and_then(hex),
        ) {
            decoded.push(high << 4 | low);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    matches!(decoded.as_slice(), b"." | b"..")
}

/// Whether a client's `Authorization` header may be repeated to a node for a
/// request to `path`. Only the volume content API reads one, and it is the
/// volume's own token. Anything else is the caller's credential for *this*
/// control plane -- above all a signed-in member's session bearer
/// (`Bearer hms1.`) -- which a node has no use for and must never be able to
/// replay here. A session token is never repeated, whichever path it is sent to.
pub(crate) fn forwards_authorization(path: &str, value: &[u8]) -> bool {
    let session = value.len() >= crate::sso::SESSION_BEARER_PREFIX.len()
        && value[..crate::sso::SESSION_BEARER_PREFIX.len()]
            .eq_ignore_ascii_case(crate::sso::SESSION_BEARER_PREFIX.as_bytes());
    !session && path.starts_with("/volumecontent/")
}

/// The routes.
pub fn router(control: Arc<ControlPlane>) -> Router {
    let e2b = Router::new()
        .route("/sandbox-names/{name}", get(resolve_sandbox_name))
        .route(
            "/sandboxes/{id}/names/{name}",
            axum::routing::put(assign_sandbox_name),
        )
        .route("/sandboxes", post(create_v1).get(list_v1))
        .route("/v2/sandboxes", post(create_v2).get(list_v2))
        .route("/sandboxes/{id}", get(detail).delete(forward))
        .route("/sandboxes/{id}/connect", post(forward))
        .route("/v2/sandboxes/{id}/connect", post(forward))
        .route("/sandboxes/{id}/timeout", post(forward))
        .route("/sandboxes/{id}/pause", post(forward))
        .route("/sandboxes/{id}/standby", post(forward).get(forward))
        .route("/sandboxes/{id}/resume", post(forward))
        .route("/sandboxes/{id}/resize", post(forward))
        .route("/sandboxes/{id}/fork", post(forward))
        .route("/sandboxes/{id}/owner", post(adopt_owner))
        // Managed API keys; see `key_api`.
        .route(
            "/keys",
            get(key_api::list_keys)
                .post(key_api::create_key)
                .layer(axum::extract::DefaultBodyLimit::max(16384)),
        )
        .route("/keys/{id}", axum::routing::delete(key_api::delete_key))
        .route("/teams/{team}/members", get(key_api::team_members))
        .route(
            "/sandboxes/{id}/private-networks",
            get(get_private_membership)
                .put(update_private_membership)
                .layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route(
            "/sandboxes/{id}/web-sharing",
            get(get_web_sharing)
                .put(update_web_sharing)
                .layer(axum::extract::DefaultBodyLimit::max(65536)),
        )
        .route("/sandboxes/{id}/public-ports", get(list_public_ports))
        .route(
            "/sandboxes/{id}/public-ports/{port}",
            axum::routing::put(reserve_public_port).delete(remove_public_port),
        )
        .route("/sandboxes/{id}/domains", get(list_domains))
        .route(
            "/sandboxes/{id}/domains/{domain}/challenge",
            get(domain_challenge),
        )
        .route(
            "/sandboxes/{id}/domains/{domain}",
            axum::routing::put(bind_domain).delete(unbind_domain),
        )
        .route("/sandboxes/{id}/checkpoints", get(forward).post(forward))
        .route(
            "/sandboxes/{id}/checkpoints/{name}",
            axum::routing::delete(forward),
        )
        .route("/sandboxes/{id}/checkpoints/{name}/restore", post(forward))
        .route("/sandboxes/{id}/checkpoints/{name}/files", get(forward))
        .route("/sandboxes/{id}/checkpoints/{name}/file", get(forward))
        .route("/sandboxes/{id}/checkpoints/{name}/archive", get(forward))
        .route("/sandboxes/{id}/snapshots", post(forward))
        .route("/sandboxes/metrics", get(sandboxes_metrics))
        .route("/sandboxes/{id}/metrics", get(forward))
        .route("/sandboxes/{id}/logs", get(forward))
        .route("/v2/sandboxes/{id}/logs", get(forward))
        .route("/snapshots", get(snapshots))
        .route("/templates/{id}", axum::routing::delete(delete_template))
        .route("/templates/{id}/shares", get(template_shares))
        .route(
            "/templates/{id}/shares/{team}",
            axum::routing::put(share_template).delete(share_template),
        )
        .route("/v3/templates", post(to_builder))
        .route("/templates/{id}/files/{hash}", get(to_builder))
        .route("/v2/templates/{id}/builds/{build}", post(to_builder))
        .route("/templates/{id}/builds/{build}/status", get(to_builder))
        .route("/templates/aliases/{alias}", get(template_alias))
        .merge(crate::events::router(Arc::clone(&control.store)))
        .merge(crate::environments::router(Arc::clone(&control.store)))
        .merge(crate::team_telemetry::router(
            Arc::clone(&control.store),
            Arc::clone(&control.team_telemetry),
        ))
        .route("/volumes", get(list_volumes).post(to_volume_node))
        .route("/volumes/{id}", get(to_volume_node).delete(to_volume_node))
        .route("/volumes/{id}/token", post(to_volume_node))
        .route("/machines", get(list_machines).post(create_machine))
        .route(
            "/machines/{name}",
            get(to_machine_node)
                .delete(to_machine_node)
                .patch(to_machine_node),
        )
        .route("/machines/{name}/exec", post(to_machine_node))
        .route("/machines/{name}/exec/stream", post(machine_exec_stream))
        .route("/machines/{name}/processes", get(to_machine_node))
        .route(
            "/machines/{name}/runs",
            get(to_machine_node).post(to_machine_node),
        )
        .route("/machines/{name}/runs/{runID}", get(to_machine_node))
        .route("/machines/{name}/runs/{runID}/stdin", post(to_machine_node))
        .route(
            "/machines/{name}/runs/{runID}/signal",
            post(to_machine_node),
        )
        .route(
            "/machines/{name}/prompts",
            get(to_machine_node).post(to_machine_node),
        )
        .route("/machines/{name}/prompts/{promptID}", get(to_machine_node))
        .route(
            "/machines/{name}/prompts/{promptID}/interrupt",
            post(to_machine_node),
        )
        .route(
            "/machines/{name}/files",
            get(to_machine_node).put(to_machine_node),
        )
        .route(
            "/machines/{name}/ports",
            get(to_machine_node).post(to_machine_node),
        )
        .route(
            "/machines/{name}/snapshots",
            get(to_machine_node).post(to_machine_node),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}",
            get(to_machine_node).delete(to_machine_node),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/restore",
            post(to_machine_node),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/disk",
            get(to_machine_node),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/files",
            get(to_machine_node),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/file",
            get(to_machine_node),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/archive",
            get(to_machine_node),
        )
        .route(
            "/machines/{name}/ports/{hostPort}",
            axum::routing::delete(to_machine_node),
        )
        .route(
            "/machines/{name}/ports/{hostPort}/reverse",
            get(machine_reverse_tunnel),
        )
        .route(
            "/machines/{name}/console",
            get(to_machine_node).post(to_machine_node),
        )
        .route("/machines/{name}/network/decisions", get(to_machine_node))
        .route("/machines/{name}/{action}", post(to_machine_node))
        .route("/sandboxes/{id}/refreshes", post(forward))
        // The node serves only `PUT` here; any other method it would answer 405
        // with an empty body, which `forward` labels JSON.
        .route(
            "/sandboxes/{id}/network",
            axum::routing::put(forward).fallback(network_method_not_allowed),
        )
        .route("/sandboxes/{id}/network/decisions", get(forward))
        .route("/sandboxes/{id}/exec", post(forward))
        .route("/sandboxes/{id}/commands", get(forward))
        .route("/sandboxes/{id}/commands/{n}", get(forward))
        .route("/sandboxes/{id}/processes", get(forward))
        .route("/sandboxes/{id}/ports/{port}/tcp", get(tcp_tunnel))
        .route("/sandboxes/{id}/ports/{port}/reverse", get(reverse_tunnel))
        .route("/sandboxes/{id}/ports/{port}/udp", get(udp_tunnel))
        .route("/sandboxes/{id}/ports/{port}/udp6", get(udp_tunnel_ipv6))
        .route("/cluster/nodes", get(cluster_nodes))
        .route(
            "/cluster/nodes/{node}/registrations/pending",
            get(pending_on_node),
        )
        .route(
            "/cluster/nodes/{node}/sandboxes/{id}/registration/reconcile",
            post(reconcile_on_node),
        )
        .route("/templates", get(templates).post(build_templates))
        .route("/cluster/events", get(cluster_events))
        // Daytona's API, 0.x under /api and 2.x under /api/v2: see daytona_api.
        .merge(daytona_api::router())
        .route_layer(axum::middleware::from_fn_with_state(
            Arc::clone(&control),
            require_api_key,
        ))
        // Before the key check: the Daytona SDKs send their key as a bearer.
        .route_layer(axum::middleware::from_fn(daytona_api::bearer_as_key));
    Router::new()
        .route("/health", get(health))
        // Outside the key, like /health: a scraper holds no API key, and
        // counts are all this says.
        .route("/metrics", get(metrics))
        // Public, like any OIDC issuer's: what a cloud verifying a
        // sandbox's workload token fetches.
        .route("/.well-known/jwks.json", get(jwks))
        .route(
            "/.well-known/openid-configuration",
            get(openid_configuration),
        )
        .route("/ui", get(ui))
        // Signing in: outside the key check, since these are how a person
        // without a key gets a session.
        .route("/auth/login", get(crate::sso_login::login))
        .route("/auth/callback", get(crate::sso_login::callback))
        .route("/auth/session", get(crate::sso_login::session))
        .route("/auth/guest", get(crate::sso_guest::guest))
        .route(
            "/auth/logout",
            axum::routing::post(crate::sso_login::logout),
        )
        .route(
            "/auth/cli-token",
            axum::routing::post(crate::sso_login::cli_token),
        )
        // Without the key: the SDK sends none with an upload. The node
        // checks the token its authenticated link carried.
        .route(
            "/templates/{id}/files/{hash}",
            axum::routing::put(to_builder),
        )
        // Volume content: each volume's bearer token, which its node checks.
        .route("/volumecontent/{id}/file", any(to_volume_node))
        .route("/volumecontent/{id}/dir", any(to_volume_node))
        .route("/volumecontent/{id}/path", any(to_volume_node))
        // Daytona 0.x S3-compatible build context uploads: authenticated by
        // short-lived `x-amz-security-token` grants issued by `push-access`.
        .merge(daytona_api::public_router())
        .merge(e2b)
        .fallback(|uri: axum::http::Uri| async move {
            api_error(StatusCode::NOT_FOUND, format!("no route {uri}"))
        })
        .with_state(control)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DomainPort {
    port: u16,
    #[serde(default)]
    challenge_expires_at: Option<u64>,
}

async fn domain_challenge(
    State(control): State<Arc<ControlPlane>>,
    Path((id, domain)): Path<(String, String)>,
) -> Response {
    let domain = match DomainName::parse(&domain) {
        Ok(domain) => domain,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    match control.store.sandbox(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "sandbox does not exist"),
        Err(e) => return hidden(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
    let policy = control.domain_verification.read().clone();
    let Some(policy) = policy else {
        return api_error(
            StatusCode::NOT_IMPLEMENTED,
            "DNS ownership verification is not configured",
        );
    };
    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(now) => now.as_secs(),
        Err(_) => return api_error(StatusCode::SERVICE_UNAVAILABLE, "system clock is invalid"),
    };
    match policy.challenge(&domain, &id, now) {
        Ok(challenge) => Json(challenge).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PrivateMembershipRequest {
    expected_revision: Option<String>,
    revision: String,
    tags: Vec<crate::private_networks::NetworkTag>,
}
// Handlers answer with a Response; see events.rs for the same allowance.
#[allow(clippy::result_large_err)]
fn private_membership_context(
    principal: &CreatorPrincipal,
    id: &str,
) -> Result<crate::ownership::OwnerId, Response> {
    let owner = principal.0.clone().ok_or_else(|| {
        api_error(
            StatusCode::FORBIDDEN,
            "configured creator identity required",
        )
    })?;
    crate::ports::validate_request(id, 1, owner.as_str())
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "invalid sandbox ID"))?;
    Ok(owner)
}
fn private_membership_json(
    state: Option<&crate::private_networks::NetworkMembershipState>,
) -> Value {
    let tags: Vec<_> = state
        .and_then(|state| state.membership())
        .map(|member| member.tags().iter().map(|tag| tag.as_str()).collect())
        .unwrap_or_default();
    json!({"revision":state.map(|state|state.revision()),"tags":tags})
}
// Handlers answer with a Response; see events.rs for the same allowance.
#[allow(clippy::result_large_err)]
async fn private_membership_store<T>(
    future: impl std::future::Future<Output = crate::store::Result<T>>,
) -> Result<T, Response> {
    match tokio::time::timeout(Duration::from_secs(5), future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "private membership store unavailable; read current state before retrying",
        )),
        Err(_) => Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "private membership outcome uncertain; retry the exact revision and request",
        )),
    }
}
async fn get_private_membership(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Path(id): Path<String>,
) -> Response {
    use crate::private_networks::MembershipAccess;
    let owner = match private_membership_context(&principal, &id) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    match private_membership_store(control.store.private_membership(&id, &owner)).await {
        Ok(MembershipAccess::Granted(state)) => {
            Json(private_membership_json(state.as_ref())).into_response()
        }
        Ok(MembershipAccess::OwnerConflict) => api_error(
            StatusCode::FORBIDDEN,
            "sandbox belongs to a different or unassigned creator",
        ),
        Ok(MembershipAccess::SandboxMissing) => {
            api_error(StatusCode::NOT_FOUND, "sandbox does not exist")
        }
        Err(response) => response,
    }
}
async fn update_private_membership(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Path(id): Path<String>,
    Json(body): Json<PrivateMembershipRequest>,
) -> Response {
    use crate::private_networks::{MembershipChange, NetworkMembershipState};
    let owner = match private_membership_context(&principal, &id) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    if body.expected_revision.as_ref().is_some_and(|revision| {
        !uuid::Uuid::parse_str(revision)
            .is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == *revision)
    }) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid expected membership revision",
        );
    }
    let record = match private_membership_store(control.store.sandbox(&id)).await {
        Ok(Some(record)) if record.sandbox_id != id => {
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "sandbox identity mismatch")
        }
        Ok(Some(record)) if record.owner_id.as_ref() == Some(&owner) => record,
        Ok(Some(_)) => {
            return api_error(
                StatusCode::FORBIDDEN,
                "sandbox belongs to a different or unassigned creator",
            )
        }
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "sandbox does not exist"),
        Err(response) => return response,
    };
    let tags = if body.tags.is_empty() {
        None
    } else {
        Some(body.tags)
    };
    let next = match NetworkMembershipState::with_revision(&record, tags, &body.revision) {
        Ok(next) => next,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, error),
    };
    match private_membership_store(
        control
            .store
            .compare_private_membership(body.expected_revision.as_deref(), &next),
    )
    .await
    {
        Ok(MembershipChange::Applied) => Json(private_membership_json(Some(&next))).into_response(),
        Ok(MembershipChange::RevisionConflict | MembershipChange::RecordChanged) => api_error(
            StatusCode::CONFLICT,
            "membership revision or sandbox incarnation changed; read current state",
        ),
        Ok(MembershipChange::OwnerConflict) => api_error(
            StatusCode::FORBIDDEN,
            "sandbox belongs to a different or unassigned creator",
        ),
        Ok(MembershipChange::SandboxMissing) => {
            api_error(StatusCode::NOT_FOUND, "sandbox does not exist")
        }
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WebSharingRequest {
    expected_revision: Option<String>,
    revision: String,
    grants: Vec<crate::web_sharing::WebGrant>,
}
// Handlers answer with a Response; see events.rs for the same allowance.
#[allow(clippy::result_large_err)]
fn web_sharing_context(
    principal: &CreatorPrincipal,
    id: &str,
) -> Result<crate::ownership::OwnerId, Response> {
    let owner = principal.0.clone().ok_or_else(|| {
        api_error(
            StatusCode::FORBIDDEN,
            "configured creator identity required",
        )
    })?;
    crate::ports::validate_request(id, 1, owner.as_str())
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "invalid sandbox ID"))?;
    Ok(owner)
}
fn web_sharing_json(state: Option<&crate::web_sharing::WebSharingState>) -> Value {
    json!({"revision":state.map(|state|state.revision()),
        "grants":state.map(|state|state.grants()).unwrap_or_default()})
}
// Handlers answer with a Response; see events.rs for the same allowance.
#[allow(clippy::result_large_err)]
async fn web_sharing_store<T>(
    future: impl std::future::Future<Output = crate::store::Result<T>>,
) -> Result<T, Response> {
    match tokio::time::timeout(Duration::from_secs(5), future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "web sharing store unavailable; read current state before retrying",
        )),
        Err(_) => Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "web sharing outcome uncertain; retry the exact revision and request",
        )),
    }
}
async fn get_web_sharing(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Path(id): Path<String>,
) -> Response {
    use crate::web_sharing::SharingAccess;
    let owner = match web_sharing_context(&principal, &id) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    match web_sharing_store(control.store.web_sharing(&id, &owner)).await {
        Ok(SharingAccess::Granted(state)) => Json(web_sharing_json(state.as_ref())).into_response(),
        Ok(SharingAccess::OwnerConflict) => api_error(
            StatusCode::FORBIDDEN,
            "sandbox belongs to a different or unassigned creator",
        ),
        Ok(SharingAccess::SandboxMissing) => {
            api_error(StatusCode::NOT_FOUND, "sandbox does not exist")
        }
        Err(response) => response,
    }
}
async fn update_web_sharing(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Path(id): Path<String>,
    Json(body): Json<WebSharingRequest>,
) -> Response {
    use crate::web_sharing::{SharingChange, WebSharingState};
    let owner = match web_sharing_context(&principal, &id) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    if body.expected_revision.as_ref().is_some_and(|revision| {
        !uuid::Uuid::parse_str(revision)
            .is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == *revision)
    }) {
        return api_error(StatusCode::BAD_REQUEST, "invalid expected sharing revision");
    }
    let record = match web_sharing_store(control.store.sandbox(&id)).await {
        Ok(Some(record)) if record.sandbox_id != id => {
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "sandbox identity mismatch")
        }
        Ok(Some(record)) if record.owner_id.as_ref() == Some(&owner) => record,
        Ok(Some(_)) => {
            return api_error(
                StatusCode::FORBIDDEN,
                "sandbox belongs to a different or unassigned creator",
            )
        }
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "sandbox does not exist"),
        Err(response) => return response,
    };
    let next = match WebSharingState::with_revision(&record, body.grants, &body.revision) {
        Ok(next) => next,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, error),
    };
    match web_sharing_store(
        control
            .store
            .compare_web_sharing(body.expected_revision.as_deref(), &next),
    )
    .await
    {
        Ok(SharingChange::Applied) => Json(web_sharing_json(Some(&next))).into_response(),
        Ok(SharingChange::RevisionConflict | SharingChange::RecordChanged) => api_error(
            StatusCode::CONFLICT,
            "sharing revision or sandbox incarnation changed; read current state",
        ),
        Ok(SharingChange::OwnerConflict) => api_error(
            StatusCode::FORBIDDEN,
            "sandbox belongs to a different or unassigned creator",
        ),
        Ok(SharingChange::SandboxMissing) => {
            api_error(StatusCode::NOT_FOUND, "sandbox does not exist")
        }
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicPortRequest {
    #[serde(default = "default_public_protocol")]
    protocol: crate::ports::PortProtocol,
}
fn default_public_protocol() -> crate::ports::PortProtocol {
    crate::ports::PortProtocol::Tcp
}
fn public_port_json(row: &crate::ports::PortAllocation) -> Value {
    json!({"machinePort":row.machine_port(),"publicPort":row.public_port(),"protocol":row.protocol()})
}
// Handlers answer with a Response; see events.rs for the same allowance.
#[allow(clippy::result_large_err)]
fn public_port_context(
    control: &ControlPlane,
    principal: &CreatorPrincipal,
    id: &str,
    port: u16,
) -> Result<(crate::ownership::OwnerId, crate::ports::PublicPortRange), Response> {
    let owner = principal.0.clone().ok_or_else(|| {
        api_error(
            StatusCode::FORBIDDEN,
            "configured creator identity required",
        )
    })?;
    crate::ports::validate_request(id, port, owner.as_str()).map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid sandbox or destination port",
        )
    })?;
    let range = (*control.native_port_range.read()).ok_or_else(|| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "public port management is not enabled",
        )
    })?;
    Ok((owner, range))
}
// Handlers answer with a Response; see events.rs for the same allowance.
#[allow(clippy::result_large_err)]
async fn public_port_store<T>(
    future: impl std::future::Future<Output = crate::store::Result<T>>,
) -> Result<T, Response> {
    match tokio::time::timeout(Duration::from_secs(5), future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "public port store unavailable",
        )),
        Err(_) => Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "public port operation timed out; outcome may be committed; retry the same request",
        )),
    }
}
async fn reserve_public_port(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Path((id, port)): Path<(String, u16)>,
    Json(body): Json<PublicPortRequest>,
) -> Response {
    use crate::ports::PortClaim;
    let (owner, range) = match public_port_context(&control, &principal, &id, port) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match public_port_store(control.store.claim_owned_port(
        &id,
        port,
        owner.as_str(),
        body.protocol,
        range,
    ))
    .await
    {
        Ok(PortClaim::Allocated(row)) => {
            (StatusCode::ACCEPTED, Json(public_port_json(&row))).into_response()
        }
        Ok(PortClaim::OwnerConflict) => api_error(
            StatusCode::FORBIDDEN,
            "sandbox belongs to a different or unassigned creator",
        ),
        Ok(PortClaim::SandboxMissing) => api_error(StatusCode::NOT_FOUND, "sandbox does not exist"),
        Ok(PortClaim::LimitReached) => {
            api_error(StatusCode::CONFLICT, "sandbox public port limit reached")
        }
        Ok(PortClaim::PoolExhausted) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "public port pool exhausted",
        ),
        Err(response) => response,
    }
}
async fn list_public_ports(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Path(id): Path<String>,
) -> Response {
    use crate::ports::OwnedPortAccess;
    let (owner, _) = match public_port_context(&control, &principal, &id, 1) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match public_port_store(control.store.owned_ports(&id, owner.as_str())).await {
        Ok(OwnedPortAccess::Granted(rows)) => {
            Json(rows.iter().map(public_port_json).collect::<Vec<_>>()).into_response()
        }
        Ok(OwnedPortAccess::OwnerConflict) => api_error(
            StatusCode::FORBIDDEN,
            "sandbox belongs to a different or unassigned creator",
        ),
        Ok(OwnedPortAccess::SandboxMissing) => {
            api_error(StatusCode::NOT_FOUND, "sandbox does not exist")
        }
        Err(response) => response,
    }
}
async fn remove_public_port(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Path((id, port)): Path<(String, u16)>,
) -> Response {
    use crate::ports::OwnedPortAccess;
    let (owner, _) = match public_port_context(&control, &principal, &id, port) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match public_port_store(control.store.delete_owned_port(&id, port, owner.as_str())).await {
        Ok(OwnedPortAccess::Granted(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(OwnedPortAccess::Granted(false)) => api_error(
            StatusCode::NOT_FOUND,
            "public port reservation does not exist",
        ),
        Ok(OwnedPortAccess::OwnerConflict) => api_error(
            StatusCode::FORBIDDEN,
            "sandbox belongs to a different or unassigned creator",
        ),
        Ok(OwnedPortAccess::SandboxMissing) => {
            api_error(StatusCode::NOT_FOUND, "sandbox does not exist")
        }
        Err(response) => response,
    }
}

async fn list_domains(
    State(control): State<Arc<ControlPlane>>,
    Path(id): Path<String>,
) -> Response {
    match control.store.sandbox(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "sandbox does not exist"),
        Err(e) => return hidden(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
    match control.store.domains(&id).await {
        Ok(bindings) => Json(bindings).into_response(),
        Err(e) => hidden(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn bind_domain(
    State(control): State<Arc<ControlPlane>>,
    Path((id, domain)): Path<(String, String)>,
    Json(body): Json<DomainPort>,
) -> Response {
    let binding = match DomainBinding::new(&domain, &id, body.port) {
        Ok(binding) => binding,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    let policy = control.domain_verification.read().clone();
    if let Some(policy) = policy {
        match control.store.sandbox(&id).await {
            Ok(Some(_)) => {}
            Ok(None) => return api_error(StatusCode::NOT_FOUND, "sandbox does not exist"),
            Err(e) => return hidden(StatusCode::INTERNAL_SERVER_ERROR, e),
        }
        let Some(expires) = body.challenge_expires_at else {
            return api_error(
                StatusCode::PRECONDITION_REQUIRED,
                "DNS ownership challenge is required",
            );
        };
        if let Err(e) = policy.verify(binding.domain(), &id, expires).await {
            let status = match e {
                crate::domain_verification::VerificationError::InvalidProof(_) => {
                    StatusCode::FORBIDDEN
                }
                crate::domain_verification::VerificationError::Unavailable(_) => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            };
            return match e {
                crate::domain_verification::VerificationError::Unavailable(_) => hidden(status, e),
                crate::domain_verification::VerificationError::InvalidProof(_) => {
                    api_error(status, e)
                }
            };
        }
    }
    match control.store.claim_domain(&binding).await {
        Ok(DomainClaim::Claimed) => Json(binding).into_response(),
        Ok(DomainClaim::Conflict) => api_error(
            StatusCode::CONFLICT,
            "domain is already bound to another sandbox",
        ),
        Ok(DomainClaim::SandboxMissing) => {
            api_error(StatusCode::NOT_FOUND, "sandbox does not exist")
        }
        Err(e) => hidden(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn unbind_domain(
    State(control): State<Arc<ControlPlane>>,
    Path((id, domain)): Path<(String, String)>,
) -> Response {
    let domain = match DomainName::parse(&domain) {
        Ok(domain) => domain,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    match control.store.delete_domain(&domain, &id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error(
            StatusCode::NOT_FOUND,
            "domain binding does not exist for this sandbox",
        ),
        Err(e) => hidden(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn assign_sandbox_name(
    State(control): State<Arc<ControlPlane>>,
    Path((id, raw_name)): Path<(String, String)>,
) -> Response {
    use crate::names::{NameReservation, SandboxName};
    let name = match SandboxName::parse(&raw_name) {
        Ok(name) => name,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, error),
    };
    match control.store.sandbox(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "sandbox is missing"),
        Err(_) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "sandbox lookup unavailable",
            )
        }
    }
    match control.store.sandboxes().await {
        Ok(records)
            if records.iter().any(|record| {
                record.sandbox_id != id
                    && record
                        .metadata
                        .get("ih.name")
                        .is_some_and(|value| value == name.as_str())
            }) =>
        {
            return api_error(
                StatusCode::CONFLICT,
                "name conflicts with legacy sandbox metadata",
            );
        }
        Ok(_) => {}
        Err(_) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "legacy name lookup unavailable",
            )
        }
    }
    let reservation = NameReservation::pending(name.clone());
    match control.store.reserve_name(&reservation).await {
        Ok(true) => {}
        Ok(false) => {
            return match control.store.name_reservation(&name).await {
                Ok(Some(existing))
                    if existing.name() == &name && existing.sandbox_id() == Some(id.as_str()) =>
                {
                    Json(json!({"name":name.as_str(),"sandboxID":id})).into_response()
                }
                Ok(_) => api_error(
                    StatusCode::CONFLICT,
                    "name is owned or requires reconciliation",
                ),
                Err(_) => api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "name ownership lookup unavailable",
                ),
            };
        }
        Err(_) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "name reservation unavailable",
            )
        }
    }
    match control
        .store
        .bind_name(&name, reservation.operation_token(), &id)
        .await
    {
        Ok(true) => Json(json!({"name":name.as_str(),"sandboxID":id})).into_response(),
        Ok(false) => {
            // A false atomic bind did not assign ownership. Conditional release
            // cannot remove a binding if another operation has since completed it.
            match control
                .store
                .release_pending_name(&name, reservation.operation_token())
                .await
            {
                Ok(_) => api_error(StatusCode::CONFLICT, "sandbox or name ownership changed"),
                Err(_) => api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "name reconciliation required",
                ),
            }
        }
        // A failed store call has unknown commit outcome; retain ownership.
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "name reconciliation required",
        ),
    }
}

async fn resolve_sandbox_name(
    State(control): State<Arc<ControlPlane>>,
    Extension(access): Extension<SandboxAccess>,
    Path(name): Path<String>,
) -> Response {
    let name = match crate::names::SandboxName::parse(&name) {
        Ok(name) => name,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, error),
    };
    let reservation = match control.store.name_reservation(&name).await {
        Ok(Some(reservation)) if reservation.name() == &name => reservation,
        Ok(Some(_)) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "name ownership record mismatch",
            )
        }
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "name is not reserved"),
        Err(_) => return api_error(StatusCode::SERVICE_UNAVAILABLE, "name lookup unavailable"),
    };
    let Some(id) = reservation.sandbox_id() else {
        return api_error(
            StatusCode::CONFLICT,
            "name creation outcome requires reconciliation",
        );
    };
    // Legacy metadata is still writable until creation migration is enforced.
    // Refuse observed ambiguity rather than hiding it behind a reservation.
    match control.store.sandboxes().await {
        Ok(records)
            if records.iter().any(|record| {
                record.sandbox_id != id
                    && record
                        .metadata
                        .get("ih.name")
                        .is_some_and(|value| value == name.as_str())
            }) =>
        {
            return api_error(
                StatusCode::CONFLICT,
                "name conflicts with legacy sandbox metadata",
            );
        }
        Ok(_) => {}
        Err(_) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "legacy name lookup unavailable",
            )
        }
    }
    match control.store.sandbox(id).await {
        Ok(Some(record)) if access.allows(&record) => {
            Json(json!({"name": name.as_str(), "sandboxID": id})).into_response()
        }
        Ok(Some(_)) => api_error(StatusCode::FORBIDDEN, "sandbox owner required"),
        Ok(None) => api_error(StatusCode::NOT_FOUND, "named sandbox is missing"),
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "named sandbox lookup unavailable",
        ),
    }
}

#[derive(Clone)]
struct CreatorPrincipal(Option<crate::ownership::OwnerId>);
/// The creating key's team, recorded on what it creates.
#[derive(Clone)]
struct CreatorTeam(Option<crate::ownership::TeamId>);
/// Which sandboxes a caller may reach.
#[derive(Clone)]
enum SandboxAccess {
    /// Every sandbox: an administrator, or a deployment without owners.
    All,
    /// Only those it created: a key with a principal and no team.
    Owner(crate::ownership::OwnerId),
    /// Every sandbox in its team, whoever created it.
    Team(crate::ownership::TeamId),
}
impl SandboxAccess {
    fn allows(&self, record: &SandboxRecord) -> bool {
        match self {
            Self::All => true,
            Self::Owner(owner) => record.owner_id.as_ref() == Some(owner),
            Self::Team(team) => record.team_id.as_ref() == Some(team),
        }
    }
}

/// Routes a team key may not use until their resources are partitioned by
/// team: each would read or write a namespace every tenant shares.
fn shared_across_teams(route: &str, method: &axum::http::Method) -> bool {
    use axum::http::Method;
    match route {
        "/templates" => *method != Method::GET && *method != Method::HEAD,
        // A team deletes its own snapshots; see `delete_template`.
        "/templates/{id}" => *method != Method::DELETE,
        // A team shares its own snapshot with another; see `share_template`.
        _ if route.starts_with("/templates/{id}/shares") => false,
        "/cluster/events" => true,
        _ => ["/templates/{id}/", "/v2/templates", "/v3/templates"]
            .iter()
            .any(|prefix| route.starts_with(prefix)),
    }
}
#[derive(Clone, Copy)]
struct AdministratorContext(bool);
/// The caller is a team administrator: owner adoption on its own team's
/// sandboxes, and nothing else an administrator does.
#[derive(Clone, Copy)]
struct TeamAdminContext(bool);

fn audit_event(mut event: Value) -> Value {
    if event["sandbox_ref"].is_null() {
        event.as_object_mut().unwrap().remove("sandbox_ref");
    }
    event
}

async fn require_api_key(
    State(control): State<Arc<ControlPlane>>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let request_id = uuid::Uuid::new_v4();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unknown", MatchedPath::as_str)
        .to_owned();
    let method = match request.method().as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "PATCH" => "PATCH",
        "OPTIONS" => "OPTIONS",
        "CONNECT" => "CONNECT",
        "TRACE" => "TRACE",
        _ => "OTHER",
    };
    // A session -- a bearer token, or the cookie a browser sends by itself --
    // is tried before a key. A cookie may only change something when the
    // request came from this control plane's own pages: sandbox pages are on
    // the same site, and SameSite=Lax still sends it with their POSTs.
    let sso = control.sso();
    let session = sso.as_ref().and_then(|sso| {
        let (token, from_cookie) = crate::sso_login::session_token(request.headers())?;
        Some((sso.member_for(token), from_cookie))
    });
    let (kind, key_id, mut rejection, principal, team, administrator, team_admin, caller_policy) =
        if let Some((member, from_cookie)) = session {
            match member {
                Some((member, expires_at)) => {
                    let policy = crate::keys::ApiKeyPolicy::for_member(&member, expires_at);
                    let origin = sso.as_ref().map_or("", |sso| sso.origin());
                    let rejection = if from_cookie
                        && !crate::sso_login::same_origin(
                            request.method(),
                            request.headers(),
                            origin,
                        ) {
                        Some(api_error(
                        StatusCode::FORBIDDEN,
                        "a change made with the session cookie must come from this control plane's own pages",
                    ))
                    } else if !policy.permits(request.method(), request.uri().path()) {
                        Some(api_error(
                            StatusCode::FORBIDDEN,
                            "this member's scopes do not permit this operation",
                        ))
                    } else {
                        None
                    };
                    let key_id = {
                        use sha2::{Digest, Sha256};
                        Sha256::digest(member.email.as_bytes())[..8]
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>()
                    };
                    let administrator = rejection.is_none() && policy.is_administrator();
                    let team_admin = rejection.is_none() && policy.is_team_admin();
                    (
                        "session",
                        key_id,
                        rejection,
                        policy.principal_id().cloned(),
                        policy.team_id().cloned(),
                        administrator,
                        team_admin,
                        Some(policy),
                    )
                }
                None => (
                    "session",
                    "invalid".into(),
                    Some(api_error(
                        StatusCode::UNAUTHORIZED,
                        "the session has expired, is not valid, or its member was removed",
                    )),
                    None,
                    None,
                    false,
                    false,
                    None,
                ),
            }
        } else {
            // The policy file first, exactly as before. The guard is dropped
            // before the store is asked anything.
            let (mut kind, mut key_id, mut rejection, mut matched) = {
                let policies = control.api_keys.read();
                let (kind, key_id, rejection) = authorize(&control.config, &policies, &request);
                let matched = (kind == "scoped" && rejection.is_none())
                    .then(|| {
                        use sha2::{Digest, Sha256};
                        let digest = Sha256::digest(
                            request
                                .headers()
                                .get("x-api-key")
                                .map(HeaderValue::as_bytes)
                                .unwrap_or_default(),
                        )
                        .into();
                        policies
                            .iter()
                            .find(|policy| policy.has_digest(&digest))
                            .cloned()
                    })
                    .flatten();
                (kind, key_id, rejection, matched)
            };
            // A key no policy and not the legacy admin names may be a managed
            // one: looked up in the store on this request, never cached, so a
            // revocation holds on the next request on every control plane. An
            // expired file key was answered above and is never looked up.
            let sent = request
                .headers()
                .get("x-api-key")
                .map(|value| value.as_bytes().to_vec())
                .unwrap_or_default();
            if !sent.is_empty() && matches!(kind, "unauthenticated" | "anonymous") {
                match key_api::authenticate(&control, &sent, chrono::Utc::now().timestamp()).await {
                    key_api::Managed::Unknown => {}
                    key_api::Managed::Valid(policy, id) => {
                        kind = "managed";
                        key_id = id;
                        rejection = if policy.permits(request.method(), request.uri().path()) {
                            None
                        } else {
                            Some(api_error(
                                StatusCode::FORBIDDEN,
                                "API key scope does not permit this operation",
                            ))
                        };
                        matched = Some(*policy);
                    }
                    key_api::Managed::Expired => {
                        use sha2::{Digest, Sha256};
                        kind = "expired";
                        key_id = Sha256::digest(&sent)[..8]
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect();
                        rejection = Some(api_error(
                            StatusCode::UNAUTHORIZED,
                            "missing, expired or wrong X-API-Key",
                        ));
                    }
                    key_api::Managed::Unavailable => {
                        kind = "store_error";
                        key_id = "none".into();
                        rejection = Some(api_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "the key store is unavailable; the key could not be checked",
                        ));
                    }
                }
            }
            let principal = matched.as_ref().and_then(|p| p.principal_id()).cloned();
            let team = matched.as_ref().and_then(|p| p.team_id()).cloned();
            let administrator = rejection.is_none()
                && (kind == "legacy_admin"
                    || matched.as_ref().is_some_and(|p| p.is_administrator()));
            let team_admin =
                rejection.is_none() && matched.as_ref().is_some_and(|p| p.is_team_admin());
            let caller_policy = matched.filter(|_| rejection.is_none());
            // With sign-on configured nobody is anonymous, keys or no keys.
            let rejection = if sso.is_some() && kind == "anonymous" && rejection.is_none() {
                Some(api_error(
                    StatusCode::UNAUTHORIZED,
                    "sign in at /auth/login, or send an X-API-Key",
                ))
            } else {
                rejection
            };
            (
                kind,
                key_id,
                rejection,
                principal,
                team,
                administrator,
                team_admin,
                caller_policy,
            )
        };
    // Who is calling, for key management; before `principal` is replaced
    // below by a sandbox's owner.
    let key_caller = key_api::KeyCaller::new(
        kind,
        &key_id,
        principal.as_ref(),
        administrator,
        team_admin,
        caller_policy.as_ref(),
    );
    // Authentication supplies this context. A client cannot choose its owner
    // or its team.
    request.headers_mut().remove(crate::ownership::OWNER_HEADER);
    request.headers_mut().remove(crate::ownership::TEAM_HEADER);
    let access = match (administrator, &team, &principal) {
        (true, _, _) => SandboxAccess::All,
        (false, Some(team), _) => SandboxAccess::Team(team.clone()),
        (false, None, Some(owner)) => SandboxAccess::Owner(owner.clone()),
        (false, None, None) => SandboxAccess::All,
    };
    if rejection.is_none()
        && matches!(access, SandboxAccess::Team(_))
        && shared_across_teams(&route, request.method())
    {
        rejection = Some(api_error(
            StatusCode::FORBIDDEN,
            "this resource is shared by every team and is not available to team keys",
        ));
    }
    // A key with a principal and no team is a team of one: everything it
    // creates outside sandboxes is recorded under that scope, and everything
    // it reads is filtered to it, by the same checks that fence teams. The
    // label is reserved, so no real team can be mistaken for a principal.
    if rejection.is_none()
        && team
            .as_ref()
            .is_some_and(crate::ownership::TeamId::is_personal)
    {
        rejection = Some(api_error(
            StatusCode::FORBIDDEN,
            "this team label is reserved for principals",
        ));
    }
    let team = match (&team, &principal) {
        (None, Some(owner)) if !administrator => Some(crate::ownership::TeamId::personal(owner)),
        _ => team.clone(),
    };
    // The event log lists every principal's and team's events at once, and
    // is filtered by none of them.
    if rejection.is_none()
        && route == "/cluster/events"
        && team
            .as_ref()
            .is_some_and(crate::ownership::TeamId::is_personal)
    {
        rejection = Some(api_error(
            StatusCode::FORBIDDEN,
            "the cluster event log is not available to a key without a team",
        ));
    }
    // A teammate acts on a sandbox as its creator, which is who the store's
    // own ownership checks (ports, sharing, private networks) are written
    // for: authorization is the team check below, and those checks still
    // fence an ownership change mid-request.
    let mut acting_owner = None;
    if rejection.is_none()
        && !matches!(access, SandboxAccess::All)
        && (route.starts_with("/sandboxes/{id}")
            || route.starts_with("/v2/sandboxes/{id}")
            || route == "/events/sandboxes/{id}")
    {
        use axum::extract::FromRequestParts;
        let (mut parts, body) = request.into_parts();
        let id = Path::<HashMap<String, String>>::from_request_parts(&mut parts, &())
            .await
            .ok()
            .and_then(|Path(params)| params.get("id").cloned());
        request = Request::from_parts(parts, body);
        rejection = match id {
            Some(id) if crate::ports::validate_request(&id, 1, "access").is_ok() => {
                match tokio::time::timeout(Duration::from_secs(5), control.store.sandbox(&id)).await
                {
                    Ok(Ok(Some(record))) if record.sandbox_id != id => Some(api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "sandbox ownership lookup unavailable",
                    )),
                    Ok(Ok(Some(record))) if access.allows(&record) => {
                        acting_owner = Some(record.owner_id);
                        None
                    }
                    Ok(Ok(Some(_))) => {
                        Some(api_error(StatusCode::FORBIDDEN, "sandbox owner required"))
                    }
                    Ok(Ok(None)) => {
                        Some(api_error(StatusCode::NOT_FOUND, "sandbox does not exist"))
                    }
                    _ => Some(api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "sandbox ownership lookup unavailable",
                    )),
                }
            }
            _ => Some(api_error(StatusCode::BAD_REQUEST, "invalid sandbox ID")),
        };
    }
    let principal = match (&access, acting_owner) {
        (SandboxAccess::Team(_), Some(owner)) => owner,
        _ => principal,
    };
    request.extensions_mut().insert(access);
    request.extensions_mut().insert(CreatorPrincipal(principal));
    request
        .extensions_mut()
        .insert(crate::ownership::RequestTeam(team.clone()));
    request.extensions_mut().insert(CreatorTeam(team));
    request
        .extensions_mut()
        .insert(AdministratorContext(administrator));
    request
        .extensions_mut()
        .insert(TeamAdminContext(team_admin));
    request.extensions_mut().insert(key_caller);
    let allowed = rejection.is_none();
    let sandbox_ref = if let Some(audit) = &control.config.access_audit {
        if audit.resource_attribution_enabled()
            && (route.starts_with("/sandboxes/{id}") || route.starts_with("/v2/sandboxes/{id}"))
        {
            use axum::extract::FromRequestParts;
            let (mut parts, body) = request.into_parts();
            let target = Path::<HashMap<String, String>>::from_request_parts(&mut parts, &())
                .await
                .ok()
                .and_then(|Path(params)| {
                    params.get("id").and_then(|id| audit.sandbox_reference(id))
                });
            request = Request::from_parts(parts, body);
            target
        } else {
            None
        }
    } else {
        None
    };

    if let Some(audit) = &control.config.access_audit {
        if audit
            .append(audit_event(
                json!({"phase":"admission", "request_id":request_id,
            "route":route, "method":method, "principal":kind, "key_id":key_id,
            "allowed":allowed, "sandbox_ref":sandbox_ref}),
            ))
            .await
            .is_err()
        {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "access audit unavailable; request was not dispatched",
            );
        }
    }
    let response = match rejection {
        Some(response) => response,
        None => {
            tracing::info!(target: "ih2_cluster::access", %request_id, route, method,
                principal = kind, key_id, "control-plane access started");
            next.run(request).await
        }
    };
    tracing::info!(target: "ih2_cluster::access", %request_id, route, method,
        principal = kind, key_id, allowed, status = response.status().as_u16(),
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "control-plane access completed");
    if let Some(audit) = &control.config.access_audit {
        if audit
            .append(audit_event(
                json!({"phase":"completion", "request_id":request_id,
            "route":route, "method":method, "principal":kind, "key_id":key_id,
            "allowed":allowed, "sandbox_ref":sandbox_ref, "status":response.status().as_u16(),
            "elapsed_us":u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)}),
            ))
            .await
            .is_err()
        {
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "access audit unavailable after dispatch; operation outcome may already be committed");
        }
    }
    response
}

/// Identity is a category plus a short digest of a configured credential.
/// Never log unknown credential digests, headers, bodies, query strings or IDs
/// supplied in paths. Library callers get scoped precedence for collisions.
fn authorize(
    config: &ControlConfig,
    api_keys: &[crate::keys::ApiKeyPolicy],
    request: &Request,
) -> (&'static str, String, Option<Response>) {
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;
    let fingerprint = |digest: &[u8; 32]| -> String {
        digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    if config.api_key.is_some() || !api_keys.is_empty() {
        let sent = request
            .headers()
            .get("x-api-key")
            .map(HeaderValue::as_bytes)
            .unwrap_or_default();
        let digest: [u8; 32] = Sha256::digest(sent).into();
        // Library callers can construct a conflicting configuration without
        // the binary's startup validation. Never turn a scoped key into an
        // unrestricted, non-expiring credential in that case.
        let now = chrono::Utc::now().timestamp();
        let policy = api_keys.iter().find(|policy| policy.has_digest(&digest));
        match policy {
            Some(policy) if !sent.is_empty() => {
                if !policy.matches(&digest, now) {
                    return (
                        "expired",
                        fingerprint(&digest),
                        Some(api_error(
                            StatusCode::UNAUTHORIZED,
                            "missing, expired or wrong X-API-Key",
                        )),
                    );
                }
                if !policy.permits(request.method(), request.uri().path()) {
                    return (
                        "scoped",
                        fingerprint(&digest),
                        Some(api_error(
                            StatusCode::FORBIDDEN,
                            "API key scope does not permit this operation",
                        )),
                    );
                }
                return ("scoped", fingerprint(&digest), None);
            }
            _ => {
                if let Some(key) = &config.api_key {
                    if !sent.is_empty() && bool::from(sent.ct_eq(key.as_bytes())) {
                        return ("legacy_admin", fingerprint(&digest), None);
                    }
                }
                return (
                    "unauthenticated",
                    "none".into(),
                    Some(api_error(
                        StatusCode::UNAUTHORIZED,
                        "missing, expired or wrong X-API-Key",
                    )),
                );
            }
        }
    }
    if matches!(
        request
            .uri()
            .path()
            .trim_start_matches('/')
            .split('/')
            .collect::<Vec<_>>()
            .as_slice(),
        ["sandboxes", _, "owner"]
    ) {
        return (
            "anonymous",
            "none".into(),
            Some(api_error(
                StatusCode::FORBIDDEN,
                "administrator credential required",
            )),
        );
    }
    ("anonymous", "none".into(), None)
}

async fn health(State(control): State<Arc<ControlPlane>>) -> Response {
    match control.store.nodes().await {
        Ok(nodes) => Json(json!({ "status": "ok", "nodes": nodes.len() })).into_response(),
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

// ── Creation ────────────────────────────────────────────────────────────────

async fn create_v1(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Extension(team): Extension<CreatorTeam>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    create_with_ticket(
        &control,
        "/sandboxes",
        body,
        principal.0.as_ref(),
        team.0.as_ref(),
        queue_ticket(&headers),
    )
    .await
}

async fn create_v2(
    State(control): State<Arc<ControlPlane>>,
    Extension(principal): Extension<CreatorPrincipal>,
    Extension(team): Extension<CreatorTeam>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    create_with_ticket(
        &control,
        "/v2/sandboxes",
        body,
        principal.0.as_ref(),
        team.0.as_ref(),
        queue_ticket(&headers),
    )
    .await
}

/// The admission ticket a create sent back to resume its place in line.
fn queue_ticket(headers: &HeaderMap) -> Option<String> {
    headers
        .get(crate::admission::QUEUE_TICKET_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|ticket| !ticket.is_empty() && ticket.len() <= 64)
        .map(str::to_string)
}

/// Marks a create's answer that found no node with room before any node
/// took it, so the admission queue may wait and try again.
#[derive(Clone, Copy)]
struct NoRoom;

fn no_room(mut response: Response) -> Response {
    response.extensions_mut().insert(NoRoom);
    response
}

/// Point a node's descriptor at this control plane's proxy.
fn rewrite_descriptor(control: &ControlPlane, descriptor: &mut Value, node: &str) {
    if let Some(object) = descriptor.as_object_mut() {
        object.insert("proxyPort".into(), json!(control.config.proxy_port));
        object.insert("nodeID".into(), json!(node));
    }
}

async fn create_with_ticket(
    control: &ControlPlane,
    path: &str,
    body: Bytes,
    principal: Option<&crate::ownership::OwnerId>,
    team: Option<&crate::ownership::TeamId>,
    ticket: Option<String>,
) -> Response {
    // Clients written before the rename name sandboxes with `hm.name`; every
    // check below, and the node, sees only the new keys.
    let body = crate::model::normalize_metadata_body(&body).map_or(body, Bytes::from);
    let started = Instant::now();
    let queue = control.admission.read().clone();
    let response = match queue {
        None => create_inner(control, path, body, principal, team, None).await,
        Some(queue) => {
            admitted(
                control,
                &queue,
                path,
                body,
                principal,
                team,
                ticket.as_deref(),
            )
            .await
        }
    };
    let m = &control.metrics;
    match response.status() {
        StatusCode::CREATED => {
            m.creates_ok.inc();
            m.create_latency.observe(started.elapsed());
        }
        StatusCode::SERVICE_UNAVAILABLE => m.creates_full.inc(),
        s if s.is_client_error() => m.creates_rejected.inc(),
        _ => m.creates_error.inc(),
    }
    response
}

/// Maximum single-sandbox CPU request accepted by admission.
const MAX_REQUEST_CPUS: u32 = 64;

/// Extract and validate `cpuCount` against the template default and live
/// offering nodes, rejecting malformed or impossible requests before queueing.
#[allow(clippy::result_large_err)]
fn resolve_create_cpus(
    parsed_body: Option<&Value>,
    offering_nodes: &[crate::model::NodeInfo],
    template: &str,
) -> Result<u32, Response> {
    let default_cpus = offering_nodes
        .iter()
        .filter_map(|n| n.template_metadata.get(template).map(|m| m.cpu_count))
        .min()
        .unwrap_or(1)
        .max(1);
    let requested = match parsed_body.and_then(|b| b.get("cpuCount")) {
        None | Some(Value::Null) => default_cpus,
        Some(Value::Number(n)) => {
            let Some(v) = n.as_u64() else {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "cpuCount must be a positive integer",
                ));
            };
            if v == 0 || v > u64::from(MAX_REQUEST_CPUS) {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    format!("cpuCount must be between 1 and {MAX_REQUEST_CPUS}"),
                ));
            }
            u32::try_from(v).unwrap_or(MAX_REQUEST_CPUS)
        }
        Some(_) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "cpuCount must be a positive integer",
            ))
        }
    };
    let active: Vec<&crate::model::NodeInfo> =
        offering_nodes.iter().filter(|n| n.capacity > 0).collect();
    if !active.is_empty()
        && !active
            .iter()
            .any(|n| n.max_request_cores().is_none_or(|max| requested <= max))
    {
        let max_avail = active
            .iter()
            .filter_map(|n| n.max_request_cores())
            .max()
            .unwrap_or(0);
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "requested cpuCount {requested} exceeds every live node's allocatable core budget \
                 (max {max_avail})"
            ),
        ));
    }
    Ok(requested)
}

/// Validate a create request's template, CPU budget feasibility, and optional
/// sandbox name before entering the admission queue so impossible or malformed
/// requests never block the FIFO line.
#[allow(clippy::result_large_err)]
async fn preflight_admission(
    control: &ControlPlane,
    body: &Bytes,
    principal: Option<&crate::ownership::OwnerId>,
    team: Option<&crate::ownership::TeamId>,
) -> Result<(String, u32), Response> {
    if (principal.is_some() || team.is_some())
        && control
            .config
            .cluster_token
            .as_ref()
            .is_none_or(String::is_empty)
    {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "owner attribution requires authenticated cluster creation",
        ));
    }
    let parsed_body = serde_json::from_slice::<Value>(body).ok();
    if let Some(val) = parsed_body
        .as_ref()
        .and_then(|v| v.get("metadata").and_then(|m| m.get("ih.name")))
    {
        match val {
            Value::String(s) => {
                if let Err(err) = SandboxName::parse(s) {
                    return Err(api_error(StatusCode::BAD_REQUEST, err));
                }
            }
            _ => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "ih.name must be a string",
                ))
            }
        }
    }
    let nodes = control
        .store
        .nodes()
        .await
        .map_err(|e| hidden(StatusCode::SERVICE_UNAVAILABLE, e))?;
    let template = parsed_body
        .as_ref()
        .and_then(|b| {
            b.get("templateID")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "base".to_string());
    let requester = crate::ownership::RequestTeam(team.cloned());
    let Some(resolved) =
        requester.resolve_template(&template, |name| nodes.iter().any(|n| n.offers(name)))
    else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            format!("template {template:?} not found on any live node"),
        ));
    };
    let offering: Vec<_> = nodes
        .into_iter()
        .filter(|n| n.offers_to(&resolved, &requester))
        .collect();
    if offering.is_empty() {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            format!("template {resolved:?} not found on any live node"),
        ));
    }
    let cpus = resolve_create_cpus(parsed_body.as_ref(), &offering, &resolved)?;
    Ok((resolved, cpus))
}

/// Order nodes that can fit `cpus` cores and a sandbox slot, least loaded first.
fn eligible_candidates(nodes: &[crate::model::NodeInfo], cpus: u32) -> Vec<crate::model::NodeInfo> {
    let mut eligible: Vec<crate::model::NodeInfo> = nodes
        .iter()
        .filter(|n| n.has_room_for(cpus))
        .cloned()
        .collect();
    eligible.sort_by(|a, b| {
        let load = |n: &crate::model::NodeInfo| {
            let slot_ratio = f64::from(n.running) / f64::from(n.capacity.max(1));
            let core_ratio = n
                .allocatable_cores
                .filter(|c| *c > 0)
                .map_or(0.0, |c| f64::from(n.cores_used) / f64::from(c));
            slot_ratio.max(core_ratio)
        };
        load(a).total_cmp(&load(b)).then_with(|| a.id.cmp(&b.id))
    });
    eligible
}

/// A create through the admission queue: at once when nobody is in line,
/// otherwise in turn, waiting up to the queue's limit for room.
async fn admitted(
    control: &ControlPlane,
    queue: &Arc<crate::admission::AdmissionQueue>,
    path: &str,
    body: Bytes,
    principal: Option<&crate::ownership::OwnerId>,
    team: Option<&crate::ownership::TeamId>,
    ticket: Option<&str>,
) -> Response {
    let holder = principal.map_or_else(
        || {
            team.map_or_else(
                || "anonymous".to_string(),
                |t| format!("team:{}", t.as_str()),
            )
        },
        |p| format!("owner:{}", p.as_str()),
    );
    if let Some(shared) = control.store.shared_admission() {
        return admitted_shared(
            control,
            queue.config(),
            &shared,
            path,
            body,
            principal,
            team,
            ticket,
            &holder,
        )
        .await;
    }
    // Reject impossible/invalid requests before touching the line.
    if let Err(refused) = preflight_admission(control, &body, principal, team).await {
        return refused;
    }
    // Nobody in line and no place to resume: as without a queue, so a
    // cluster with room pays nothing for having one.
    if ticket.is_none() && queue.is_empty() {
        let response = create_inner(control, path, body.clone(), principal, team, None).await;
        if response.extensions().get::<NoRoom>().is_none() {
            return response;
        }
    }
    let Ok(place) = queue.join(ticket, &holder) else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no node has room and the admission queue is full",
        );
    };
    control.metrics.creates_queued.inc();
    let deadline = Instant::now() + queue.config().max_wait;
    loop {
        if !place.wait_for_front(deadline).await {
            return still_queued(place);
        }
        let response = create_inner(control, path, body.clone(), principal, team, None).await;
        if response.extensions().get::<NoRoom>().is_none() {
            place.finish();
            return response;
        }
        if !place.wait_for_room(deadline).await {
            return still_queued(place);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn admitted_shared(
    control: &ControlPlane,
    config: &crate::admission::AdmissionConfig,
    shared: &crate::admission::shared::SharedAdmission,
    path: &str,
    body: Bytes,
    principal: Option<&crate::ownership::OwnerId>,
    team: Option<&crate::ownership::TeamId>,
    ticket: Option<&str>,
    holder: &str,
) -> Response {
    let unavailable = |error| hidden(StatusCode::SERVICE_UNAVAILABLE, error);
    // Reject missing templates, invalid cpuCount/names, or requests exceeding
    // every live node's allocatable core budget before queueing.
    let parsed_body = serde_json::from_slice::<Value>(&body).ok();
    let explicit_cpu = parsed_body
        .as_ref()
        .and_then(|b| b.get("cpuCount"))
        .is_some_and(|v| !v.is_null());
    let (template, requested_cpus) =
        match preflight_admission(control, &body, principal, team).await {
            Ok(plan) => plan,
            Err(refused) => return refused,
        };
    let mut place = match shared.join(config, ticket, holder).await {
        Ok(Some(place)) => place,
        Ok(None) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "the admission queue is full",
            )
        }
        Err(error) => return unavailable(error),
    };
    control.metrics.creates_queued.inc();
    let deadline = Instant::now() + config.max_wait;
    let renew_every = Duration::from_millis((shared.lease_ms() / 3).clamp(200, 4000));
    let requester = crate::ownership::RequestTeam(team.cloned());
    let mut refused_nodes: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let all_nodes = match control.store.nodes().await {
            Ok(nodes) => nodes,
            Err(error) => return unavailable(error),
        };
        let live_ids: Vec<String> = all_nodes.iter().map(|n| n.id.clone()).collect();
        let mut offering: Vec<_> = all_nodes
            .into_iter()
            .filter(|n| n.offers_to(&template, &requester))
            .collect();
        if requested_cpus > 1 && offering.iter().any(|n| !n.wasm) {
            offering.retain(|n| !n.wasm);
        }
        // Fail fast if all offering or capable live nodes disappeared while waiting.
        if !live_ids.is_empty() && offering.is_empty() {
            let _ = place.release(true).await;
            return api_error(
                StatusCode::NOT_FOUND,
                format!("template {template:?} not found on any live node"),
            );
        }
        let active_offering: Vec<&crate::model::NodeInfo> =
            offering.iter().filter(|n| n.capacity > 0).collect();
        let node_cpus_for = |n: &crate::model::NodeInfo| -> u32 {
            if explicit_cpu {
                requested_cpus
            } else {
                n.template_metadata
                    .get(&template)
                    .map_or(requested_cpus, |m| m.cpu_count.max(1))
            }
        };
        if !active_offering.is_empty()
            && !active_offering.iter().any(|n| {
                n.max_request_cores()
                    .is_none_or(|max| node_cpus_for(n) <= max)
            })
        {
            let max_avail = active_offering
                .iter()
                .filter_map(|n| n.max_request_cores())
                .max()
                .unwrap_or(0);
            let _ = place.release(true).await;
            return api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "requested cpuCount {requested_cpus} exceeds every live node's allocatable \
                     core budget (max {max_avail})"
                ),
            );
        }
        let mut ordered: Vec<crate::model::NodeInfo> =
            eligible_candidates(&offering, requested_cpus)
                .into_iter()
                .filter(|n| n.has_room_for(node_cpus_for(n)))
                .collect();
        // Deprioritize nodes that already returned NoRoom on this create attempt
        // so one unhealthy/saturated node cannot livelock the FIFO head.
        if !refused_nodes.is_empty() {
            if ordered.iter().all(|n| refused_nodes.contains(&n.id)) {
                refused_nodes.clear();
            } else {
                ordered.sort_by_key(|n| refused_nodes.contains(&n.id));
            }
        }
        let cand_caps: Vec<crate::admission::shared::CandidateCapacity<'_>> = ordered
            .iter()
            .map(|n| crate::admission::shared::CandidateCapacity {
                id: &n.id,
                free_slots: n.free_slots(),
                free_cores: n.free_cores().map_or(-1, i64::from),
            })
            .collect();

        let (position, _front, reserved_node) =
            match place.reserve(&live_ids, &cand_caps, requested_cpus).await {
                Ok(status) => status,
                Err(error) => return unavailable(error),
            };
        if let Some(node_id) = reserved_node {
            let response = {
                let create = create_inner(
                    control,
                    path,
                    body.clone(),
                    principal,
                    team,
                    Some(node_id.as_str()),
                );
                tokio::pin!(create);
                // Keep renewing our placement lease while the node create runs, but
                // never abort an in-flight create_inner on a transient Redis error
                // (which could orphan a running sandbox or wedge a NameReservation).
                let mut renew_active = true;
                loop {
                    tokio::select! {
                        response = &mut create => break response,
                        () = tokio::time::sleep(renew_every), if renew_active => {
                            match place.poll().await {
                                Ok((_, true)) => {}
                                Ok((_, false)) => {
                                    tracing::warn!(
                                        node = %node_id,
                                        "admission lease lost while create was in flight; letting node call settle"
                                    );
                                    renew_active = false;
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        node = %node_id,
                                        %error,
                                        "admission lease renewal failed while create was in flight; letting node call settle"
                                    );
                                    renew_active = false;
                                }
                            }
                        }
                    }
                }
            };
            if response.extensions().get::<NoRoom>().is_none() {
                // Release the reservation immediately on completion (success or
                // definitive refusal) so placed cores are never double-charged.
                if let Err(error) = place.release(true).await {
                    tracing::warn!(%error, "could not release completed admission ticket");
                }
                return response;
            }
            refused_nodes.insert(node_id);
            if let Err(error) = place.yield_placement().await {
                return unavailable(error);
            }
        }
        if Instant::now() >= deadline {
            return match place.release(false).await {
                Ok(true) => queued_response(&place.ticket, position),
                Ok(false) => api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "no node has room right now and the admission ticket expired",
                ),
                Err(error) => unavailable(error),
            };
        }
        tokio::time::sleep_until(deadline.min(Instant::now() + config.poll).into()).await;
    }
}

/// A queued create that ran out of waiting time: 503, with the ticket that
/// keeps its place for a retry.
fn still_queued(place: crate::admission::Place) -> Response {
    let ticket = place.ticket().to_string();
    let position = place.position();
    // Dropping the place keeps it, passed over, for the ticket's lifetime.
    drop(place);
    queued_response(&ticket, position)
}

fn queued_response(ticket: &str, position: usize) -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "code": 503,
            "message": format!(
                "no node has room; this create is number {position} in line. Send \
                 {} back to keep its place",
                crate::admission::QUEUE_TICKET_HEADER
            ),
            "queueTicket": ticket,
            "queuePosition": position,
        })),
    )
        .into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(ticket) {
        headers.insert(crate::admission::QUEUE_TICKET_HEADER, value);
    }
    headers.insert("retry-after", HeaderValue::from_static("1"));
    response
}

async fn create_inner(
    control: &ControlPlane,
    path: &str,
    body: Bytes,
    principal: Option<&crate::ownership::OwnerId>,
    team: Option<&crate::ownership::TeamId>,
    pinned_node: Option<&str>,
) -> Response {
    if (principal.is_some() || team.is_some())
        && control
            .config
            .cluster_token
            .as_ref()
            .is_none_or(String::is_empty)
    {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "owner attribution requires authenticated cluster creation",
        );
    }
    let nodes = match control.store.nodes().await {
        Ok(nodes) => nodes,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    // Only nodes with the template asked for. The body is the node's to
    // validate; this reads only which template, and a body that does not
    // parse goes on for the node to refuse.
    let parsed_body = serde_json::from_slice::<Value>(&body).ok();
    let template = parsed_body
        .as_ref()
        .and_then(|b| {
            b.get("templateID")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "base".to_string());
    let requester = crate::ownership::RequestTeam(team.cloned());
    // A principal's own build of that name comes before an operator's; a
    // name under another scope is not a template at all.
    let Some(resolved) =
        requester.resolve_template(&template, |name| nodes.iter().any(|n| n.offers(name)))
    else {
        return api_error(
            StatusCode::NOT_FOUND,
            format!("template {template:?} not found on any live node"),
        );
    };
    let body = if resolved == crate::model::untagged(&template) {
        body
    } else {
        with_field(&body, "templateID", &resolved)
    };
    let template = resolved;
    let mut nodes: Vec<_> = nodes
        .into_iter()
        .filter(|n| n.offers_to(&template, &requester))
        .collect();
    if nodes.is_empty() {
        return api_error(
            StatusCode::NOT_FOUND,
            format!("template {template:?} not found on any live node"),
        );
    }
    let requested_cpus = match resolve_create_cpus(parsed_body.as_ref(), &nodes, &template) {
        Ok(cpus) => cpus,
        Err(refused) => return refused,
    };
    // Wasm nodes are strictly single-vCPU: in a mixed cluster, route
    // multi-vCPU requests to non-wasm nodes instead of failing with 400.
    if requested_cpus > 1 && nodes.iter().any(|n| !n.wasm) {
        nodes.retain(|n| !n.wasm);
    }
    let order = match pinned_node {
        Some(target_id) => nodes
            .iter()
            .filter(|n| n.id == target_id && n.has_room_for(requested_cpus))
            .cloned()
            .collect(),
        None => eligible_candidates(&nodes, requested_cpus),
    };
    if order.is_empty() {
        return no_room(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("no node has room ({} alive)", nodes.len()),
        ));
    }

    // Ownership must exist before a named request can reach a node. A lost
    // response cannot establish that no VM was created, so pending ownership
    // is deliberately retained without a TTL or automatic cross-node retry.
    let name = match serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("metadata")
                .and_then(|metadata| metadata.get("ih.name"))
                .cloned()
        }) {
        None => None,
        Some(Value::String(value)) => match SandboxName::parse(&value) {
            Ok(name) => Some(name),
            Err(error) => return api_error(StatusCode::BAD_REQUEST, error),
        },
        Some(_) => return api_error(StatusCode::BAD_REQUEST, "ih.name must be a string"),
    };
    let reservation = if let Some(name) = name {
        // This refuses observed legacy conflicts. An atomic migration gate is
        // still required to exclude direct-node and older-control-plane races.
        match control.store.sandboxes().await {
            Ok(records)
                if records.iter().any(|record| {
                    record
                        .metadata
                        .get("ih.name")
                        .is_some_and(|value| value == name.as_str())
                }) =>
            {
                return api_error(
                    StatusCode::CONFLICT,
                    "name conflicts with legacy sandbox metadata",
                )
            }
            Ok(_) => {}
            Err(_) => {
                return api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "name inventory unavailable",
                )
            }
        }
        let reservation = NameReservation::pending(name);
        match control.store.reserve_name(&reservation).await {
            Ok(true) => Some(reservation),
            Ok(false) => return api_error(StatusCode::CONFLICT, "name is already reserved"),
            Err(_) => {
                return api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "name reservation unavailable",
                )
            }
        }
    } else {
        None
    };
    let mut refusals = Vec::new();
    for node in order {
        let mut request = control
            .http
            .post(format!("{}{path}", node.api))
            .timeout(control.config.create_timeout)
            .header("content-type", "application/json")
            .body(body.clone());
        if let Some(principal) = principal {
            let mut value = HeaderValue::from_str(principal.as_str()).expect("validated owner ID");
            value.set_sensitive(true);
            request = request.header(crate::ownership::OWNER_HEADER, value);
        }
        if let Some(team) = team {
            let mut value = HeaderValue::from_str(team.as_str()).expect("validated team ID");
            value.set_sensitive(true);
            request = request.header(crate::ownership::TEAM_HEADER, value);
        }
        if let Some(operation) = &reservation {
            let mut value = HeaderValue::from_str(operation.operation_token())
                .expect("validated operation UUID");
            value.set_sensitive(true);
            request = request.header(NAME_OPERATION_HEADER, value);
        }
        if let Some(token) = &control.config.cluster_token {
            request = request.header(CLUSTER_TOKEN_HEADER, token);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(e) => {
                if reservation.is_some() {
                    return api_error(
                        StatusCode::BAD_GATEWAY,
                        "named creation outcome requires reconciliation",
                    );
                }
                tracing::warn!(node = %node.id, error = %e, "node request failed");
                refusals.push(format!("{}: unreachable", node.id));
                continue;
            }
        };
        let status = response.status();
        // Full, or overloaded: the node is the authority on its capacity,
        // and a refusal here is the race between two control planes
        // resolving itself. Try the next.
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            if reservation.is_some() {
                return api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "named creation outcome requires reconciliation",
                );
            }
            refusals.push(format!("{}: {status}", node.id));
            continue;
        }
        let bytes = response.bytes().await.unwrap_or_default();
        if !status.is_success() {
            // A client error is the client's, whichever node answered it.
            return (
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                [("content-type", "application/json")],
                bytes,
            )
                .into_response();
        }
        let mut descriptor: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return hidden(StatusCode::BAD_GATEWAY, format!("{}: {e}", node.id)),
        };
        if let Some(reservation) = &reservation {
            let Some(id) = descriptor.get("sandboxID").and_then(Value::as_str) else {
                return api_error(
                    StatusCode::BAD_GATEWAY,
                    "named creation returned an invalid descriptor",
                );
            };
            match control.store.sandbox(id).await {
                Ok(Some(record))
                    if record.node_id == node.id
                        && record
                            .metadata
                            .get("ih.name")
                            .is_some_and(|value| value == reservation.name().as_str()) => {}
                Ok(_) => {
                    return api_error(
                        StatusCode::BAD_GATEWAY,
                        "named creation record does not match its response",
                    )
                }
                Err(_) => {
                    return api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "named creation record unavailable",
                    )
                }
            }
            match control
                .store
                .bind_name(reservation.name(), reservation.operation_token(), id)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    return api_error(
                        StatusCode::CONFLICT,
                        "named creation outcome requires reconciliation",
                    )
                }
                Err(_) => {
                    return api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "named creation outcome requires reconciliation",
                    )
                }
            }
        }
        rewrite_descriptor(control, &mut descriptor, &node.id);
        return (StatusCode::CREATED, Json(descriptor)).into_response();
    }
    // Named creates stopped at their first refusal, above: nothing here
    // holds a reservation, so waiting and trying again is safe.
    no_room(api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("every node refused: {}", refusals.join("; ")),
    ))
}

// ── Listing and detail, from the store ──────────────────────────────────────

#[derive(Debug, Deserialize)]
struct ListQuery {
    metadata: Option<String>,
    state: Option<String>,
    limit: Option<usize>,
    #[serde(rename = "nextToken")]
    next_token: Option<String>,
    order: Option<String>,
}

async fn matching(
    control: &ControlPlane,
    query: &ListQuery,
    access: &SandboxAccess,
) -> crate::store::Result<Vec<SandboxRecord>> {
    let wanted = query
        .metadata
        .as_deref()
        .map(parse_metadata_query)
        .unwrap_or_default();
    let mut records: Vec<SandboxRecord> = control
        .store
        .sandboxes()
        .await?
        .into_iter()
        .filter(|r| access.allows(r) && metadata_matches(r, &wanted))
        .collect();
    if let Some(state) = &query.state {
        records.retain(|r| state.split(',').any(|s| s == r.state()));
    }
    if query.order.as_deref() == Some("desc") {
        records.reverse();
    }
    Ok(records)
}

async fn list_v1(
    State(control): State<Arc<ControlPlane>>,
    Extension(access): Extension<SandboxAccess>,
    Query(query): Query<ListQuery>,
) -> Response {
    match matching(&control, &query, &access).await {
        Ok(records) => Json(
            records
                .iter()
                .map(SandboxRecord::listed)
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

/// `GET /v2/sandboxes`, paginated by `nextToken` / `x-next-token` -- the
/// token is the last sandbox ID of the page, so a page is stable against
/// sandboxes created after it was served.
async fn list_v2(
    State(control): State<Arc<ControlPlane>>,
    Extension(access): Extension<SandboxAccess>,
    Query(query): Query<ListQuery>,
) -> Response {
    let records = match matching(&control, &query, &access).await {
        Ok(records) => records,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let start = query
        .next_token
        .as_deref()
        .and_then(|token| records.iter().position(|r| r.sandbox_id == token))
        .map_or(0, |i| i + 1);
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    let page: Vec<_> = records.iter().skip(start).take(limit).collect();
    let mut response = Json(page.iter().map(|r| r.listed()).collect::<Vec<_>>()).into_response();
    if start + page.len() < records.len() {
        if let Some(last) = page.last() {
            if let Ok(value) = HeaderValue::from_str(&last.sandbox_id) {
                response.headers_mut().insert("x-next-token", value);
            }
        }
    }
    response
}

async fn detail(
    State(control): State<Arc<ControlPlane>>,
    Extension(access): Extension<SandboxAccess>,
    Path(id): Path<String>,
) -> Response {
    match control.store.sandbox(&id).await {
        Ok(Some(record)) if access.allows(&record) => Json(record.detail()).into_response(),
        Ok(Some(_)) => api_error(StatusCode::FORBIDDEN, "sandbox owner required"),
        Ok(None) => api_error(StatusCode::NOT_FOUND, format!("no sandbox {id}")),
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

// ── Everything else goes to the sandbox's node ──────────────────────────────

async fn tcp_tunnel(
    State(control): State<Arc<ControlPlane>>,
    Path((id, port)): Path<(String, u16)>,
    request: Request,
) -> Response {
    port_tunnel(control, id, port, request, false, false).await
}

async fn udp_tunnel(
    State(control): State<Arc<ControlPlane>>,
    Path((id, port)): Path<(String, u16)>,
    request: Request,
) -> Response {
    port_tunnel(control, id, port, request, true, false).await
}

/// A guest program's connection out to the caller: carried on from the
/// node as a TCP tunnel is, under its own protocol.
async fn reverse_tunnel(
    State(control): State<Arc<ControlPlane>>,
    Path((id, port)): Path<(String, u16)>,
    request: Request,
) -> Response {
    port_tunnel(control, id, port, request, false, false).await
}

async fn udp_tunnel_ipv6(
    State(control): State<Arc<ControlPlane>>,
    Path((id, port)): Path<(String, u16)>,
    request: Request,
) -> Response {
    port_tunnel(control, id, port, request, true, true).await
}

async fn port_tunnel(
    control: Arc<ControlPlane>,
    id: String,
    port: u16,
    request: Request,
    udp: bool,
    ipv6: bool,
) -> Response {
    let reverse = request.uri().path().ends_with("/reverse");
    let protocol = if reverse {
        ih2_api::tcp_tunnel::REVERSE_PROTOCOL
    } else if ipv6 {
        ih2_api::udp_tunnel::PROTOCOL_IPV6
    } else if udp {
        ih2_api::udp_tunnel::PROTOCOL
    } else {
        ih2_api::tcp_tunnel::PROTOCOL
    };
    let negotiation = if reverse {
        ih2_api::tcp_tunnel::validate_reverse(&request)
    } else if ipv6 {
        ih2_api::udp_tunnel::validate_ipv6(&request)
    } else if udp {
        ih2_api::udp_tunnel::validate(&request)
    } else {
        ih2_api::tcp_tunnel::validate(&request)
    };
    if let Err(message) = negotiation {
        return api_error(StatusCode::BAD_REQUEST, message);
    }
    if port == 0 {
        return api_error(StatusCode::BAD_REQUEST, "guest port must be nonzero");
    }
    let Some(access) = request.extensions().get::<SandboxAccess>() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "sandbox access context unavailable",
        );
    };
    let record = match control.store.sandbox(&id).await {
        Ok(Some(record)) if !access.allows(&record) => {
            return api_error(StatusCode::FORBIDDEN, "sandbox owner required")
        }
        Ok(Some(record)) if !record.paused => record,
        Ok(Some(_)) => {
            return api_error(
                StatusCode::CONFLICT,
                "resume the sandbox before opening a tunnel",
            )
        }
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "sandbox does not exist"),
        Err(error) => return hidden(StatusCode::SERVICE_UNAVAILABLE, error),
    };
    let node = match control.store.node(&record.node_id).await {
        Ok(Some(node)) => node,
        Ok(None) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "sandbox node is unavailable",
            )
        }
        Err(error) => return hidden(StatusCode::SERVICE_UNAVAILABLE, error),
    };
    if !forwards_verbatim(request.uri().path()) {
        return api_error(StatusCode::BAD_REQUEST, "invalid request path");
    }
    let url = format!("{}{}", node.api, request.uri().path());
    let stream = match upgrade_to_node(&control, url, protocol, None, &id).await {
        Ok(stream) => stream,
        Err((status, message)) => return api_error(status, message),
    };
    if reverse {
        ih2_api::tcp_tunnel::accept_reverse(request, stream)
    } else if ipv6 {
        ih2_api::udp_tunnel::accept_ipv6(request, stream)
    } else if udp {
        ih2_api::udp_tunnel::accept(request, stream)
    } else {
        ih2_api::tcp_tunnel::accept(request, stream)
    }
}

/// Opens `url` on a node as an HTTP upgrade to `protocol`, as a port tunnel
/// does, and gives back the raw stream. `team` is sent for a node route that
/// reads it (a machine's). The error is the status and message to answer with.
async fn upgrade_to_node(
    control: &ControlPlane,
    url: String,
    protocol: &'static str,
    team: Option<&crate::ownership::TeamId>,
    what: &str,
) -> Result<reqwest::Upgraded, (StatusCode, &'static str)> {
    let mut upstream = control
        .tcp_http
        .get(url)
        .version(reqwest::Version::HTTP_11)
        .header("connection", "upgrade")
        .header("upgrade", protocol);
    if let Some(token) = &control.config.cluster_token {
        upstream = upstream.header(CLUSTER_TOKEN_HEADER, token);
    }
    if let Some(team) = team {
        upstream = upstream.header(crate::ownership::TEAM_HEADER, team.as_str());
    }
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        let response = upstream.send().await?;
        let status = response.status();
        if status != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            return Ok::<_, reqwest::Error>(Err(status));
        }
        if response
            .headers()
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            != Some(protocol)
        {
            return Ok(Err(reqwest::StatusCode::BAD_GATEWAY));
        }
        Ok(Ok(response.upgrade().await?))
    })
    .await;
    match result {
        Ok(Ok(Ok(stream))) => Ok(stream),
        Ok(Ok(Err(status))) => Err((status, "node could not open the guest port")),
        Ok(Err(error)) => {
            tracing::debug!(%what, %error, "port tunnel node connection failed");
            Err((
                StatusCode::BAD_GATEWAY,
                "port tunnel node connection failed",
            ))
        }
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            "port tunnel node connection timed out",
        )),
    }
}

/// `GET /machines/{name}/ports/{hostPort}/reverse`: a guest program's
/// connection out to the caller, from a machine on whichever node holds it.
/// Found as the machine's other routes are, so another team's machine is one
/// that does not exist.
async fn machine_reverse_tunnel(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    Path((name, port)): Path<(String, u16)>,
    request: Request,
) -> Response {
    if let Err(message) = ih2_api::tcp_tunnel::validate_reverse(&request) {
        return api_error(StatusCode::BAD_REQUEST, message);
    }
    if port == 0 {
        return api_error(StatusCode::BAD_REQUEST, "guest port must be nonzero");
    }
    let inventory = match machine_inventory(&control).await {
        Ok(inventory) => inventory,
        Err((status, message)) => return api_error(status, message),
    };
    let Some(node) = inventory.locate(&team, &name) else {
        return if inventory.complete {
            api_error(StatusCode::NOT_FOUND, format!("no machine {name}"))
        } else {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "a node is not answering; the machine may be there",
            )
        };
    };
    if !forwards_verbatim(request.uri().path()) {
        return api_error(StatusCode::BAD_REQUEST, "invalid request path");
    }
    let url = format!("{}{}", node.api, request.uri().path());
    match upgrade_to_node(
        &control,
        url,
        ih2_api::tcp_tunnel::REVERSE_PROTOCOL,
        team.0.as_ref(),
        &name,
    )
    .await
    {
        Ok(stream) => ih2_api::tcp_tunnel::accept_reverse(request, stream),
        Err((status, message)) => api_error(status, message),
    }
}

/// The most a request to run a program may be, which is what a node takes.
const MAX_EXEC_REQUEST: usize = 1 << 20;

/// How long a node has to start a program: longer than the node gives its
/// guest, so that the node is the one to say what went wrong.
const EXEC_START_TIMEOUT: Duration = Duration::from_secs(45);

/// `POST /machines/{name}/exec/stream`: a program in a machine on whichever
/// node holds it, its standard streams carried for as long as it runs. Found
/// as the machine's other routes are, so another team's machine is one that
/// does not exist. Either side hanging up hangs up the other, which is what
/// ends the program.
async fn machine_exec_stream(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Err(message) = ih2_api::tcp_tunnel::validate_exec(&request) {
        return api_error(StatusCode::BAD_REQUEST, message);
    }
    if !forwards_verbatim(request.uri().path()) {
        return api_error(StatusCode::BAD_REQUEST, "invalid request path");
    }
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, MAX_EXEC_REQUEST).await else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "what to run could not be read, or is over 1 MiB",
        );
    };
    let inventory = match machine_inventory(&control).await {
        Ok(inventory) => inventory,
        Err((status, message)) => return api_error(status, message),
    };
    let Some(node) = inventory.locate(&team, &name) else {
        return if inventory.complete {
            api_error(StatusCode::NOT_FOUND, format!("no machine {name}"))
        } else {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "a node is not answering; the machine may be there",
            )
        };
    };
    let protocol = ih2_api::tcp_tunnel::EXEC_PROTOCOL;
    let mut upstream = control
        .tcp_http
        .post(format!("{}{}", node.api, parts.uri.path()))
        .version(reqwest::Version::HTTP_11)
        .header("connection", "upgrade")
        .header("upgrade", protocol)
        .header("content-type", "application/json")
        .body(body);
    if let Some(token) = &control.config.cluster_token {
        upstream = upstream.header(CLUSTER_TOKEN_HEADER, token);
    }
    if let Some(team) = &team.0 {
        upstream = upstream.header(crate::ownership::TEAM_HEADER, team.as_str());
    }
    let opened = tokio::time::timeout(EXEC_START_TIMEOUT, async {
        let response = upstream.send().await?;
        let status = response.status();
        if status != StatusCode::SWITCHING_PROTOCOLS {
            // The node's own reason, as its other machine routes give it: a
            // caller has to know that there is no such program.
            let said = response.json::<Value>().await.unwrap_or_default();
            let message = said["message"].as_str().unwrap_or("the node refused");
            return Ok(Err((status, message.to_string())));
        }
        let agreed = response.headers().get("upgrade");
        if agreed.is_none_or(|v| v.as_bytes() != protocol.as_bytes()) {
            let message = "the node answered with another protocol".to_string();
            return Ok(Err((StatusCode::BAD_GATEWAY, message)));
        }
        response.upgrade().await.map(Ok::<_, (StatusCode, String)>)
    })
    .await;
    match opened {
        Ok(Ok(Ok(stream))) => {
            ih2_api::tcp_tunnel::accept_exec(Request::from_parts(parts, Body::empty()), stream)
        }
        Ok(Ok(Err((status, message)))) => api_error(status, message),
        Ok(Err(error)) => {
            tracing::debug!(%name, %error, "running a program: the node could not be reached");
            api_error(StatusCode::BAD_GATEWAY, "the machine's node did not answer")
        }
        Err(_) => api_error(
            StatusCode::GATEWAY_TIMEOUT,
            "the machine's node did not start the program in time",
        ),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AdoptOwnerRequest {
    principal_id: crate::ownership::OwnerId,
}

async fn adopt_owner(
    State(control): State<Arc<ControlPlane>>,
    Extension(admin): Extension<AdministratorContext>,
    Extension(team_admin): Extension<TeamAdminContext>,
    Extension(access): Extension<SandboxAccess>,
    Path(parameters): Path<BTreeMap<String, String>>,
    method: Method,
    uri: axum::http::Uri,
    mut headers: HeaderMap,
    body: Bytes,
) -> Response {
    // An administrator adopts any sandbox's owner; a team administrator only
    // one in its own team (checked again below, after the middleware's).
    if !admin.0 && !(team_admin.0 && matches!(access, SandboxAccess::Team(_))) {
        return api_error(StatusCode::FORBIDDEN, "administrator credential required");
    }
    if control
        .config
        .cluster_token
        .as_ref()
        .is_none_or(|token| token.is_empty())
    {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "owner adoption requires authenticated cluster nodes",
        );
    }
    let parsed: AdoptOwnerRequest = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "valid principalId required; unknown fields refused",
            )
        }
    };
    let Some(id) = parameters.get("id") else {
        return api_error(StatusCode::BAD_REQUEST, "missing sandbox ID");
    };
    if crate::ports::validate_request(id, 1, parsed.principal_id.as_str()).is_err() {
        return api_error(StatusCode::BAD_REQUEST, "invalid sandbox ID");
    }
    if !admin.0 {
        match control.store.sandbox(id).await {
            Ok(Some(record)) if access.allows(&record) => {}
            Ok(Some(_)) => return api_error(StatusCode::FORBIDDEN, "sandbox owner required"),
            Ok(None) => return api_error(StatusCode::NOT_FOUND, "sandbox does not exist"),
            Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
        }
    }
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    forward(
        State(control),
        Extension(access),
        Path(parameters),
        method,
        uri,
        headers,
        body,
    )
    .await
}

async fn forward(
    State(control): State<Arc<ControlPlane>>,
    Extension(access): Extension<SandboxAccess>,
    Path(parameters): Path<BTreeMap<String, String>>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(id) = parameters.get("id").cloned() else {
        return api_error(StatusCode::BAD_REQUEST, "missing sandbox ID");
    };
    let record = match control.store.sandbox(&id).await {
        Ok(Some(record)) => record,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, format!("no sandbox {id}")),
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    if !access.allows(&record) {
        return api_error(StatusCode::FORBIDDEN, "sandbox owner required");
    }
    // Where to send it: the sandbox's node -- or, for one paused into
    // shared storage whose node is gone, any matching-backend node with room,
    // since VM (`.snap`) and wasm (`.iusnap`) snapshots are not interchangeable.
    let targets = match control.store.node(&record.node_id).await {
        Ok(Some(node)) => vec![node],
        Ok(None) if record.survives_its_node() => match control.store.nodes().await {
            Ok(nodes) => {
                let compatible: Vec<_> = nodes
                    .into_iter()
                    .filter(|n| n.wasm == record.wasm)
                    .collect();
                let mut order = candidates(&compatible);
                if order.is_empty() {
                    // Full everywhere: a node may still make room.
                    order = compatible;
                }
                if order.is_empty() {
                    return api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "no matching backend node is alive",
                    );
                }
                order
            }
            Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
        },
        Ok(None) => {
            // Its node is gone, and its VM with it. The reaper would get to
            // it; this request already has.
            if control.store.delete_sandbox(&id).await.unwrap_or(false) {
                let _ = control
                    .store
                    .publish(
                        &ClusterEvent::new("sandbox-lost", &record.node_id, Some(&id))
                            .with_detail("its node stopped heartbeating"),
                    )
                    .await;
            }
            return if method == Method::DELETE {
                StatusCode::NO_CONTENT.into_response()
            } else {
                api_error(
                    StatusCode::NOT_FOUND,
                    format!("sandbox {id} was lost with its node"),
                )
            };
        }
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };

    let path_and_query = uri.path_and_query().map_or(uri.path(), |p| p.as_str());
    if !forwards_verbatim(path_and_query) {
        return api_error(StatusCode::BAD_REQUEST, "invalid request path");
    }
    let reqwest_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut answered = None;
    let mut refusals = Vec::new();
    let last = targets.len() - 1;
    for (i, node) in targets.iter().enumerate() {
        let mut request = control
            .http
            .request(
                reqwest_method.clone(),
                format!("{}{path_and_query}", node.api),
            )
            .body(body.clone());
        if let Some(content_type) = headers.get("content-type") {
            request = request.header("content-type", content_type.as_bytes());
        }
        if let Some(token) = &control.config.cluster_token {
            request = request.header(CLUSTER_TOKEN_HEADER, token);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(e) => {
                tracing::warn!(node = %node.id, error = %e, "node request failed");
                refusals.push(format!("{}: unreachable", node.id));
                continue;
            }
        };
        // A full node (or a backend-mismatch 409 from an older node during
        // rolling upgrades of a mixed cluster), when there are others to ask:
        // try the next candidate.
        if (response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE
            || (record.survives_its_node() && response.status() == reqwest::StatusCode::CONFLICT))
            && i < last
        {
            refusals.push(format!("{}: {}", node.id, response.status()));
            continue;
        }
        answered = Some((node, response));
        break;
    }
    let Some((node, response)) = answered else {
        return api_error(
            StatusCode::BAD_GATEWAY,
            format!("no node answered: {}", refusals.join("; ")),
        );
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    // What a download is named and whether it is whole (a checkpoint archive
    // says how many entries it left out) travel with the body.
    let kept = kept_node_headers(response.headers());
    let bytes = response.bytes().await.unwrap_or_default();

    // Older nodes remove the VM record without knowing about reserved names.
    // Repeat the atomic store cleanup here before acknowledging deletion; it
    // also clears ownership when the node has already removed the record.
    if method == Method::DELETE && uri.path() == format!("/sandboxes/{id}") && status.is_success() {
        if let Err(error) = control.store.delete_sandbox(&id).await {
            tracing::warn!(%id, %error, "sandbox deletion store cleanup failed");
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "sandbox deletion store cleanup failed",
            );
        }
    }

    // `connect` and `resume` answer with the descriptor, which has to point
    // here too; `fork` with one per fork, beside an error or not.
    let path = uri.path();
    if (path.ends_with("/connect") || path.ends_with("/resume")) && status.is_success() {
        if let Ok(mut descriptor) = serde_json::from_slice::<Value>(&bytes) {
            rewrite_descriptor(&control, &mut descriptor, &node.id);
            return (status, Json(descriptor)).into_response();
        }
    }
    if path.ends_with("/fork") && status.is_success() {
        if let Ok(mut results) = serde_json::from_slice::<Vec<Value>>(&bytes) {
            for result in &mut results {
                if let Some(sandbox) = result.get_mut("sandbox") {
                    rewrite_descriptor(&control, sandbox, &node.id);
                }
            }
            return (status, Json(results)).into_response();
        }
    }
    let mut out = Response::new(Body::from(bytes));
    *out.status_mut() = status;
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        out.headers_mut().insert("content-type", value);
    }
    for (name, value) in kept {
        out.headers_mut().insert(name, value);
    }
    out
}

/// The node's response headers `forward` and `relay` pass on besides `content-type`.
/// Not hop-by-hop, `set-cookie` or anything of the node's own.
const KEPT_NODE_HEADERS: [&str; 2] = ["content-disposition", "x-ih2-archive-skipped"];

/// The [`KEPT_NODE_HEADERS`] a node's response carries.
fn kept_node_headers(headers: &reqwest::header::HeaderMap) -> Vec<(&'static str, HeaderValue)> {
    KEPT_NODE_HEADERS
        .iter()
        .filter_map(|name| {
            let value = headers.get(*name)?;
            Some((*name, HeaderValue::from_bytes(value.as_bytes()).ok()?))
        })
        .collect()
}

// ── Operations ──────────────────────────────────────────────────────────────

fn valid_pending_page(value: &Value, after: Option<&str>) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.len() != 2 || !object.contains_key("nextCursor") {
        return false;
    }
    let Some(rows) = object.get("registrations").and_then(Value::as_array) else {
        return false;
    };
    if rows.len() > 32 {
        return false;
    }
    let mut previous = after;
    for row in rows {
        let Some(object) = row.as_object() else {
            return false;
        };
        if object.len() != 2 {
            return false;
        }
        let Some(id) = object.get("sandboxID").and_then(Value::as_str) else {
            return false;
        };
        if crate::ports::validate_request(id, 1, "discovery").is_err()
            || previous.is_some_and(|previous| id <= previous)
        {
            return false;
        }
        if !matches!(
            object.get("kind").and_then(Value::as_str),
            Some("named" | "unnamed")
        ) {
            return false;
        }
        previous = Some(id);
    }
    match &value["nextCursor"] {
        Value::Null => true,
        Value::String(cursor) => rows.len() == 32 && previous == Some(cursor.as_str()),
        _ => false,
    }
}

async fn pending_on_node(
    State(control): State<Arc<ControlPlane>>,
    Extension(admin): Extension<AdministratorContext>,
    Path(node_id): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if !admin.0 {
        return api_error(StatusCode::FORBIDDEN, "administrator credential required");
    }
    let Some(token) = control
        .config
        .cluster_token
        .as_ref()
        .filter(|token| !token.is_empty())
    else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authenticated cluster required",
        );
    };
    if query.keys().any(|key| key != "after")
        || query
            .get("after")
            .is_some_and(|id| crate::ports::validate_request(id, 1, "cursor").is_err())
    {
        return api_error(StatusCode::BAD_REQUEST, "invalid registration cursor");
    }
    let node = match control.store.node(&node_id).await {
        Ok(Some(node)) => node,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "no registered node"),
        Err(_) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "node inventory unavailable",
            )
        }
    };
    let mut response = match control
        .http
        .get(format!("{}/registrations/pending", node.api))
        .query(&query)
        .header(CLUSTER_TOKEN_HEADER, token)
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => return api_error(StatusCode::BAD_GATEWAY, "node discovery unavailable"),
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        return api_error(status, "node discovery refused");
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= 16384usize.saturating_sub(bytes.len()) => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(Some(_)) | Err(_) => {
                return api_error(StatusCode::BAD_GATEWAY, "invalid discovery response")
            }
            Ok(None) => break,
        }
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) if valid_pending_page(&value, query.get("after").map(String::as_str)) => {
            Json(value).into_response()
        }
        _ => api_error(StatusCode::BAD_GATEWAY, "invalid discovery response"),
    }
}

/// Recovery targets a registered node explicitly: initial publication may have no record.
async fn reconcile_on_node(
    State(control): State<Arc<ControlPlane>>,
    Extension(admin): Extension<AdministratorContext>,
    Path((node_id, id)): Path<(String, String)>,
) -> Response {
    if !admin.0 {
        return api_error(StatusCode::FORBIDDEN, "administrator credential required");
    }
    let Some(token) = control
        .config
        .cluster_token
        .as_ref()
        .filter(|token| !token.is_empty())
    else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authenticated cluster required",
        );
    };
    if crate::ports::validate_request(&id, 1, "reconciliation").is_err() {
        return api_error(StatusCode::BAD_REQUEST, "invalid sandbox ID");
    }
    let node = match control.store.node(&node_id).await {
        Ok(Some(node)) => node,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "no registered node"),
        Err(_) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "node inventory unavailable",
            )
        }
    };
    let mut response = match control
        .http
        .post(format!(
            "{}/sandboxes/{id}/registration/reconcile",
            node.api
        ))
        .header(CLUSTER_TOKEN_HEADER, token)
        .json(&serde_json::json!({}))
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => return api_error(StatusCode::BAD_GATEWAY, "node reconciliation unavailable"),
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        return api_error(status, "node reconciliation refused or remains uncertain");
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= 16384 => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(Some(_)) | Err(_) => {
                return api_error(StatusCode::BAD_GATEWAY, "invalid reconciliation response")
            }
            Ok(None) => break,
        }
    }
    let mut descriptor: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return api_error(StatusCode::BAD_GATEWAY, "invalid reconciliation descriptor"),
    };
    if descriptor.get("sandboxID").and_then(Value::as_str) != Some(id.as_str()) {
        return api_error(
            StatusCode::BAD_GATEWAY,
            "reconciliation descriptor identity differs",
        );
    }
    rewrite_descriptor(&control, &mut descriptor, &node.id);
    (status, Json(descriptor)).into_response()
}

/// `GET /cluster/nodes`. An administrator -- or a deployment with no keys --
/// gets each node as it reported itself. Anyone else who may read the
/// inventory gets its load and the templates it may start, and nothing that
/// says where the node is or what other teams hold: not its URLs, its signing
/// key, or the names of other teams' private snapshots.
async fn cluster_nodes(
    State(control): State<Arc<ControlPlane>>,
    Extension(admin): Extension<AdministratorContext>,
    Extension(access): Extension<SandboxAccess>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
) -> Response {
    let nodes = match control.store.nodes().await {
        Ok(nodes) => nodes,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    if admin.0 || matches!(access, SandboxAccess::All) {
        return Json(nodes).into_response();
    }
    Json(
        nodes
            .iter()
            .map(|node| {
                // A node that lists none offers `base` alone.
                let offered = if node.templates.is_empty() {
                    vec!["base".to_owned()]
                } else {
                    node.templates.clone()
                };
                let templates: Vec<String> = offered
                    .into_iter()
                    .filter(|name| team.may_name_template(name) && node.offers_to(name, &team))
                    .collect();
                json!({
                    "id": node.id,
                    "capacity": node.capacity,
                    "running": node.running,
                    "heartbeat_ms": node.heartbeat_ms,
                    "version": node.version,
                    "templates": templates,
                })
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

async fn cluster_events(
    State(control): State<Arc<ControlPlane>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let count = query
        .get("count")
        .and_then(|c| c.parse().ok())
        .unwrap_or(100usize)
        .min(crate::store::EVENT_TAIL);
    match control.store.events(count).await {
        Ok(events) => Json(events).into_response(),
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

/// Remove the records of sandboxes whose node has stopped heartbeating.
///
/// Safe to run on every control-plane instance at once: a record is deleted
/// by whichever instance gets there first, and only that one reports it.
/// Returns how many this call reaped.
///
/// # Errors
///
/// The store could not be reached.
pub async fn reap(store: &dyn ClusterStore) -> crate::store::Result<usize> {
    let live: std::collections::HashSet<String> =
        store.nodes().await?.into_iter().map(|n| n.id).collect();
    let mut reaped = 0;
    for record in store.sandboxes().await? {
        // Paused into shared storage: nothing of it was on the node, so
        // nothing of it went with the node.
        if record.survives_its_node() {
            continue;
        }
        if !live.contains(&record.node_id) && store.delete_sandbox(&record.sandbox_id).await? {
            store
                .publish(
                    &ClusterEvent::new("sandbox-lost", &record.node_id, Some(&record.sandbox_id))
                        .with_detail("its node stopped heartbeating"),
                )
                .await?;
            reaped += 1;
        }
    }
    Ok(reaped)
}

/// Run [`reap`] every `interval`, forever.
pub async fn reaper(control: Arc<ControlPlane>, interval: Duration) {
    loop {
        tokio::time::sleep(interval).await;
        match reap(control.store.as_ref()).await {
            Ok(0) => {}
            Ok(n) => {
                for _ in 0..n {
                    control.metrics.reaped.inc();
                }
                tracing::info!("reaped {n} sandbox(es) whose node is gone");
            }
            Err(e) => tracing::warn!("reaper: {e}"),
        }
    }
}

/// `GET /metrics`: Prometheus text format.
async fn metrics(State(control): State<Arc<ControlPlane>>) -> Response {
    let m = &control.metrics;
    let mut e = Exposition::new();
    // The cluster as the store sees it -- the same from every instance.
    let mut live_node_ids: Option<Vec<String>> = None;
    if let (Ok(nodes), Ok(sandboxes)) =
        (control.store.nodes().await, control.store.sandboxes().await)
    {
        live_node_ids = Some(nodes.iter().map(|n| n.id.clone()).collect());
        e.gauge(
            "ih2_cluster_nodes",
            "Nodes whose heartbeat is current.",
            nodes.len() as f64,
        );
        e.gauge(
            "ih2_cluster_capacity",
            "Sandboxes the live nodes will run at once, summed.",
            nodes.iter().map(|n| f64::from(n.capacity)).sum(),
        );
        e.gauge(
            "ih2_cluster_sandboxes",
            "Sandboxes recorded in the store.",
            sandboxes.len() as f64,
        );
    }
    // This instance's own work.
    e.counters(
        "ih2_control_creates_total",
        "Creations handled by this control plane, by outcome.",
        "result",
        &[
            ("ok", m.creates_ok.get()),
            ("full", m.creates_full.get()),
            ("rejected", m.creates_rejected.get()),
            ("error", m.creates_error.get()),
        ],
    );
    let admission = control.admission.read().clone();
    if let Some(queue) = admission {
        e.counters(
            "ih2_control_creates_queued_total",
            "Creations this replica sent through admission.",
            "result",
            &[("queued", m.creates_queued.get())],
        );
        let stats = match control.store.shared_admission() {
            Some(shared) => shared.stats(live_node_ids.as_deref()).await,
            None => Some(queue.stats()),
        };
        if let Some(stats) = stats {
            e.gauge(
                "ih2_control_admission_waiting",
                "Active requests in the admission queue.",
                stats.waiting as f64,
            );
            e.gauge(
                "ih2_control_admission_tickets",
                "Admission tickets, active or held for a retry.",
                stats.tickets as f64,
            );
            e.gauge(
                "ih2_control_admission_oldest_seconds",
                "Age of the oldest active admission ticket.",
                stats.oldest_ms as f64 / 1000.0,
            );
            e.gauge(
                "ih2_control_admission_reserved_cores",
                "CPU cores currently reserved for in-flight admitted placements.",
                stats.reserved_cores as f64,
            );
            e.counters(
                "ih2_control_admission_expired_total",
                "Admission tickets expired after their retry TTL.",
                "reason",
                &[("ttl", stats.expired_total)],
            );
        }
    }
    e.histogram(
        "ih2_control_create_seconds",
        "Time to a created sandbox, through this control plane.",
        &m.create_latency,
    );
    e.counters(
        "ih2_control_reaped_total",
        "Sandboxes this instance removed because their node died.",
        "reason",
        &[("node-gone", m.reaped.get())],
    );
    ([("content-type", metrics::CONTENT_TYPE)], e.finish()).into_response()
}

/// `GET /templates`: every template a live node offers, E2B's `Template`
/// shape as far as the cluster knows it, with the nodes offering each.
async fn templates(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
) -> Response {
    let nodes = match control.store.nodes().await {
        Ok(nodes) => nodes,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let mut offered: BTreeMap<String, Vec<(&NodeInfo, Option<&crate::model::TemplateInfo>)>> =
        BTreeMap::new();
    for node in &nodes {
        let names = if node.templates.is_empty() {
            vec!["base".to_string()]
        } else {
            node.templates.clone()
        };
        for name in names {
            let metadata = node.template_metadata.get(&name);
            if !team.may_name_template(&name)
                || !team.may_use_shared_template(
                    metadata.and_then(|m| m.team.as_ref()),
                    metadata.map_or(&[][..], |m| m.shared_with.as_slice()),
                )
            {
                continue;
            }
            offered.entry(name).or_default().push((node, metadata));
        }
    }
    Json(
        offered
            .into_iter()
            .map(|(name, nodes)| {
                let snapshot = if nodes
                    .iter()
                    .all(|(_, metadata)| metadata.is_some_and(|m| m.snapshot))
                {
                    Some(true)
                } else if nodes
                    .iter()
                    .any(|(_, metadata)| metadata.is_some_and(|m| !m.snapshot))
                {
                    Some(false)
                } else {
                    None
                };
                let common_size =
                    nodes
                        .first()
                        .and_then(|(_, metadata)| *metadata)
                        .filter(|first| {
                            nodes.iter().all(|(_, metadata)| {
                                metadata.is_some_and(|m| {
                                    m.cpu_count == first.cpu_count && m.memory_mb == first.memory_mb
                                })
                            })
                        });
                json!({
                    "templateID": name,
                    "buildID": name,
                    "aliases": [team
                        .template_prefix()
                        .and_then(|prefix| name.strip_prefix(&prefix).map(str::to_owned))
                        .unwrap_or_else(|| name.clone())],
                    "public": false,
                    "buildStatus": "ready",
                    "nodeIDs": nodes.iter().map(|(node, _)| &node.id).collect::<Vec<_>>(),
                    "snapshot": snapshot,
                    "cpuCount": common_size.map(|m| m.cpu_count),
                    "memoryMB": common_size.map(|m| m.memory_mb),
                    "nodes": nodes.iter().map(|(node, metadata)| json!({
                        "nodeID": node.id,
                        "snapshot": metadata.map(|m| m.snapshot),
                        "cpuCount": metadata.map(|m| m.cpu_count),
                        "memoryMB": metadata.map(|m| m.memory_mb),
                    })).collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// `POST /templates`: have every live node build a template from an image.
/// Answered with each node's answer; 202 if any node took the build.
///
/// Every node, not one: without a shared snapshot store a template exists
/// only where it was built. With one, nodes adopt what another built, and
/// the extra builds converge on the same content-addressed files.
async fn build_templates(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    body: Bytes,
) -> Response {
    // A principal's build is made under its own scope; a name under
    // another's is refused. A body that does not parse is the node's to
    // refuse.
    let body = match serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|b| b["templateID"].as_str().map(str::to_owned))
    {
        Some(requested) => {
            if !team.may_name_template(crate::model::untagged(&requested)) {
                return api_error(StatusCode::FORBIDDEN, RESERVED_TEMPLATE);
            }
            match team.template_prefix() {
                Some(prefix) if !requested.starts_with(&prefix) => {
                    with_field(&body, "templateID", &format!("{prefix}{requested}"))
                }
                _ => body,
            }
        }
        None => body,
    };
    let nodes = match control.store.nodes().await {
        Ok(nodes) => nodes,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let mut answers = Vec::new();
    let mut accepted = false;
    for node in &nodes {
        let mut request = control
            .http
            .post(format!("{}/templates", node.api))
            .header("content-type", "application/json")
            .body(body.clone());
        if let Some(token) = &control.config.cluster_token {
            request = request.header(CLUSTER_TOKEN_HEADER, token);
        }
        let (status, answer) = match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let answer = response.json::<Value>().await.unwrap_or(Value::Null);
                (status, answer)
            }
            Err(e) => (502, json!({ "message": e.to_string() })),
        };
        accepted |= status == 202;
        answers.push(json!({ "nodeID": node.id, "status": status, "answer": answer }));
    }
    let status = if accepted {
        StatusCode::ACCEPTED
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, Json(answers)).into_response()
}

/// `method path` on every live node: each node's ID, status and JSON answer.
async fn on_every_node(
    control: &ControlPlane,
    method: Method,
    path: &str,
) -> Result<Vec<(String, u16, Value)>, (StatusCode, String)> {
    on_every_node_for(control, method, path, None).await
}

/// As [`on_every_node`], for the team `team` acts for when there is one: each
/// node is told it, as it is for every team call, and checks the call itself.
async fn on_every_node_for(
    control: &ControlPlane,
    method: Method,
    path: &str,
    team: Option<&crate::ownership::TeamId>,
) -> Result<Vec<(String, u16, Value)>, (StatusCode, String)> {
    if !forwards_verbatim(path) {
        return Err((StatusCode::BAD_REQUEST, "invalid request path".into()));
    }
    let nodes = control
        .store
        .nodes()
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    let mut answers = Vec::with_capacity(nodes.len());
    for node in &nodes {
        let mut request = control
            .http
            .request(method.clone(), format!("{}{path}", node.api));
        if let Some(team) = team {
            request = request.header(crate::ownership::TEAM_HEADER, team.as_str());
        }
        if let Some(token) = &control.config.cluster_token {
            request = request.header(CLUSTER_TOKEN_HEADER, token);
        }
        answers.push(match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let answer = response.json::<Value>().await.unwrap_or(Value::Null);
                (node.id.clone(), status, answer)
            }
            Err(e) => (node.id.clone(), 502, json!({ "message": e.to_string() })),
        });
    }
    Ok(answers)
}

/// `GET /snapshots`: every live node's snapshots, once each -- nodes that
/// share a snapshot store offer the same ones -- with the nodes offering it.
async fn snapshots(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    uri: axum::http::Uri,
) -> Response {
    let path = uri
        .path_and_query()
        .map_or("/snapshots", axum::http::uri::PathAndQuery::as_str);
    let answers = match on_every_node(&control, Method::GET, path).await {
        Ok(answers) => answers,
        Err((status, message)) => return api_error(status, message),
    };
    let mut merged: BTreeMap<String, Value> = BTreeMap::new();
    for (node, status, answer) in answers {
        if status != 200 {
            continue;
        }
        for mut snapshot in answer.as_array().cloned().unwrap_or_default() {
            let owner = snapshot["teamID"]
                .as_str()
                .and_then(|t| crate::ownership::TeamId::parse(t).ok());
            let shared: Vec<crate::ownership::TeamId> = snapshot["sharedWith"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| {
                    t.as_str()
                        .and_then(|t| crate::ownership::TeamId::parse(t).ok())
                })
                .collect();
            if !team.may_use_shared_template(owner.as_ref(), &shared) {
                continue;
            }
            let Some(id) = snapshot["snapshotID"].as_str().map(str::to_string) else {
                continue;
            };
            if !team.may_name_template(&id) {
                continue;
            }
            let entry = merged.entry(id).or_insert_with(|| {
                snapshot["nodeIDs"] = json!([]);
                snapshot
            });
            if let Some(nodes) = entry["nodeIDs"].as_array_mut() {
                nodes.push(json!(node));
            }
        }
    }
    Json(merged.into_values().collect::<Vec<_>>()).into_response()
}

/// The snapshot `name`'s owner team and the teams it is shared with, as the
/// nodes last reported them. `None` when no node offers a team's snapshot of
/// that name.
// The error is the reply, returned by the handler at once.
#[allow(clippy::result_large_err)]
async fn snapshot_owner(
    control: &ControlPlane,
    name: &str,
) -> Result<Option<(crate::ownership::TeamId, Vec<crate::ownership::TeamId>)>, Response> {
    let nodes = control
        .store
        .nodes()
        .await
        .map_err(|e| hidden(StatusCode::SERVICE_UNAVAILABLE, e))?;
    Ok(nodes.iter().find_map(|node| {
        let info = node.template_metadata.get(name)?;
        Some((info.team.clone()?, info.shared_with.clone()))
    }))
}

/// `GET /templates/{id}/shares`: whose snapshot it is and the teams it is
/// shared with. Its owner team's to read, or an administrator's.
async fn template_shares(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    Path(id): Path<String>,
) -> Response {
    let name = crate::model::untagged(&id);
    match snapshot_owner(&control, name).await {
        Err(response) => response,
        Ok(Some((owner, shared))) if team.0.as_ref().is_none_or(|mine| *mine == owner) => {
            Json(json!({ "snapshotID": id, "teamID": owner.as_str(), "sharedWith": shared }))
                .into_response()
        }
        Ok(_) => api_error(StatusCode::NOT_FOUND, format!("no snapshot {id}")),
    }
}

/// `PUT` or `DELETE /templates/{id}/shares/{team}`: let another team start
/// sandboxes from a team's snapshot, or stop. The snapshot's own team's to
/// do, or an administrator's; every node that has the snapshot is told.
async fn share_template(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    method: Method,
    Path((id, with)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let name = crate::model::untagged(&id);
    // Both are repeated to every node in a URL. A team is a bounded label;
    // anything else -- `x/../../sandboxes/y`, say -- is not a team, and is
    // not sent anywhere.
    let Ok(with) = crate::ownership::TeamId::parse(&with) else {
        return api_error(StatusCode::BAD_REQUEST, "invalid team ID");
    };
    if node_url("http://node", &["templates", name, "shares", with.as_str()]).is_err() {
        return api_error(StatusCode::BAD_REQUEST, "invalid snapshot ID");
    }
    match snapshot_owner(&control, name).await {
        Err(response) => return response,
        Ok(Some((owner, _))) if team.0.as_ref().is_none_or(|mine| *mine == owner) => {}
        Ok(Some(_)) => return api_error(StatusCode::NOT_FOUND, format!("no snapshot {id}")),
        Ok(None) if team.0.is_some() => {
            return api_error(StatusCode::NOT_FOUND, format!("no snapshot {id}"))
        }
        // An administrator is told by the node what is wrong with it.
        Ok(None) => {}
    }
    let nodes = match control.store.nodes().await {
        Ok(nodes) => nodes,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let mut worst: Option<(u16, Value)> = None;
    let mut done: Option<(u16, Value)> = None;
    for node in &nodes {
        let Ok(url) = node_url(&node.api, &["templates", name, "shares", with.as_str()]) else {
            continue;
        };
        let mut request = control
            .http
            .request(method.clone(), url)
            .header("content-type", "application/json")
            .body(body.clone());
        if let Some(token) = &control.config.cluster_token {
            request = request.header(CLUSTER_TOKEN_HEADER, token);
        }
        let Ok(response) = request.send().await else {
            continue;
        };
        let status = response.status().as_u16();
        let answer = response.json::<Value>().await.unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            done.get_or_insert((status, answer));
        } else if status != 404 {
            worst.get_or_insert((status, answer));
        }
    }
    match (done, worst) {
        (Some((204, _)), _) => StatusCode::NO_CONTENT.into_response(),
        (Some((status, answer)), _) | (None, Some((status, answer))) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(answer),
        )
            .into_response(),
        (None, None) => api_error(StatusCode::NOT_FOUND, format!("no snapshot {id}")),
    }
}

/// `DELETE /templates/{id}`: delete a snapshot wherever it is offered.
async fn delete_template(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    Path(id): Path<String>,
) -> Response {
    let mut name = crate::model::untagged(&id).to_owned();
    // A team deletes its own snapshots and nothing else: not another
    // team's, and not an operator's template every team uses. A principal
    // also deletes the templates it built, which are its own by their name.
    if let Some(mine) = &team.0 {
        let nodes = match control.store.nodes().await {
            Ok(nodes) => nodes,
            Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
        };
        let Some(resolved) =
            team.resolve_template(&id, |name| nodes.iter().any(|node| node.offers(name)))
        else {
            return api_error(StatusCode::NOT_FOUND, format!("no snapshot {id}"));
        };
        name = resolved;
        let built = team
            .template_prefix()
            .is_some_and(|prefix| name.starts_with(&prefix))
            && nodes.iter().any(|node| node.offers(&name));
        let owned = built
            || nodes.iter().any(|node| {
                node.template_metadata
                    .get(&name)
                    .is_some_and(|info| info.team.as_ref() == Some(mine))
            });
        if !owned {
            return api_error(StatusCode::NOT_FOUND, format!("no snapshot {id}"));
        }
    }
    // The name is a request's, and one segment of the path: encoded, it cannot
    // be anything else.
    let Ok(url) = node_url("http://node", &["templates", &name]) else {
        return api_error(StatusCode::BAD_REQUEST, "invalid snapshot ID");
    };
    let path = url.path().to_owned();
    // The node checks the delete against the team it is told, as it does its
    // own snapshots: an administrator's goes with no team.
    let answers = match on_every_node_for(&control, Method::DELETE, &path, team.0.as_ref()).await {
        Ok(answers) => answers,
        Err((status, message)) => return api_error(status, message),
    };
    if answers.iter().any(|(_, status, _)| *status == 204) {
        StatusCode::NO_CONTENT.into_response()
    } else if let Some((_, _, answer)) = answers.iter().find(|(_, s, _)| *s == 409) {
        (StatusCode::CONFLICT, Json(answer.clone())).into_response()
    } else {
        api_error(StatusCode::NOT_FOUND, format!("no snapshot {id}"))
    }
}

/// The node a template's builds run on: chosen from the template's name by
/// rendezvous hashing over the live nodes, so every control plane chooses
/// the same one, and every call of one build -- its upload links, uploads,
/// start and status -- reaches the node that holds it.
async fn builder(
    control: &ControlPlane,
    template: &str,
) -> Result<crate::model::NodeInfo, (StatusCode, String)> {
    let nodes = control
        .store
        .nodes()
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    let template = crate::model::untagged(template);
    nodes
        .into_iter()
        .max_by_key(|node| fnv1a(&[template.as_bytes(), b"\0", node.id.as_bytes()]))
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "no node is alive".to_string(),
            )
        })
}

/// FNV-1a: stable across processes and releases, as a choice every
/// control plane must agree on has to be.
fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in *part {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// E2B's template build calls, to the template's build node. The body is
/// streamed through, not buffered: an upload may be large. The host the
/// caller reached is passed on, so the upload links a node makes point
/// back here.
///
/// A key that is not an administrator names templates in its own scope: a
/// principal's builds are made, found, started and read under
/// [`TeamId::template_prefix`](crate::ownership::TeamId::template_prefix) before the name the caller gave, and a name
/// under another scope is refused. The node's namespace is node-wide and a
/// build has no owner there, so the scope is in the name, and a build's ID
/// is checked to be one of the caller's before a call that names it.
/// The upload `PUT` carries no key and is the node's to check, by its token.
async fn to_builder(
    State(control): State<Arc<ControlPlane>>,
    team: Option<Extension<crate::ownership::RequestTeam>>,
    method: Method,
    mut uri: axum::http::Uri,
    mut headers: HeaderMap,
    body: Body,
) -> Response {
    // `None` for an administrator, and for the upload, which has no key.
    let team = team
        .map(|Extension(team)| team)
        .filter(|team| team.0.is_some());
    let path = uri.path().to_owned();
    let (template, body) = if path == "/v3/templates" {
        // The name is in the body, which is small.
        let mut bytes = match axum::body::to_bytes(body, 1 << 20).await {
            Ok(bytes) => bytes,
            Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
        };
        let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        let field = if parsed["name"].is_string() {
            "name"
        } else {
            "alias"
        };
        let mut name = parsed[field].as_str().unwrap_or_default().to_string();
        if let Some(team) = &team {
            if !team.may_name_template(crate::model::untagged(&name)) {
                return api_error(StatusCode::FORBIDDEN, RESERVED_TEMPLATE);
            }
            if let Some(prefix) = team.template_prefix() {
                if !name.is_empty() && !name.starts_with(&prefix) {
                    // The tag, if any, stays where the node reads it.
                    let tag = name
                        .rsplit('/')
                        .next()
                        .and_then(|last| last.split_once(':'))
                        .map(|(_, tag)| format!(":{tag}"))
                        .unwrap_or_default();
                    name = format!("{prefix}{}{tag}", crate::model::untagged(&name));
                    bytes = with_field(&bytes, field, &name);
                    headers.remove("content-length");
                }
            }
        }
        (name, reqwest::Body::from(bytes))
    } else {
        // `/templates/{id}/..` or `/v2/templates/{id}/..`.
        let at = if path.starts_with("/v2/") { 3 } else { 2 };
        let mut segments: Vec<String> = path.split('/').map(str::to_owned).collect();
        let mut name = segments.get(at).cloned().unwrap_or_default();
        // Streamed, unless it is a build's start by a principal: that is read
        // for the template it starts from.
        let reads_base = team.is_some() && path.starts_with("/v2/") && method == Method::POST;
        let mut body = Some(body);
        let mut forwarded = None;
        if let Some(team) = &team {
            if name.contains('%') {
                return api_error(StatusCode::BAD_REQUEST, "invalid template ID");
            }
            if !team.may_name_template(crate::model::untagged(&name)) {
                return api_error(StatusCode::NOT_FOUND, format!("no template {name}"));
            }
            if let Some(prefix) = team.template_prefix() {
                if !name.is_empty() && !name.starts_with(&prefix) {
                    name = format!("{prefix}{}", crate::model::untagged(&name));
                    segments[at].clone_from(&name);
                    let mut rewritten = segments.join("/");
                    if let Some(query) = uri.query() {
                        rewritten = format!("{rewritten}?{query}");
                    }
                    match rewritten.parse() {
                        Ok(rewritten) => uri = rewritten,
                        Err(_) => return api_error(StatusCode::BAD_REQUEST, "invalid template ID"),
                    }
                }
            }
            // Starting from a template: the principal's own of that name
            // first, and never another scope's.
            if let (true, Some(unread)) = (reads_base, body.take()) {
                let bytes = match axum::body::to_bytes(unread, 8 << 20).await {
                    Ok(bytes) => bytes,
                    Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
                };
                let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
                let nodes = match control.store.nodes().await {
                    Ok(nodes) => nodes,
                    Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
                };
                forwarded = Some(match parsed["fromTemplate"].as_str() {
                    Some(base) => {
                        match team.resolve_template(base, |name| {
                            nodes.iter().any(|node| node.offers_to(name, team))
                        }) {
                            Some(resolved) => {
                                headers.remove("content-length");
                                reqwest::Body::from(with_field(&bytes, "fromTemplate", &resolved))
                            }
                            None => {
                                return api_error(
                                    StatusCode::BAD_REQUEST,
                                    format!("no template {base:?}"),
                                )
                            }
                        }
                    }
                    None => reqwest::Body::from(bytes),
                });
            }
        }
        let body = forwarded.unwrap_or_else(|| {
            reqwest::Body::wrap_stream(body.unwrap_or_else(Body::empty).into_data_stream())
        });
        (name, body)
    };
    let node = match builder(&control, &template).await {
        Ok(node) => node,
        Err((status, message)) => return api_error(status, message),
    };
    // A build is named by its ID alone; the node does not look at the
    // template beside it. Whose it is, is what the node says it built.
    if team.is_some() {
        if let Some((_, build)) = path.split_once("/builds/") {
            let build = build.split('/').next().unwrap_or_default();
            if !build_is_of(&control, &node, crate::model::untagged(&template), build).await {
                return api_error(StatusCode::NOT_FOUND, format!("no build {build}"));
            }
        }
    }
    // The node scopes uploads and builds by the team the caller acts for. A
    // key's team goes along; the upload `PUT`, which has no key, goes without
    // one and is scoped by the token its link was issued with.
    let team = team.as_ref().and_then(|team| team.0.as_ref());
    relay_with_team(&control, &node, &method, &uri, &headers, body, team).await
}

/// Whether `node` holds the build `build` of the template `template`.
async fn build_is_of(
    control: &ControlPlane,
    node: &crate::model::NodeInfo,
    template: &str,
    build: &str,
) -> bool {
    let path = format!("/templates/{template}/builds/{build}/status");
    if !forwards_verbatim(&path) {
        return false;
    }
    let mut request = control.http.get(format!("{}{path}", node.api));
    if let Some(token) = &control.config.cluster_token {
        request = request.header(CLUSTER_TOKEN_HEADER, token);
    }
    let Ok(response) = request.send().await else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    response
        .json::<Value>()
        .await
        .is_ok_and(|answer| answer["templateID"].as_str() == Some(template))
}

/// Why a name is refused.
const RESERVED_TEMPLATE: &str = "that template name is under another principal's scope";

/// `body` with the JSON field `field` set to `value`; as it was if it is
/// not a JSON object.
fn with_field(body: &Bytes, field: &str, value: &str) -> Bytes {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(mut object)) => {
            object.insert(field.to_owned(), json!(value));
            serde_json::to_vec(&Value::Object(object)).map_or_else(|_| body.clone(), Bytes::from)
        }
        _ => body.clone(),
    }
}

/// Pass one request to `node`, both bodies streamed: an upload or a download
/// may be large. The host the caller reached goes along, so links a node makes
/// point back here; so does a bearer token, but only to the volume content
/// API, which authenticates with it (see [`forwards_authorization`]). `team`,
/// if any, is the team the caller acts for, which the node scopes by.
async fn relay_with_team(
    control: &ControlPlane,
    node: &crate::model::NodeInfo,
    method: &Method,
    uri: &axum::http::Uri,
    headers: &HeaderMap,
    body: reqwest::Body,
    team: Option<&crate::ownership::TeamId>,
) -> Response {
    let path_and_query = uri.path_and_query().map_or(uri.path(), |p| p.as_str());
    if !forwards_verbatim(path_and_query) {
        return api_error(StatusCode::BAD_REQUEST, "invalid request path");
    }
    let reqwest_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut request = control
        .http
        .request(reqwest_method, format!("{}{path_and_query}", node.api))
        .body(body);
    for name in ["content-type", "content-length"] {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value.as_bytes());
        }
    }
    if let Some(value) = headers
        .get("authorization")
        .filter(|value| forwards_authorization(uri.path(), value.as_bytes()))
    {
        request = request.header("authorization", value.as_bytes());
    }
    if let Some(host) = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get("host"))
    {
        request = request.header("x-forwarded-host", host.as_bytes());
    }
    if let Some(proto) = headers.get("x-forwarded-proto") {
        request = request.header("x-forwarded-proto", proto.as_bytes());
    }
    if let Some(team) = team {
        request = request.header(crate::ownership::TEAM_HEADER, team.as_str());
    }
    if let Some(token) = &control.config.cluster_token {
        request = request.header(CLUSTER_TOKEN_HEADER, token);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(e) => return hidden(StatusCode::BAD_GATEWAY, format!("{}: {e}", node.id)),
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = response.headers().get("content-type").cloned();
    let kept = kept_node_headers(response.headers());
    let mut out = Response::new(Body::from_stream(response.bytes_stream()));
    *out.status_mut() = status;
    if let Some(value) = content_type {
        out.headers_mut().insert("content-type", value);
    }
    for (name, value) in kept {
        out.headers_mut().insert(name, value);
    }
    out
}

/// A volume's calls -- its API and its content API -- to the node chosen
/// for it by rendezvous over its ID, which its name determines: a create
/// and every call after it meet on the same node. With a shared snapshot
/// store every node holds every volume, and the choice only spreads load.
async fn to_volume_node(
    State(control): State<Arc<ControlPlane>>,
    team: Option<Extension<crate::ownership::RequestTeam>>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let path = uri.path();
    let (id, body) = if path == "/volumes" {
        let bytes = match axum::body::to_bytes(body, 1 << 16).await {
            Ok(bytes) => bytes,
            Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
        };
        let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        let name = parsed["name"].as_str().unwrap_or_default();
        let team = team.as_ref().and_then(|Extension(team)| team.0.as_ref());
        (
            crate::model::team_volume_id(team, name),
            reqwest::Body::from(bytes),
        )
    } else {
        // /volumes/{id} and /volumecontent/{id}/...
        let id = path.split('/').nth(2).unwrap_or_default().to_string();
        (id, reqwest::Body::wrap_stream(body.into_data_stream()))
    };
    let node = match builder(&control, &id).await {
        Ok(node) => node,
        Err((status, message)) => return api_error(status, message),
    };
    // The volume API carries the caller's team, which the node checks; the
    // content API is the volume's own token and carries none. Taken from
    // authentication, never from the request: a client's copy of the
    // header is not forwarded.
    let team = team.and_then(|Extension(team)| team.0);
    relay_with_team(
        &control,
        &node,
        &method,
        &uri,
        &headers,
        body,
        team.as_ref(),
    )
    .await
}

/// Any method but `PUT` on `/sandboxes/{id}/network`: refused here, as JSON,
/// since the node would answer with an empty body.
async fn network_method_not_allowed() -> Response {
    let mut response = api_error(
        StatusCode::METHOD_NOT_ALLOWED,
        "only PUT is served on /sandboxes/{id}/network",
    );
    response
        .headers_mut()
        .insert(axum::http::header::ALLOW, HeaderValue::from_static("PUT"));
    response
}

/// `GET /sandboxes/metrics`: each sandbox's latest sample, from whichever
/// node runs it.
async fn sandboxes_metrics(
    State(control): State<Arc<ControlPlane>>,
    Extension(access): Extension<SandboxAccess>,
    uri: axum::http::Uri,
) -> Response {
    let path = uri
        .path_and_query()
        .map_or("/sandboxes/metrics", axum::http::uri::PathAndQuery::as_str);
    // Only the sandboxes this caller may reach. Nodes report every sandbox
    // they run, so the store says which those are.
    let reachable: Option<std::collections::HashSet<String>> = match &access {
        SandboxAccess::All => None,
        _ => match control.store.sandboxes().await {
            Ok(records) => Some(
                records
                    .into_iter()
                    .filter(|record| access.allows(record))
                    .map(|record| record.sandbox_id)
                    .collect(),
            ),
            Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
        },
    };
    let answers = match on_every_node(&control, Method::GET, path).await {
        Ok(answers) => answers,
        Err((status, message)) => return api_error(status, message),
    };
    let mut merged = serde_json::Map::new();
    for (_, status, answer) in answers {
        if status == 200 {
            if let Some(found) = answer["sandboxes"].as_object() {
                merged.extend(
                    found
                        .iter()
                        .filter(|(id, _)| reachable.as_ref().is_none_or(|ids| ids.contains(*id)))
                        .map(|(id, value)| (id.clone(), value.clone())),
                );
            }
        }
    }
    Json(json!({ "sandboxes": merged })).into_response()
}

/// `GET /volumes`: every live node's volumes, once each -- the caller's
/// team's only, when it has one.
async fn list_volumes(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
) -> Response {
    let answers = match on_every_node(&control, Method::GET, "/volumes").await {
        Ok(answers) => answers,
        Err((status, message)) => return api_error(status, message),
    };
    // With no node answering, an empty list would say "no volumes" when the
    // truth is "no node to ask": answer that instead.
    if !answers.iter().any(|(_, status, _)| *status == 200) {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no live node answered the volume list",
        );
    }
    let mut merged: BTreeMap<String, Value> = BTreeMap::new();
    for (_, status, answer) in answers {
        if status == 200 {
            for volume in answer.as_array().cloned().unwrap_or_default() {
                let owner = volume["teamID"]
                    .as_str()
                    .and_then(|t| crate::ownership::TeamId::parse(t).ok());
                if !team.sees(owner.as_ref()) {
                    continue;
                }
                if let Some(id) = volume["volumeID"].as_str() {
                    merged.entry(id.to_string()).or_insert(volume);
                }
            }
        }
    }
    Json(merged.into_values().collect::<Vec<_>>()).into_response()
}

/// Every machine on every live node, with the node holding it.
///
/// A machine's disk is on one node, and no store records which: the nodes
/// are asked. So the answer survives a control plane restarting, and is
/// never out of step with the node. `complete` is false when a node that
/// may hold machines did not answer, so a machine not found here may still
/// exist.
struct MachineInventory {
    machines: Vec<(crate::model::NodeInfo, Value)>,
    nodes: Vec<crate::model::NodeInfo>,
    complete: bool,
}

async fn machine_inventory(
    control: &ControlPlane,
) -> Result<MachineInventory, (StatusCode, String)> {
    let nodes = control
        .store
        .nodes()
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
    let mut machines = Vec::new();
    let mut complete = true;
    for node in &nodes {
        let mut request = control.http.get(format!("{}/machines", node.api));
        if let Some(token) = &control.config.cluster_token {
            request = request.header(CLUSTER_TOKEN_HEADER, token);
        }
        let listed = match request.send().await {
            // A node that cannot run machines says so; it holds none.
            Ok(response) if response.status() == StatusCode::NOT_IMPLEMENTED => Some(Vec::new()),
            Ok(response) if response.status().is_success() => response
                .json::<Value>()
                .await
                .ok()
                .and_then(|answer| answer.as_array().cloned()),
            _ => None,
        };
        match listed {
            Some(listed) => machines.extend(listed.into_iter().map(|m| (node.clone(), m))),
            None => complete = false,
        }
    }
    Ok(MachineInventory {
        machines,
        nodes,
        complete,
    })
}

/// Whether `id` is a machine's ID as nodes make them: `vm-` and 16 hex
/// digits. Checked before any node is asked, so a request names no other
/// path on a node.
#[must_use]
pub fn is_machine_id(id: &str) -> bool {
    id.len() == 19
        && id.starts_with("vm-")
        && id[3..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The team a node says a machine belongs to.
fn machine_team(machine: &Value) -> Option<crate::ownership::TeamId> {
    machine["teamID"]
        .as_str()
        .and_then(|team| crate::ownership::TeamId::parse(team).ok())
}

impl MachineInventory {
    /// The node holding the machine `reference` names for `team`: one of the
    /// caller's own by name, or any the caller may see by its ID.
    fn locate(
        &self,
        team: &crate::ownership::RequestTeam,
        reference: &str,
    ) -> Option<&crate::model::NodeInfo> {
        let visible = || {
            self.machines
                .iter()
                .filter(|(_, machine)| team.sees(machine_team(machine).as_ref()))
        };
        visible()
            .find(|(_, machine)| {
                machine["name"].as_str() == Some(reference) && machine_team(machine) == team.0
            })
            .or_else(|| {
                visible().find(|(_, machine)| machine["machineID"].as_str() == Some(reference))
            })
            .map(|(node, _)| node)
    }
}

/// `GET /machines`: every live node's machines the caller may see, each with
/// the node holding it.
async fn list_machines(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
) -> Response {
    let inventory = match machine_inventory(&control).await {
        Ok(inventory) => inventory,
        Err((status, message)) => return api_error(status, message),
    };
    let listed: Vec<Value> = inventory
        .machines
        .into_iter()
        .filter(|(_, machine)| team.sees(machine_team(machine).as_ref()))
        .map(|(node, mut machine)| {
            machine["nodeID"] = json!(node.id);
            machine
        })
        .collect();
    Json(listed).into_response()
}

/// `POST /machines`: on the node with the most room that offers its
/// template, or the one `nodeID` names. Refused while any node that may hold
/// machines is not answering, since the name may be taken there.
async fn create_machine(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let bytes = match axum::body::to_bytes(body, 1 << 16).await {
        Ok(bytes) => bytes,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    let name = parsed["name"].as_str().unwrap_or_default();
    let requested = parsed["templateID"].as_str().unwrap_or("base");
    let inventory = match machine_inventory(&control).await {
        Ok(inventory) => inventory,
        Err((status, message)) => return api_error(status, message),
    };
    if !inventory.complete {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "a node is not answering; a machine of this name may exist there",
        );
    }
    let Some(resolved) = team.resolve_template(requested, |candidate| {
        inventory.nodes.iter().any(|node| node.offers(candidate))
    }) else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("no live node offers template {requested}"),
        );
    };
    let bytes = if resolved == crate::model::untagged(requested) {
        bytes
    } else {
        with_field(&bytes, "templateID", &resolved)
    };
    let template = resolved.as_str();
    let taken = inventory.machines.iter().any(|(_, machine)| {
        machine["name"].as_str() == Some(name) && machine_team(machine) == team.0
    });
    if taken {
        return api_error(StatusCode::CONFLICT, format!("machine {name} exists"));
    }
    let pinned = parsed["nodeID"].as_str();
    let vm_only = parsed["cpuCount"].as_u64().is_some_and(|c| c > 1)
        || parsed.get("image").is_some_and(|v| !v.is_null())
        || parsed.get("desktop").is_some_and(|v| !v.is_null());
    let eligible: Vec<_> = inventory
        .nodes
        .iter()
        .filter(|node| pinned.is_none_or(|id| node.id == id))
        .filter(|node| node.offers_to(template, &team))
        .collect();
    let prefer_vm = vm_only && pinned.is_none() && eligible.iter().any(|node| !node.wasm);
    let node = eligible
        .into_iter()
        .filter(|node| !prefer_vm || !node.wasm)
        .max_by_key(|node| node.capacity.saturating_sub(node.running));
    let Some(node) = node else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            match pinned {
                Some(id) => format!("node {id} is not alive or does not offer template {template}"),
                None => format!("no live node offers template {template}"),
            },
        );
    };
    let mut response = relay_with_team(
        &control,
        node,
        &method,
        &uri,
        &headers,
        reqwest::Body::from(bytes),
        team.0.as_ref(),
    )
    .await;
    if let Ok(value) = axum::http::HeaderValue::from_str(&node.id) {
        response.headers_mut().insert("x-ih2-node", value);
    }
    response
}

/// Everything else under `/machines/{name}`, to the node holding the
/// machine. One that is not the caller's answers as one that does not exist.
async fn to_machine_node(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let reference = uri.path().split('/').nth(2).unwrap_or_default();
    let inventory = match machine_inventory(&control).await {
        Ok(inventory) => inventory,
        Err((status, message)) => return api_error(status, message),
    };
    let Some(node) = inventory.locate(&team, reference) else {
        return if inventory.complete {
            api_error(StatusCode::NOT_FOUND, format!("no machine {reference}"))
        } else {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "a node is not answering; the machine may be there",
            )
        };
    };
    relay_with_team(
        &control,
        node,
        &method,
        &uri,
        &headers,
        reqwest::Body::wrap_stream(body.into_data_stream()),
        team.0.as_ref(),
    )
    .await
}

/// `GET /templates/aliases/{alias}`: whether a live node offers a template
/// of that name.
async fn template_alias(
    State(control): State<Arc<ControlPlane>>,
    Extension(team): Extension<crate::ownership::RequestTeam>,
    Path(alias): Path<String>,
) -> Response {
    let nodes = match control.store.nodes().await {
        Ok(nodes) => nodes,
        Err(e) => return hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let name = crate::model::untagged(&alias);
    let resolved =
        team.resolve_template(name, |candidate| nodes.iter().any(|n| n.offers(candidate)));
    match resolved {
        Some(resolved) if nodes.iter().any(|n| n.offers_to(&resolved, &team)) => {
            Json(json!({ "templateID": resolved, "public": false })).into_response()
        }
        _ => api_error(StatusCode::NOT_FOUND, format!("no template {name}")),
    }
}

/// `GET /.well-known/jwks.json`: every live node's workload-token key, once
/// each -- nodes sharing a key publish the same `kid`.
async fn jwks(State(control): State<Arc<ControlPlane>>) -> Response {
    match control.store.nodes().await {
        Ok(nodes) => {
            let mut seen = std::collections::BTreeSet::new();
            let keys: Vec<Value> = nodes
                .into_iter()
                .filter_map(|n| n.jwk)
                .filter(|jwk| seen.insert(jwk["kid"].to_string()))
                .collect();
            Json(json!({ "keys": keys })).into_response()
        }
        Err(e) => hidden(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

/// `GET /.well-known/openid-configuration`, when an issuer is configured.
async fn openid_configuration(State(control): State<Arc<ControlPlane>>) -> Response {
    let Some(issuer) = &control.config.identity_issuer else {
        return api_error(
            StatusCode::NOT_FOUND,
            "no --identity-issuer: this control plane is not an OIDC issuer",
        );
    };
    let base = issuer.trim_end_matches('/');
    Json(json!({
        "issuer": issuer,
        "jwks_uri": format!("{base}/.well-known/jwks.json"),
        "response_types_supported": ["id_token"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["ES256"],
    }))
    .into_response()
}

/// `GET /ui`: the operator's view -- nodes, sandboxes, events. One static
/// page that calls this API with a key the viewer enters.
async fn ui() -> Response {
    (
        [
            ("content-type", "text/html; charset=utf-8"),
            // The page talks only to this origin and loads nothing else.
            (
                "content-security-policy",
                "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src data:",
            ),
        ],
        include_str!("ui.html"),
    )
        .into_response()
}

// ── Envd routing ────────────────────────────────────────────────────────────

/// Routes a sandbox's envd traffic to its node's proxy.
///
/// Answers from a short cache, because an SDK makes a call per operation and
/// a store round trip per call is the latency of every command. Short
/// because a stale answer routes to a node that no longer has the sandbox,
/// which then says so -- a failed call, not a misdirected one.
pub struct ClusterRoutes {
    store: Arc<dyn ClusterStore>,
    web_access: Option<Arc<crate::web_access::WebAccessPolicy>>,
    /// Single sign-on for guest URLs; see `sso_guest`.
    guest_sso: Option<Arc<crate::sso_login::SsoLogin>>,
    cache: Mutex<HashMap<String, (SocketAddr, Instant)>>,
    ttl: Duration,
    backend_tls: Option<(
        Arc<rustls::ClientConfig>,
        rustls::pki_types::ServerName<'static>,
    )>,
    /// How to ask nodes for a machine, which the store does not record: a
    /// machine's port published with `proxy` is reached through this proxy
    /// too, behind its logins. See `with_machines`.
    machines: Option<(reqwest::Client, Option<String>)>,
    /// The cluster token, proven to each node's proxy on every connection to
    /// it. See `with_proxy_token`.
    proxy_token: Option<String>,
}

impl ClusterRoutes {
    /// Prove the cluster token to a node's proxy at the start of every
    /// connection to it (`ih2_api::sandbox_proxy::build_preamble`). A node that
    /// holds the same token refuses a proxy connection without it.
    #[must_use]
    pub fn with_proxy_token(mut self, cluster_token: Option<String>) -> Self {
        self.proxy_token = cluster_token.filter(|t| !t.is_empty());
        self
    }

    #[must_use]
    pub fn new(store: Arc<dyn ClusterStore>, ttl: Duration) -> Self {
        Self {
            store,
            web_access: None,
            guest_sso: None,
            cache: Mutex::new(HashMap::new()),
            ttl,
            backend_tls: None,
            machines: None,
            proxy_token: None,
        }
    }

    /// Route `{port}-{machineID}` to the node that has the machine, asking
    /// each node with `http` and the cluster token. The node's own proxy
    /// then answers only for a port its machine published with `proxy`.
    #[must_use]
    pub fn with_machines(mut self, http: reqwest::Client, cluster_token: Option<String>) -> Self {
        self.machines = Some((http, cluster_token));
        self
    }

    /// The proxy of the node that has the machine `id`, when one says so.
    async fn machine_node(&self, id: &str) -> Option<SocketAddr> {
        let (http, token) = self.machines.as_ref()?;
        if !crate::control::is_machine_id(id) {
            return None;
        }
        for node in self.store.nodes().await.ok()? {
            let Ok(url) = crate::control::node_url(&node.api, &["machines", id]) else {
                continue;
            };
            let mut request = http.get(url).timeout(Duration::from_secs(5));
            if let Some(token) = token {
                request = request.header(CLUSTER_TOKEN_HEADER, token);
            }
            if let Ok(response) = request.send().await {
                if response.status().is_success() {
                    return Some(node.proxy);
                }
            }
        }
        None
    }

    /// Require a signed-in member on guest application URLs, who may view the
    /// sandbox, and tell the guest who they are. Alongside `with_web_access`,
    /// a browser may use either.
    #[must_use]
    pub fn with_guest_sso(mut self, sso: Arc<crate::sso_login::SsoLogin>) -> Self {
        self.guest_sso = Some(sso);
        self
    }

    /// Require dedicated browser credentials on guest application URLs.
    #[must_use]
    pub fn with_web_access(mut self, policy: Arc<crate::web_access::WebAccessPolicy>) -> Self {
        self.web_access = Some(policy);
        self
    }

    /// Relay to nodes' proxies over mutual TLS.
    ///
    /// # Errors
    ///
    /// The certificate and key do not go together.
    pub fn with_mtls(mut self, mtls: &crate::mtls::Mtls) -> std::io::Result<Self> {
        self.backend_tls = Some((Arc::new(mtls.client_config()?), mtls.node_name().clone()));
        Ok(self)
    }
}

#[async_trait::async_trait]
impl ih2_api::sandbox_proxy::SandboxRoutes for ClusterRoutes {
    fn prepare_response(&self, _sandbox: &str, port: u16, headers: &mut HeaderMap) {
        if (self.web_access.is_some() || self.guest_sso.is_some())
            && port != ih2_api::sandbox_proxy::ENVD_PORT
        {
            headers.insert(
                axum::http::header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
        }
    }
    fn authorize_request(
        &self,
        sandbox: &str,
        port: u16,
        headers: &mut HeaderMap,
    ) -> Result<(), ih2_api::sandbox_proxy::ProxyAccessDenied> {
        let Some(policy) = &self.web_access else {
            return Ok(());
        };
        headers.remove(crate::web_access::IDENTITY_HEADER);
        // Envd already requires its per-sandbox access token. Browser policy
        // protects guest application URLs without changing E2B SDK transport.
        if port == ih2_api::sandbox_proxy::ENVD_PORT {
            return Ok(());
        }
        let denied = || ih2_api::sandbox_proxy::ProxyAccessDenied {
            challenge: Some("Basic realm=\"IronHypervisor sandbox\", charset=\"UTF-8\""),
        };
        let subject = policy
            .identity(headers, sandbox, chrono::Utc::now().timestamp())
            .ok_or_else(denied)?;
        headers.remove(axum::http::header::AUTHORIZATION);
        headers.insert(
            crate::web_access::IDENTITY_HEADER,
            subject.parse().map_err(|_| denied())?,
        );
        Ok(())
    }
    async fn intercept(
        &self,
        _sandbox: &str,
        port: u16,
        uri: &axum::http::Uri,
        headers: &HeaderMap,
    ) -> Option<ih2_api::sandbox_proxy::ProxyAnswer> {
        let sso = self.guest_sso.as_ref()?;
        if port == ih2_api::sandbox_proxy::ENVD_PORT {
            return None;
        }
        crate::sso_guest::intercept(
            sso,
            self.store.as_ref(),
            uri,
            headers,
            self.web_access.is_some(),
        )
        .await
    }

    async fn admit_request(
        &self,
        sandbox: &str,
        port: u16,
        headers: &mut HeaderMap,
    ) -> Result<(), ih2_api::sandbox_proxy::ProxyAccessDenied> {
        // A signed-in member's pass first: the guest never sees it, and is
        // told only the verified email. With guest SSO on and no web access
        // file, a request with no valid pass is refused -- never forwarded
        // as if no policy applied.
        if let Some(sso) = self.guest_sso.as_ref() {
            if port != ih2_api::sandbox_proxy::ENVD_PORT {
                headers.remove(crate::web_access::IDENTITY_HEADER);
                match crate::sso_guest::admit(sso, self.store.as_ref(), sandbox, headers).await {
                    crate::sso_guest::Admission::Member(email) => {
                        let identity = email.parse().map_err(|_| {
                            ih2_api::sandbox_proxy::ProxyAccessDenied { challenge: None }
                        })?;
                        headers.insert(crate::web_access::IDENTITY_HEADER, identity);
                        return Ok(());
                    }
                    crate::sso_guest::Admission::Refused | crate::sso_guest::Admission::None
                        if self.web_access.is_none() =>
                    {
                        return Err(ih2_api::sandbox_proxy::ProxyAccessDenied { challenge: None });
                    }
                    _ => {}
                }
            }
        }
        // Existing operator scopes and envd token transport retain their policy.
        let denied = match self.authorize_request(sandbox, port, headers) {
            Ok(()) => return Ok(()),
            Err(denied) => denied,
        };
        let Some(policy) = &self.web_access else {
            return Err(denied);
        };
        let Some(subject) = policy.grant_identity(headers, chrono::Utc::now().timestamp()) else {
            return Err(denied);
        };
        let snapshot = tokio::time::timeout(
            Duration::from_secs(5),
            self.store.web_sharing_snapshot(sandbox),
        )
        .await;
        let Ok(Ok(Some((record, sharing)))) = snapshot else {
            return Err(denied);
        };
        let now = chrono::Utc::now().timestamp();
        // Rotation, expiry and delegation changes during the await must deny.
        if policy.grant_identity(headers, now).as_deref() != Some(subject.as_str())
            || !sharing.allows(&record, &subject, now)
        {
            return Err(denied);
        }
        let identity = subject
            .parse()
            .map_err(|_| ih2_api::sandbox_proxy::ProxyAccessDenied {
                challenge: Some("Basic realm=\"IronHypervisor sandbox\", charset=\"UTF-8\""),
            })?;
        headers.remove(axum::http::header::AUTHORIZATION);
        headers.insert(crate::web_access::IDENTITY_HEADER, identity);
        Ok(())
    }
    async fn resolve_hostname(&self, authority: &str) -> Option<(u16, String)> {
        if authority.contains('@') {
            return None;
        }
        let authority = authority.parse::<axum::http::uri::Authority>().ok()?;
        let name = DomainName::parse(authority.host()).ok()?;
        let binding = self.store.domain(&name).await.ok()??;
        // Do not let the node-address cache keep a deleted sandbox's alias alive.
        self.store.sandbox(binding.sandbox_id()).await.ok()??;
        Some((binding.port(), binding.sandbox_id().to_owned()))
    }

    async fn resolve(&self, sandbox: &str, _port: u16) -> Option<SocketAddr> {
        if let Some((addr, at)) = self.cache.lock().get(sandbox) {
            if at.elapsed() < self.ttl {
                return Some(*addr);
            }
        }
        let Some(record) = self.store.sandbox(sandbox).await.ok()? else {
            // Not a sandbox: a machine, when a node has one by this ID.
            let node = self.machine_node(sandbox).await?;
            let mut cache = self.cache.lock();
            if cache.len() > 10_000 {
                cache.clear();
            }
            cache.insert(sandbox.to_string(), (node, Instant::now()));
            return Some(node);
        };
        let node = match self.store.node(&record.node_id).await.ok()? {
            Some(node) => node,
            // Paused into shared storage, on a node that has gone: any
            // matching-backend node resumes it, and its proxy does so for the
            // request that asks.
            None if record.survives_its_node() => {
                let nodes: Vec<_> = self
                    .store
                    .nodes()
                    .await
                    .ok()?
                    .into_iter()
                    .filter(|n| n.wasm == record.wasm)
                    .collect();
                let chosen = candidates(&nodes).into_iter().next();
                chosen.or_else(|| nodes.into_iter().next())?
            }
            None => return None,
        };
        let mut cache = self.cache.lock();
        if cache.len() > 10_000 {
            cache.clear();
        }
        cache.insert(sandbox.to_string(), (node.proxy, Instant::now()));
        Some(node.proxy)
    }

    /// The cached node did not answer -- gone, with the sandbox paused into
    /// shared storage for another to resume -- so the next look goes to the
    /// store rather than waiting out the cache.
    async fn forget(&self, sandbox: &str) {
        self.cache.lock().remove(sandbox);
    }

    fn backend_tls(
        &self,
    ) -> Option<(
        Arc<rustls::ClientConfig>,
        rustls::pki_types::ServerName<'static>,
    )> {
        self.backend_tls.clone()
    }

    fn backend_preamble(&self) -> Option<Vec<u8>> {
        self.proxy_token
            .as_deref()
            .map(ih2_api::sandbox_proxy::build_preamble)
    }
}

#[cfg(test)]
mod access_audit_tests {
    use super::*;

    /// The control plane proves the cluster token to a node's proxy on every
    /// connection it relays: a line a node holding that token accepts, and
    /// nobody else's does.
    #[test]
    fn the_relay_sends_a_line_only_the_cluster_token_makes() {
        use ih2_api::sandbox_proxy::{PreambleVerifier, SandboxRoutes};
        let store = || -> Arc<dyn ClusterStore> { Arc::new(crate::store::MemoryStore::new()) };
        let now = chrono::Utc::now().timestamp();

        let routes = ClusterRoutes::new(store(), Duration::from_secs(1))
            .with_proxy_token(Some("cluster-token".into()));
        let first = routes
            .backend_preamble()
            .expect("a tokened relay sends a line");
        let second = routes.backend_preamble().expect("every connection");
        assert_ne!(first, second, "a fresh nonce each time");
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap().trim_end().to_owned();
        assert!(first.ends_with(b"\r\n"));
        let node = PreambleVerifier::new("cluster-token");
        assert!(node.verify(&text(&first), now));
        assert!(node.verify(&text(&second), now));
        assert!(!node.verify(&text(&first), now), "no replay");
        assert!(
            !PreambleVerifier::new("a-different-token")
                .verify(&text(&routes.backend_preamble().unwrap()), now),
            "another token's node refuses it"
        );

        let untokened = ClusterRoutes::new(store(), Duration::from_secs(1));
        assert!(untokened.backend_preamble().is_none());
        let empty = ClusterRoutes::new(store(), Duration::from_secs(1))
            .with_proxy_token(Some(String::new()));
        assert!(empty.backend_preamble().is_none());
    }

    #[test]
    fn only_a_machine_s_own_id_shape_is_asked_of_nodes() {
        assert!(is_machine_id("vm-4fdb792117677a5d"));
        for id in [
            "",
            "vm-",
            "vm-4fdb792117677a5",
            "vm-4fdb792117677a5d0",
            "vm-4FDB792117677A5D",
            "vm-4fdb79211767/a5d",
            "vm-../../machines/x",
            "sbx-4fdb792117677a5d",
            "web-01",
        ] {
            assert!(!is_machine_id(id), "{id}");
        }
    }
    #[test]
    fn pending_page_refuses_capabilities_and_malformed_pagination() {
        let page =
            json!({"registrations":[{"sandboxID":"sbx-001","kind":"unnamed"}],"nextCursor":null});
        assert!(valid_pending_page(&page, None));
        assert!(valid_pending_page(
            &json!({"registrations":[],"nextCursor":null}),
            None
        ));
        let mut cases = Vec::new();
        let mut value = page.clone();
        value["envdAccessToken"] = json!("secret");
        cases.push(value);
        let mut value = page.clone();
        value["registrations"][0]["envdAccessToken"] = json!("secret");
        cases.push(value);
        let mut value = page.clone();
        value["registrations"][0]["kind"] = json!("other");
        cases.push(value);
        let mut value = page.clone();
        value["registrations"][0]["sandboxID"] = json!("bad/id");
        cases.push(value);
        let mut value = page.clone();
        value["nextCursor"] = json!("sbx-001");
        cases.push(value);
        cases.push(json!({"registrations":[]}));
        cases.push(json!({"registrations":[{"sandboxID":"sbx-001","kind":"unnamed"},{"sandboxID":"sbx-001","kind":"named"}],"nextCursor":null}));
        cases.push(json!({"registrations":(0..33).map(|i|json!({"sandboxID":format!("sbx-{i:03}"),"kind":"unnamed"})).collect::<Vec<_>>(),"nextCursor":null}));
        for value in cases {
            assert!(!valid_pending_page(&value, None));
        }
        assert!(!valid_pending_page(&page, Some("sbx-001")));
        let full = json!({"registrations":(0..32).map(|i|json!({"sandboxID":format!("sbx-{i:03}"),"kind":"unnamed"})).collect::<Vec<_>>(),"nextCursor":"sbx-031"});
        assert!(valid_pending_page(&full, None));
        let mut wrong = full;
        wrong["nextCursor"] = json!("sbx-030");
        assert!(!valid_pending_page(&wrong, None));
    }

    #[tokio::test]
    async fn reconciliation_requires_administrator_cluster_auth_and_registered_node() {
        for (admin, token, expected) in [
            (false, Some("cluster"), StatusCode::FORBIDDEN),
            (true, None, StatusCode::SERVICE_UNAVAILABLE),
            (true, Some("cluster"), StatusCode::NOT_FOUND),
        ] {
            let control = ControlPlane::new(
                Arc::new(crate::store::MemoryStore::new()),
                ControlConfig {
                    api_key: Some("admin".into()),
                    api_keys: Vec::new(),
                    access_audit: None,
                    cluster_token: token.map(str::to_owned),
                    proxy_port: 5981,
                    create_timeout: Duration::from_secs(1),
                    identity_issuer: None,
                },
            );
            let response = reconcile_on_node(
                State(control),
                Extension(AdministratorContext(admin)),
                Path(("missing-node".into(), "sandbox-a".into())),
            )
            .await;
            assert_eq!(response.status(), expected);
            let control = ControlPlane::new(
                Arc::new(crate::store::MemoryStore::new()),
                ControlConfig {
                    api_key: Some("admin".into()),
                    api_keys: Vec::new(),
                    access_audit: None,
                    cluster_token: token.map(str::to_owned),
                    proxy_port: 5981,
                    create_timeout: Duration::from_secs(1),
                    identity_issuer: None,
                },
            );
            let response = pending_on_node(
                State(control),
                Extension(AdministratorContext(admin)),
                Path("missing-node".into()),
                Query(BTreeMap::new()),
            )
            .await;
            assert_eq!(response.status(), expected);
        }
    }

    use ih2_core::security::audit_chain::{AuditChain, AuditSink};
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailAt {
        writes: usize,
        fail_at: usize,
        lines: Arc<Mutex<Vec<String>>>,
    }
    impl AuditSink for FailAt {
        fn write_line(&mut self, line: &str) -> io::Result<()> {
            if self.writes == self.fail_at {
                return Err(io::Error::other("injected audit storage failure"));
            }
            self.writes += 1;
            self.lines.lock().push(line.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn audit_failure_before_dispatch_blocks_mutation_and_after_dispatch_preserves_uncertainty(
    ) {
        for fail_at in [0, 1] {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let audit = crate::audit::AccessAudit::with_test_chain(AuditChain::new(
                [42; 32],
                Box::new(FailAt {
                    writes: 0,
                    fail_at,
                    lines: lines.clone(),
                }),
            ));
            let control = ControlPlane::new(
                Arc::new(crate::store::MemoryStore::new()),
                ControlConfig {
                    api_key: Some("test-key".into()),
                    api_keys: Vec::new(),
                    access_audit: Some(audit),
                    cluster_token: None,
                    proxy_port: 5981,
                    create_timeout: Duration::from_secs(1),
                    identity_issuer: None,
                },
            );
            let mutations = Arc::new(AtomicUsize::new(0));
            let handler_mutations = mutations.clone();
            let app = Router::new()
                .route(
                    "/mutation",
                    post(move || {
                        let mutations = handler_mutations.clone();
                        async move {
                            mutations.fetch_add(1, Ordering::SeqCst);
                            StatusCode::CREATED
                        }
                    }),
                )
                .route_layer(axum::middleware::from_fn_with_state(
                    control,
                    require_api_key,
                ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/mutation", listener.local_addr().unwrap());
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = ih2_tls::http_client_new();
            let response = client
                .post(&url)
                .header("x-api-key", "test-key")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let text = response.text().await.unwrap();
            assert!(text.contains(if fail_at == 0 {
                "not dispatched"
            } else {
                "may already be committed"
            }));
            assert_eq!(mutations.load(Ordering::SeqCst), fail_at);
            let response = client
                .post(&url)
                .header("x-api-key", "test-key")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(mutations.load(Ordering::SeqCst), fail_at);
            assert_eq!(lines.lock().len(), fail_at);
            task.abort();
            let _ = task.await;
        }
    }
}

#[cfg(test)]
mod private_membership_http_tests {
    use super::*;
    use sha2::{Digest, Sha256};
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    async fn put(
        client: &reqwest::Client,
        url: &str,
        key: &str,
        body: &Value,
    ) -> reqwest::Response {
        client
            .put(url)
            .header("x-api-key", key)
            .header(crate::ownership::OWNER_HEADER, "network-alice")
            .json(body)
            .send()
            .await
            .unwrap()
    }
    async fn http_contract(store: Arc<dyn ClusterStore>) {
        let mut record = crate::store::tests::sandbox("network-api", "network-node");
        record.owner_id = Some(crate::ownership::OwnerId::parse("network-alice").unwrap());
        store.put_sandbox(&record).await.unwrap();
        let legacy = crate::store::tests::sandbox("network-legacy", "network-node");
        store.put_sandbox(&legacy).await.unwrap();
        let expires = (crate::model::now_ms() / 1000 + 3600) as i64;
        let entry = |key: &str, owner: Option<&str>, scope: &str, role: &str| {
            json!({
            "sha256":Sha256::digest(key.as_bytes()).iter().map(|b|format!("{b:02x}")).collect::<String>(),
            "expires_at":expires,"scopes":[scope],"role":role,"principal_id":owner})
        };
        let policies = crate::keys::ApiKeyPolicy::from_json(
            &json!([
                entry("alice", Some("network-alice"), "sandboxes", "operator"),
                entry(
                    "alice-rotated",
                    Some("network-alice"),
                    "sandboxes",
                    "operator"
                ),
                entry("bob", Some("network-bob"), "sandboxes", "operator"),
                entry("observer", Some("network-alice"), "admin", "observer"),
                entry("inventory", Some("network-alice"), "inventory", "operator"),
                entry("unassigned", None, "sandboxes", "operator"),
            ])
            .to_string(),
        )
        .unwrap();
        let control = ControlPlane::new(
            store.clone(),
            ControlConfig {
                api_key: Some("legacy-admin".into()),
                api_keys: policies,
                access_audit: None,
                cluster_token: Some("owned-cluster".into()),
                proxy_port: 5981,
                create_timeout: Duration::from_secs(1),
                identity_issuer: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(control);
        let mut server = Server(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        let client = ih2_tls::http_client_builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let url = format!("http://{addr}/sandboxes/network-api/private-networks");
        let revision = uuid::Uuid::new_v4().to_string();
        let initial = json!({"expectedRevision":null,"revision":revision,"tags":["team"]});
        for (key, code) in [
            ("bad-key", 401),
            ("bob", 403),
            ("observer", 403),
            ("inventory", 403),
            ("unassigned", 403),
            ("legacy-admin", 403),
        ] {
            assert_eq!(
                put(&client, &url, key, &initial).await.status().as_u16(),
                code,
                "{key} PUT"
            );
            assert_eq!(
                client
                    .get(&url)
                    .header("x-api-key", key)
                    .header(crate::ownership::OWNER_HEADER, "network-alice")
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16(),
                code,
                "{key} GET"
            );
        }
        assert_eq!(
            client
                .get(&url)
                .header("x-api-key", "alice")
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap(),
            json!({"revision":null,"tags":[]})
        );
        assert_eq!(
            put(
                &client,
                &url.replace("network-api", "network-legacy"),
                "alice",
                &initial
            )
            .await
            .status()
            .as_u16(),
            403
        );
        assert_eq!(
            put(
                &client,
                &url.replace("network-api", "missing"),
                "alice",
                &initial
            )
            .await
            .status()
            .as_u16(),
            404
        );
        assert_eq!(
            put(&client, &url, "alice", &initial)
                .await
                .status()
                .as_u16(),
            200
        );
        let replay = put(&client, &url, "alice-rotated", &initial).await;
        assert_eq!(replay.status().as_u16(), 200);
        assert_eq!(
            replay.json::<Value>().await.unwrap(),
            json!({"revision":revision,"tags":["team"]})
        );
        // Strict JSON, canonical revisions and bounded/tag-validated input.
        for (body, code) in [
            (
                json!({"expectedRevision":revision,"revision":"invalid","tags":["team"]}),
                400,
            ),
            (
                json!({"expectedRevision":"invalid","revision":uuid::Uuid::new_v4().to_string(),"tags":["team"]}),
                400,
            ),
            (
                json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"tags":["team","team"]}),
                400,
            ),
            (
                json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"tags":["a","b","c","d","e","f","g","h","i"]}),
                400,
            ),
            (json!({"revision":uuid::Uuid::new_v4().to_string()}), 422),
            (
                json!({"revision":uuid::Uuid::new_v4().to_string(),"tags":["TEAM"]}),
                422,
            ),
            (
                json!({"revision":uuid::Uuid::new_v4().to_string(),"tags":["team"],"owner_id":"network-bob"}),
                422,
            ),
        ] {
            assert_eq!(
                put(&client, &url, "alice", &body).await.status().as_u16(),
                code
            );
        }
        assert_eq!(
            client
                .put(&url)
                .header("x-api-key", "alice")
                .header("content-type", "application/json")
                .body("x".repeat(5000))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            413
        );
        let left = json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"tags":["left"]});
        let right = json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"tags":["right"]});
        let (a, b) = tokio::join!(
            put(&client, &url, "alice", &left),
            put(&client, &url, "alice-rotated", &right)
        );
        let (a, b) = (a.status().as_u16(), b.status().as_u16());
        assert!(matches!((a, b), (200, 409) | (409, 200)), "{a}/{b}");
        let winner = if a == 200 { &left } else { &right };
        let state = client
            .get(&url)
            .header("x-api-key", "alice")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(
            state,
            json!({"revision":winner["revision"],"tags":winner["tags"]})
        );
        let removed = json!({"expectedRevision":winner["revision"],"revision":uuid::Uuid::new_v4().to_string(),"tags":[]});
        assert_eq!(
            put(&client, &url, "alice", &removed)
                .await
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            put(&client, &url, "alice", &initial)
                .await
                .status()
                .as_u16(),
            409
        );
        assert_eq!(
            put(&client, &url, "alice-rotated", &removed)
                .await
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            client
                .get(&url)
                .header("x-api-key", "alice")
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap(),
            json!({"revision":removed["revision"],"tags":[]})
        );
        store.delete_sandbox(&record.sandbox_id).await.unwrap();
        assert_eq!(
            put(&client, &url, "alice", &removed)
                .await
                .status()
                .as_u16(),
            404
        );
        store.delete_sandbox(&legacy.sandbox_id).await.unwrap();
        server.0.abort();
        let _ = (&mut server.0).await;
    }
    #[tokio::test]
    async fn memory_membership_api_enforces_owners_revisions_and_request_bounds() {
        http_contract(Arc::new(crate::store::MemoryStore::new())).await;
    }
    #[tokio::test]
    async fn redis_membership_api_enforces_owners_revisions_and_request_bounds() {
        let Ok(url) = std::env::var("IH2_TEST_REDIS") else {
            eprintln!("skipped: set IH2_TEST_REDIS for owned Redis HTTP checks");
            return;
        };
        let namespace = format!("private-http-{}", uuid::Uuid::new_v4().simple());
        let store = crate::store::RedisStore::connect(&url, &namespace)
            .await
            .unwrap();
        http_contract(Arc::new(store)).await;
    }
}

#[cfg(test)]
mod web_sharing_http_tests {
    use super::*;
    use sha2::{Digest, Sha256};
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    async fn put(
        client: &reqwest::Client,
        url: &str,
        key: &str,
        body: &Value,
    ) -> reqwest::Response {
        client
            .put(url)
            .header("x-api-key", key)
            .header(crate::ownership::OWNER_HEADER, "network-alice")
            .json(body)
            .send()
            .await
            .unwrap()
    }
    async fn http_contract(store: Arc<dyn ClusterStore>) {
        let mut record = crate::store::tests::sandbox("sharing-api", "network-node");
        record.owner_id = Some(crate::ownership::OwnerId::parse("network-alice").unwrap());
        store.put_sandbox(&record).await.unwrap();
        let legacy = crate::store::tests::sandbox("sharing-legacy", "network-node");
        store.put_sandbox(&legacy).await.unwrap();
        let expires = (crate::model::now_ms() / 1000 + 3600) as i64;
        let entry = |key: &str, owner: Option<&str>, scope: &str, role: &str| {
            json!({
            "sha256":Sha256::digest(key.as_bytes()).iter().map(|b|format!("{b:02x}")).collect::<String>(),
            "expires_at":expires,"scopes":[scope],"role":role,"principal_id":owner})
        };
        let policies = crate::keys::ApiKeyPolicy::from_json(
            &json!([
                entry("alice", Some("network-alice"), "sandboxes", "operator"),
                entry(
                    "alice-rotated",
                    Some("network-alice"),
                    "sandboxes",
                    "operator"
                ),
                entry("bob", Some("network-bob"), "sandboxes", "operator"),
                entry("observer", Some("network-alice"), "admin", "observer"),
                entry("inventory", Some("network-alice"), "inventory", "operator"),
                entry("unassigned", None, "sandboxes", "operator"),
            ])
            .to_string(),
        )
        .unwrap();
        let control = ControlPlane::new(
            store.clone(),
            ControlConfig {
                api_key: Some("legacy-admin".into()),
                api_keys: policies,
                access_audit: None,
                cluster_token: Some("owned-cluster".into()),
                proxy_port: 5981,
                create_timeout: Duration::from_secs(1),
                identity_issuer: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(control);
        let mut server = Server(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        let client = ih2_tls::http_client_builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let url = format!("http://{addr}/sandboxes/sharing-api/web-sharing");
        let revision = uuid::Uuid::new_v4().to_string();
        let initial = json!({"expectedRevision":null,"revision":revision,"grants":[{"subject":"alice","expires_at":100}]});
        for (key, code) in [
            ("bad-key", 401),
            ("bob", 403),
            ("observer", 403),
            ("inventory", 403),
            ("unassigned", 403),
            ("legacy-admin", 403),
        ] {
            assert_eq!(
                put(&client, &url, key, &initial).await.status().as_u16(),
                code,
                "{key} PUT"
            );
            assert_eq!(
                client
                    .get(&url)
                    .header("x-api-key", key)
                    .header(crate::ownership::OWNER_HEADER, "network-alice")
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16(),
                code,
                "{key} GET"
            );
        }
        assert_eq!(
            client
                .get(&url)
                .header("x-api-key", "alice")
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap(),
            json!({"revision":null,"grants":[]})
        );
        assert_eq!(
            put(
                &client,
                &url.replace("sharing-api", "sharing-legacy"),
                "alice",
                &initial
            )
            .await
            .status()
            .as_u16(),
            403
        );
        assert_eq!(
            put(
                &client,
                &url.replace("sharing-api", "missing"),
                "alice",
                &initial
            )
            .await
            .status()
            .as_u16(),
            404
        );
        assert_eq!(
            put(&client, &url, "alice", &initial)
                .await
                .status()
                .as_u16(),
            200
        );
        let replay = put(&client, &url, "alice-rotated", &initial).await;
        assert_eq!(replay.status().as_u16(), 200);
        assert_eq!(
            replay.json::<Value>().await.unwrap(),
            json!({"revision":revision,"grants":[{"subject":"alice","expires_at":100}]})
        );
        // Strict JSON, canonical revisions and bounded validated grant input.
        for (body, code) in [
            (
                json!({"expectedRevision":revision,"revision":"invalid","grants":[{"subject":"alice","expires_at":100}]}),
                400,
            ),
            (
                json!({"expectedRevision":"invalid","revision":uuid::Uuid::new_v4().to_string(),"grants":[{"subject":"alice","expires_at":100}]}),
                400,
            ),
            (
                json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"grants":[{"subject":"alice","expires_at":100},{"subject":"alice","expires_at":200}]}),
                400,
            ),
            (
                json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"grants":(0..257).map(|i|json!({"subject":format!("user{i}"),"expires_at":100})).collect::<Vec<_>>()}),
                400,
            ),
            (json!({"revision":uuid::Uuid::new_v4().to_string()}), 422),
            (
                json!({"revision":uuid::Uuid::new_v4().to_string(),"grants":[{"subject":"*","expires_at":100}]}),
                422,
            ),
            (
                json!({"revision":uuid::Uuid::new_v4().to_string(),"grants":[{"subject":"alice","expires_at":100}],"owner_id":"network-bob"}),
                422,
            ),
        ] {
            assert_eq!(
                put(&client, &url, "alice", &body).await.status().as_u16(),
                code
            );
        }
        assert_eq!(
            client
                .put(&url)
                .header("x-api-key", "alice")
                .header("content-type", "application/json")
                .body("x".repeat(65537))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            413
        );
        let changed = json!({"expectedRevision":revision,"revision":revision,"grants":[]});
        assert_eq!(
            put(&client, &url, "alice", &changed)
                .await
                .status()
                .as_u16(),
            409
        );
        for expiry in [0, -1] {
            let invalid = json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"grants":[{"subject":"alice","expires_at":expiry}]});
            assert_eq!(
                put(&client, &url, "alice", &invalid)
                    .await
                    .status()
                    .as_u16(),
                422
            );
        }
        let left = json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"grants":[{"subject":"left","expires_at":100}]});
        let right = json!({"expectedRevision":revision,"revision":uuid::Uuid::new_v4().to_string(),"grants":[{"subject":"right","expires_at":100}]});
        let (a, b) = tokio::join!(
            put(&client, &url, "alice", &left),
            put(&client, &url, "alice-rotated", &right)
        );
        let (a, b) = (a.status().as_u16(), b.status().as_u16());
        assert!(matches!((a, b), (200, 409) | (409, 200)), "{a}/{b}");
        let winner = if a == 200 { &left } else { &right };
        let state = client
            .get(&url)
            .header("x-api-key", "alice")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(
            state,
            json!({"revision":winner["revision"],"grants":winner["grants"]})
        );
        let removed = json!({"expectedRevision":winner["revision"],"revision":uuid::Uuid::new_v4().to_string(),"grants":[]});
        assert_eq!(
            put(&client, &url, "alice", &removed)
                .await
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            put(&client, &url, "alice", &initial)
                .await
                .status()
                .as_u16(),
            409
        );
        assert_eq!(
            put(&client, &url, "alice-rotated", &removed)
                .await
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            client
                .get(&url)
                .header("x-api-key", "alice")
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap(),
            json!({"revision":removed["revision"],"grants":[]})
        );
        store.delete_sandbox(&record.sandbox_id).await.unwrap();
        assert_eq!(
            put(&client, &url, "alice", &removed)
                .await
                .status()
                .as_u16(),
            404
        );
        store.delete_sandbox(&legacy.sandbox_id).await.unwrap();
        server.0.abort();
        let _ = (&mut server.0).await;
    }
    #[tokio::test]
    async fn memory_sharing_api_enforces_owners_revisions_and_request_bounds() {
        http_contract(Arc::new(crate::store::MemoryStore::new())).await;
    }
    #[tokio::test]
    async fn redis_sharing_api_enforces_owners_revisions_and_request_bounds() {
        let Ok(url) = std::env::var("IH2_TEST_REDIS") else {
            eprintln!("skipped: set IH2_TEST_REDIS for owned Redis HTTP checks");
            return;
        };
        let namespace = format!("sharing-http-{}", uuid::Uuid::new_v4().simple());
        let store = crate::store::RedisStore::connect(&url, &namespace)
            .await
            .unwrap();
        http_contract(Arc::new(store)).await;
    }
}

#[cfg(test)]
mod private_membership_failure_tests {
    use super::*;
    use crate::domains::{DomainBinding, DomainName};
    use crate::model::{ClusterEvent, Delivery, Webhook};
    use crate::private_networks::{MembershipAccess, MembershipChange, NetworkMembershipState};
    use crate::store::{MemoryStore, Result as StoreResult, StoreError};
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    struct FaultStore {
        inner: MemoryStore,
        mode: AtomicU8,
        cancelled: Arc<AtomicUsize>,
    }
    struct Pending(Arc<AtomicUsize>);
    impl Drop for Pending {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl FaultStore {
        async fn hang<T>(&self) -> T {
            let _pending = Pending(self.cancelled.clone());
            std::future::pending().await
        }
        fn error<T>() -> StoreResult<T> {
            Err(StoreError(
                "injected store fault with private internal detail".into(),
            ))
        }
    }
    #[async_trait::async_trait]
    impl ClusterStore for FaultStore {
        async fn put_node(&self, node: &NodeInfo, ttl: Duration) -> StoreResult<()> {
            self.inner.put_node(node, ttl).await
        }
        async fn nodes(&self) -> StoreResult<Vec<NodeInfo>> {
            self.inner.nodes().await
        }
        async fn node(&self, id: &str) -> StoreResult<Option<NodeInfo>> {
            self.inner.node(id).await
        }
        async fn remove_node(&self, id: &str) -> StoreResult<()> {
            self.inner.remove_node(id).await
        }
        async fn put_sandbox(&self, record: &SandboxRecord) -> StoreResult<()> {
            self.inner.put_sandbox(record).await
        }
        async fn register_named_sandbox(
            &self,
            record: &SandboxRecord,
            reservation: &NameReservation,
        ) -> StoreResult<bool> {
            self.inner.register_named_sandbox(record, reservation).await
        }
        async fn delete_sandbox(&self, id: &str) -> StoreResult<bool> {
            self.inner.delete_sandbox(id).await
        }
        async fn sandboxes(&self) -> StoreResult<Vec<SandboxRecord>> {
            self.inner.sandboxes().await
        }
        async fn reserve_name(&self, reservation: &NameReservation) -> StoreResult<bool> {
            self.inner.reserve_name(reservation).await
        }
        async fn name_reservation(
            &self,
            name: &SandboxName,
        ) -> StoreResult<Option<NameReservation>> {
            self.inner.name_reservation(name).await
        }
        async fn bind_name(
            &self,
            name: &SandboxName,
            token: &str,
            sandbox: &str,
        ) -> StoreResult<bool> {
            self.inner.bind_name(name, token, sandbox).await
        }
        async fn release_pending_name(&self, name: &SandboxName, token: &str) -> StoreResult<bool> {
            self.inner.release_pending_name(name, token).await
        }
        async fn claim_domain(&self, binding: &DomainBinding) -> StoreResult<DomainClaim> {
            self.inner.claim_domain(binding).await
        }
        async fn domain(&self, name: &DomainName) -> StoreResult<Option<DomainBinding>> {
            self.inner.domain(name).await
        }
        async fn domains(&self, sandbox: &str) -> StoreResult<Vec<DomainBinding>> {
            self.inner.domains(sandbox).await
        }
        async fn delete_domain(&self, name: &DomainName, sandbox: &str) -> StoreResult<bool> {
            self.inner.delete_domain(name, sandbox).await
        }
        async fn publish(&self, event: &ClusterEvent) -> StoreResult<()> {
            self.inner.publish(event).await
        }
        async fn events(&self, count: usize) -> StoreResult<Vec<ClusterEvent>> {
            self.inner.events(count).await
        }
        async fn put_webhook(&self, hook: &Webhook) -> StoreResult<()> {
            self.inner.put_webhook(hook).await
        }
        async fn webhooks(&self) -> StoreResult<Vec<Webhook>> {
            self.inner.webhooks().await
        }
        async fn delete_webhook(&self, id: &str) -> StoreResult<bool> {
            self.inner.delete_webhook(id).await
        }
        async fn record_delivery(&self, delivery: &Delivery) -> StoreResult<()> {
            self.inner.record_delivery(delivery).await
        }
        async fn deliveries(&self, webhook_id: &str, count: usize) -> StoreResult<Vec<Delivery>> {
            self.inner.deliveries(webhook_id, count).await
        }
        async fn sandbox(&self, id: &str) -> StoreResult<Option<SandboxRecord>> {
            match self.mode.load(Ordering::SeqCst) {
                3 => Self::error(),
                4 => self.hang().await,
                _ => self.inner.sandbox(id).await,
            }
        }
        async fn private_membership(
            &self,
            sandbox: &str,
            owner: &crate::ownership::OwnerId,
        ) -> StoreResult<MembershipAccess<Option<NetworkMembershipState>>> {
            match self.mode.load(Ordering::SeqCst) {
                1 => Self::error(),
                2 => self.hang().await,
                _ => self.inner.private_membership(sandbox, owner).await,
            }
        }
        async fn compare_private_membership(
            &self,
            expected: Option<&str>,
            next: &NetworkMembershipState,
        ) -> StoreResult<MembershipChange> {
            let mode = self.mode.load(Ordering::SeqCst);
            match mode {
                5 => return Self::error(),
                6 => return self.hang().await,
                _ => {}
            }
            let result = self
                .inner
                .compare_private_membership(expected, next)
                .await?;
            if result == MembershipChange::Applied {
                match mode {
                    7 => return self.hang().await,
                    8 => return Self::error(),
                    _ => {}
                }
            }
            Ok(result)
        }
    }
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    /// A store's own error words (an address, a Redis reply) stay in the log.
    #[tokio::test]
    async fn a_store_failure_shows_the_client_no_store_detail() {
        let store = Arc::new(FaultStore {
            inner: MemoryStore::new(),
            mode: AtomicU8::new(3),
            cancelled: Arc::new(AtomicUsize::new(0)),
        });
        let control = ControlPlane::new(
            store,
            ControlConfig {
                api_key: Some("fault-admin".into()),
                api_keys: Vec::new(),
                access_audit: None,
                cluster_token: None,
                proxy_port: 5981,
                create_timeout: Duration::from_secs(1),
                identity_issuer: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(control);
        let _server = Server(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        let response = ih2_tls::http_client_new()
            .get(format!("http://{address}/sandboxes/any"))
            .header("x-api-key", "fault-admin")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["message"], "the cluster store is unavailable");
        assert!(!body.to_string().contains("private internal detail"));
    }

    #[tokio::test]
    async fn http_store_failures_preserve_uncertainty_and_exact_replay_after_commit() {
        let store = Arc::new(FaultStore {
            inner: MemoryStore::new(),
            mode: AtomicU8::new(0),
            cancelled: Arc::new(AtomicUsize::new(0)),
        });
        let owner = crate::ownership::OwnerId::parse("fault-owner").unwrap();
        let mut record = crate::store::tests::sandbox("fault-member", "fault-node");
        record.owner_id = Some(owner.clone());
        store.inner.put_sandbox(&record).await.unwrap();
        let hash = Sha256::digest(b"owned-fault-key")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let policies=crate::keys::ApiKeyPolicy::from_json(&json!([{
            "sha256":hash,"expires_at":crate::model::now_ms()/1000+3600,"scopes":["sandboxes"],"principal_id":"fault-owner"
        }]).to_string()).unwrap();
        let control = ControlPlane::new(
            store.clone(),
            ControlConfig {
                api_key: Some("fault-admin".into()),
                api_keys: policies,
                access_audit: None,
                cluster_token: None,
                proxy_port: 5981,
                create_timeout: Duration::from_secs(1),
                identity_issuer: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(control);
        let mut server = Server(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        let client = ih2_tls::http_client_builder()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap();
        let url = format!("http://{address}/sandboxes/fault-member/private-networks");
        let request = json!({"expectedRevision":null,"revision":uuid::Uuid::new_v4().to_string(),"tags":["team"]});
        for mode in 1..=6 {
            store.mode.store(mode, Ordering::SeqCst);
            let started = Instant::now();
            let response = if mode <= 2 {
                client
                    .get(&url)
                    .header("x-api-key", "owned-fault-key")
                    .send()
                    .await
                    .unwrap()
            } else {
                client
                    .put(&url)
                    .header("x-api-key", "owned-fault-key")
                    .json(&request)
                    .send()
                    .await
                    .unwrap()
            };
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "mode {mode}"
            );
            eprintln!(
                "fault mode={mode} status=503 elapsed_ms={}",
                started.elapsed().as_millis()
            );
            let text = response.text().await.unwrap();
            assert!(!text.contains("private internal detail"));
            if [2, 4, 6].contains(&mode) {
                assert!(started.elapsed() >= Duration::from_secs(5));
            }
            // A hung store call may have committed, so its outcome is
            // uncertain. A hung ownership lookup (mode 4) comes before any
            // write, so nothing is uncertain: the lookup was unavailable.
            if [2, 6].contains(&mode) {
                assert!(text.contains("outcome uncertain"), "mode {mode}: {text}");
            }
            if mode == 4 {
                assert!(text.contains("lookup unavailable"), "mode {mode}: {text}");
            }
            assert_eq!(
                store
                    .inner
                    .private_membership(&record.sandbox_id, &owner)
                    .await
                    .unwrap(),
                MembershipAccess::Granted(None)
            );
        }
        let mut expected: Option<String> = None;
        for mode in [8, 7] {
            let revision = uuid::Uuid::new_v4().to_string();
            let request = json!({"expectedRevision":expected,"revision":revision,"tags":["team"]});
            store.mode.store(mode, Ordering::SeqCst);
            let started = Instant::now();
            let response = client
                .put(&url)
                .header("x-api-key", "owned-fault-key")
                .json(&request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let text = response.text().await.unwrap();
            assert!(!text.contains("private internal detail"));
            if mode == 7 {
                assert!(started.elapsed() >= Duration::from_secs(5));
                assert!(text.contains("outcome uncertain"));
            }
            eprintln!(
                "fault mode={mode} status=503 elapsed_ms={} committed=true",
                started.elapsed().as_millis()
            );
            let MembershipAccess::Granted(Some(committed)) = store
                .inner
                .private_membership(&record.sandbox_id, &owner)
                .await
                .unwrap()
            else {
                panic!("committed membership missing");
            };
            assert_eq!(committed.revision(), revision);
            store.mode.store(0, Ordering::SeqCst);
            let mut changed = request.clone();
            changed["tags"] = json!(["changed"]);
            assert_eq!(
                client
                    .put(&url)
                    .header("x-api-key", "owned-fault-key")
                    .json(&changed)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT
            );
            let mut changed_revision = request.clone();
            changed_revision["revision"] = json!(uuid::Uuid::new_v4().to_string());
            assert_eq!(
                client
                    .put(&url)
                    .header("x-api-key", "owned-fault-key")
                    .json(&changed_revision)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT
            );
            let replay = client
                .put(&url)
                .header("x-api-key", "owned-fault-key")
                .json(&request)
                .send()
                .await
                .unwrap();
            assert_eq!(replay.status(), StatusCode::OK);
            assert_eq!(
                replay.json::<Value>().await.unwrap(),
                json!({"revision":revision,"tags":["team"]})
            );
            assert_eq!(
                store
                    .inner
                    .private_membership(&record.sandbox_id, &owner)
                    .await
                    .unwrap(),
                MembershipAccess::Granted(Some(committed))
            );
            expected = Some(revision);
        }
        assert_eq!(store.cancelled.load(Ordering::SeqCst), 4);
        eprintln!("fault recovery exact_replays=2 changed_payload_refusals=2 changed_revision_refusals=2 cancelled_store_futures=4");
        assert!(store
            .inner
            .delete_sandbox(&record.sandbox_id)
            .await
            .unwrap());
        server.0.abort();
        let _ = (&mut server.0).await;
    }
}

#[cfg(test)]
mod web_sharing_failure_tests {
    use super::*;
    use crate::domains::{DomainBinding, DomainName};
    use crate::model::{ClusterEvent, Delivery, Webhook};
    use crate::store::{MemoryStore, Result as StoreResult, StoreError};
    use crate::web_sharing::{SharingAccess, SharingChange, WebSharingState};
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    struct FaultStore {
        inner: MemoryStore,
        mode: AtomicU8,
        cancelled: Arc<AtomicUsize>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    struct Pending(Arc<AtomicUsize>);
    impl Drop for Pending {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl FaultStore {
        async fn hang<T>(&self) -> T {
            let _pending = Pending(self.cancelled.clone());
            std::future::pending().await
        }
        fn error<T>() -> StoreResult<T> {
            Err(StoreError(
                "injected store fault with private internal detail".into(),
            ))
        }
    }
    #[async_trait::async_trait]
    impl ClusterStore for FaultStore {
        async fn put_node(&self, node: &NodeInfo, ttl: Duration) -> StoreResult<()> {
            self.inner.put_node(node, ttl).await
        }
        async fn nodes(&self) -> StoreResult<Vec<NodeInfo>> {
            self.inner.nodes().await
        }
        async fn node(&self, id: &str) -> StoreResult<Option<NodeInfo>> {
            self.inner.node(id).await
        }
        async fn remove_node(&self, id: &str) -> StoreResult<()> {
            self.inner.remove_node(id).await
        }
        async fn put_sandbox(&self, record: &SandboxRecord) -> StoreResult<()> {
            self.inner.put_sandbox(record).await
        }
        async fn register_named_sandbox(
            &self,
            record: &SandboxRecord,
            reservation: &NameReservation,
        ) -> StoreResult<bool> {
            self.inner.register_named_sandbox(record, reservation).await
        }
        async fn delete_sandbox(&self, id: &str) -> StoreResult<bool> {
            self.inner.delete_sandbox(id).await
        }
        async fn sandboxes(&self) -> StoreResult<Vec<SandboxRecord>> {
            self.inner.sandboxes().await
        }
        async fn reserve_name(&self, reservation: &NameReservation) -> StoreResult<bool> {
            self.inner.reserve_name(reservation).await
        }
        async fn name_reservation(
            &self,
            name: &SandboxName,
        ) -> StoreResult<Option<NameReservation>> {
            self.inner.name_reservation(name).await
        }
        async fn bind_name(
            &self,
            name: &SandboxName,
            token: &str,
            sandbox: &str,
        ) -> StoreResult<bool> {
            self.inner.bind_name(name, token, sandbox).await
        }
        async fn release_pending_name(&self, name: &SandboxName, token: &str) -> StoreResult<bool> {
            self.inner.release_pending_name(name, token).await
        }
        async fn claim_domain(&self, binding: &DomainBinding) -> StoreResult<DomainClaim> {
            self.inner.claim_domain(binding).await
        }
        async fn domain(&self, name: &DomainName) -> StoreResult<Option<DomainBinding>> {
            self.inner.domain(name).await
        }
        async fn domains(&self, sandbox: &str) -> StoreResult<Vec<DomainBinding>> {
            self.inner.domains(sandbox).await
        }
        async fn delete_domain(&self, name: &DomainName, sandbox: &str) -> StoreResult<bool> {
            self.inner.delete_domain(name, sandbox).await
        }
        async fn publish(&self, event: &ClusterEvent) -> StoreResult<()> {
            self.inner.publish(event).await
        }
        async fn events(&self, count: usize) -> StoreResult<Vec<ClusterEvent>> {
            self.inner.events(count).await
        }
        async fn put_webhook(&self, hook: &Webhook) -> StoreResult<()> {
            self.inner.put_webhook(hook).await
        }
        async fn webhooks(&self) -> StoreResult<Vec<Webhook>> {
            self.inner.webhooks().await
        }
        async fn delete_webhook(&self, id: &str) -> StoreResult<bool> {
            self.inner.delete_webhook(id).await
        }
        async fn record_delivery(&self, delivery: &Delivery) -> StoreResult<()> {
            self.inner.record_delivery(delivery).await
        }
        async fn deliveries(&self, webhook_id: &str, count: usize) -> StoreResult<Vec<Delivery>> {
            self.inner.deliveries(webhook_id, count).await
        }
        async fn sandbox(&self, id: &str) -> StoreResult<Option<SandboxRecord>> {
            match self.mode.load(Ordering::SeqCst) {
                3 => Self::error(),
                4 => self.hang().await,
                _ => self.inner.sandbox(id).await,
            }
        }
        async fn web_sharing_snapshot(
            &self,
            sandbox: &str,
        ) -> StoreResult<Option<(SandboxRecord, WebSharingState)>> {
            match self.mode.load(Ordering::SeqCst) {
                9 => return Self::error(),
                10 => return self.hang().await,
                11 => {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                _ => {}
            }
            self.inner.web_sharing_snapshot(sandbox).await
        }
        async fn web_sharing(
            &self,
            sandbox: &str,
            owner: &crate::ownership::OwnerId,
        ) -> StoreResult<SharingAccess<Option<WebSharingState>>> {
            match self.mode.load(Ordering::SeqCst) {
                1 => Self::error(),
                2 => self.hang().await,
                _ => self.inner.web_sharing(sandbox, owner).await,
            }
        }
        async fn compare_web_sharing(
            &self,
            expected: Option<&str>,
            next: &WebSharingState,
        ) -> StoreResult<SharingChange> {
            let mode = self.mode.load(Ordering::SeqCst);
            match mode {
                5 => return Self::error(),
                6 => return self.hang().await,
                _ => {}
            }
            let result = self.inner.compare_web_sharing(expected, next).await?;
            if result == SharingChange::Applied {
                match mode {
                    7 => return self.hang().await,
                    8 => return Self::error(),
                    _ => {}
                }
            }
            Ok(result)
        }
    }
    struct Server(tokio::task::JoinHandle<()>);
    impl Drop for Server {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    #[tokio::test]
    async fn http_store_failures_preserve_uncertainty_and_exact_replay_after_commit() {
        let store = Arc::new(FaultStore {
            inner: MemoryStore::new(),
            mode: AtomicU8::new(0),
            cancelled: Arc::new(AtomicUsize::new(0)),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let owner = crate::ownership::OwnerId::parse("fault-owner").unwrap();
        let mut record = crate::store::tests::sandbox("fault-sharing", "fault-node");
        record.owner_id = Some(owner.clone());
        store.inner.put_sandbox(&record).await.unwrap();
        let hash = Sha256::digest(b"owned-fault-key")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let policies=crate::keys::ApiKeyPolicy::from_json(&json!([{
            "sha256":hash,"expires_at":crate::model::now_ms()/1000+3600,"scopes":["sandboxes"],"principal_id":"fault-owner"
        }]).to_string()).unwrap();
        let control = ControlPlane::new(
            store.clone(),
            ControlConfig {
                api_key: Some("fault-admin".into()),
                api_keys: policies,
                access_audit: None,
                cluster_token: None,
                proxy_port: 5981,
                create_timeout: Duration::from_secs(1),
                identity_issuer: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(control);
        let mut server = Server(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        let client = ih2_tls::http_client_builder()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap();
        let url = format!("http://{address}/sandboxes/fault-sharing/web-sharing");
        let request = json!({"expectedRevision":null,"revision":uuid::Uuid::new_v4().to_string(),"grants":[{"subject":"alice","expires_at":100}]});
        for mode in 1..=6 {
            store.mode.store(mode, Ordering::SeqCst);
            let started = Instant::now();
            let response = if mode <= 2 {
                client
                    .get(&url)
                    .header("x-api-key", "owned-fault-key")
                    .send()
                    .await
                    .unwrap()
            } else {
                client
                    .put(&url)
                    .header("x-api-key", "owned-fault-key")
                    .json(&request)
                    .send()
                    .await
                    .unwrap()
            };
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "mode {mode}"
            );
            eprintln!(
                "fault mode={mode} status=503 elapsed_ms={}",
                started.elapsed().as_millis()
            );
            let text = response.text().await.unwrap();
            assert!(!text.contains("private internal detail"));
            if [2, 4, 6].contains(&mode) {
                assert!(started.elapsed() >= Duration::from_secs(5));
            }
            // A hung store call may have committed, so its outcome is
            // uncertain. A hung ownership lookup (mode 4) comes before any
            // write, so nothing is uncertain: the lookup was unavailable.
            if [2, 6].contains(&mode) {
                assert!(text.contains("outcome uncertain"), "mode {mode}: {text}");
            }
            if mode == 4 {
                assert!(text.contains("lookup unavailable"), "mode {mode}: {text}");
            }
            assert_eq!(
                store
                    .inner
                    .web_sharing(&record.sandbox_id, &owner)
                    .await
                    .unwrap(),
                SharingAccess::Granted(None)
            );
        }
        let mut expected: Option<String> = None;
        for mode in [8, 7] {
            let revision = uuid::Uuid::new_v4().to_string();
            let request = json!({"expectedRevision":expected,"revision":revision,"grants":[{"subject":"alice","expires_at":100}]});
            store.mode.store(mode, Ordering::SeqCst);
            let started = Instant::now();
            let response = client
                .put(&url)
                .header("x-api-key", "owned-fault-key")
                .json(&request)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let text = response.text().await.unwrap();
            assert!(!text.contains("private internal detail"));
            if mode == 7 {
                assert!(started.elapsed() >= Duration::from_secs(5));
                assert!(text.contains("outcome uncertain"));
            }
            eprintln!(
                "fault mode={mode} status=503 elapsed_ms={} committed=true",
                started.elapsed().as_millis()
            );
            let SharingAccess::Granted(Some(committed)) = store
                .inner
                .web_sharing(&record.sandbox_id, &owner)
                .await
                .unwrap()
            else {
                panic!("committed membership missing");
            };
            assert_eq!(committed.revision(), revision);
            store.mode.store(0, Ordering::SeqCst);
            let mut changed = request.clone();
            changed["grants"] = json!([{"subject":"changed","expires_at":100}]);
            assert_eq!(
                client
                    .put(&url)
                    .header("x-api-key", "owned-fault-key")
                    .json(&changed)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT
            );
            let mut changed_revision = request.clone();
            changed_revision["revision"] = json!(uuid::Uuid::new_v4().to_string());
            assert_eq!(
                client
                    .put(&url)
                    .header("x-api-key", "owned-fault-key")
                    .json(&changed_revision)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT
            );
            let replay = client
                .put(&url)
                .header("x-api-key", "owned-fault-key")
                .json(&request)
                .send()
                .await
                .unwrap();
            assert_eq!(replay.status(), StatusCode::OK);
            assert_eq!(
                replay.json::<Value>().await.unwrap(),
                json!({"revision":revision,"grants":[{"subject":"alice","expires_at":100}]})
            );
            assert_eq!(
                store
                    .inner
                    .web_sharing(&record.sandbox_id, &owner)
                    .await
                    .unwrap(),
                SharingAccess::Granted(Some(committed))
            );
            expected = Some(revision);
        }
        assert_eq!(store.cancelled.load(Ordering::SeqCst), 4);
        eprintln!("fault recovery exact_replays=2 changed_payload_refusals=2 changed_revision_refusals=2 cancelled_store_futures=4");
        assert!(store
            .inner
            .delete_sandbox(&record.sandbox_id)
            .await
            .unwrap());
        server.0.abort();
        let _ = (&mut server.0).await;
    }

    #[tokio::test]
    async fn stored_grant_admission_denies_store_faults_and_credential_changes_during_lookup() {
        use base64::Engine;
        use ih2_api::sandbox_proxy::SandboxRoutes;
        let store = Arc::new(FaultStore {
            inner: MemoryStore::new(),
            mode: AtomicU8::new(0),
            cancelled: Arc::new(AtomicUsize::new(0)),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let mut record = crate::store::tests::sandbox("admission-guest", "node");
        record.owner_id = Some(crate::ownership::OwnerId::parse("owner").unwrap());
        store.inner.put_sandbox(&record).await.unwrap();
        let expiry = chrono::Utc::now().timestamp() + 600;
        let sharing = WebSharingState::new(
            &record,
            vec![crate::web_sharing::WebGrant::new("alice", expiry).unwrap()],
        )
        .unwrap();
        assert_eq!(
            store
                .inner
                .compare_web_sharing(None, &sharing)
                .await
                .unwrap(),
            SharingChange::Applied
        );
        let document = |password: &str, expires: i64, delegation: bool| {
            json!([{
            "subject":"alice","sha256":Sha256::digest(password.as_bytes()).iter().map(|b|format!("{b:02x}")).collect::<String>(),
            "expires_at":expires,"sandboxes":[],"allow_owner_grants":delegation
        }]).to_string()
        };
        let policy = Arc::new(
            crate::web_access::WebAccessPolicy::from_json(&document("secret", expiry, true))
                .unwrap(),
        );
        let routes = Arc::new(
            ClusterRoutes::new(store.clone(), Duration::from_secs(30))
                .with_web_access(policy.clone()),
        );
        let headers = || {
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode("alice:secret")
                )
                .parse()
                .unwrap(),
            );
            headers.insert(
                crate::web_access::IDENTITY_HEADER,
                "forged".parse().unwrap(),
            );
            headers
        };
        for mode in [9, 10] {
            store.mode.store(mode, Ordering::SeqCst);
            let mut h = headers();
            let started = Instant::now();
            assert!(routes
                .admit_request(&record.sandbox_id, 8080, &mut h)
                .await
                .is_err());
            assert!(!h.contains_key(crate::web_access::IDENTITY_HEADER));
            if mode == 10 {
                assert!(started.elapsed() >= Duration::from_secs(5));
            }
        }
        assert_eq!(store.cancelled.load(Ordering::SeqCst), 1);
        for replacement in [
            document("rotated", expiry, true),
            document("secret", 1, true),
            document("secret", expiry, false),
        ] {
            policy.replace(&document("secret", expiry, true)).unwrap();
            store.mode.store(11, Ordering::SeqCst);
            let r = routes.clone();
            let id = record.sandbox_id.clone();
            let mut h = headers();
            let pending = tokio::spawn(async move {
                let result = r.admit_request(&id, 8080, &mut h).await;
                (result, h)
            });
            tokio::time::timeout(Duration::from_secs(1), store.entered.notified())
                .await
                .unwrap();
            assert!(!pending.is_finished());
            policy.replace(&replacement).unwrap();
            store.release.notify_one();
            let (result, h) = pending.await.unwrap();
            assert!(result.is_err());
            assert!(!h.contains_key(crate::web_access::IDENTITY_HEADER));
        }
        policy.replace(&document("secret", expiry, true)).unwrap();
        store.mode.store(0, Ordering::SeqCst);
        let mut h = headers();
        routes
            .admit_request(&record.sandbox_id, 8080, &mut h)
            .await
            .unwrap();
        assert_eq!(h[crate::web_access::IDENTITY_HEADER], "alice");
        assert!(!h.contains_key("authorization"));
        eprintln!("stored grant admission: store error and stall deny; cancelled=1; rotation expiry delegation races deny; current grant admits");
    }
}

#[cfg(test)]
mod confinement_tests {
    use super::*;

    #[test]
    fn a_segment_is_one_segment_whatever_it_holds() {
        let url = |segments: &[&str]| node_url("http://10.0.0.5:3980", segments).unwrap();
        assert_eq!(
            url(&["templates", "snap", "shares", "red"]).as_str(),
            "http://10.0.0.5:3980/templates/snap/shares/red"
        );
        // A base with a path keeps it.
        assert_eq!(
            node_url("http://10.0.0.5:3980/api/", &["machines", "vm-1"])
                .unwrap()
                .as_str(),
            "http://10.0.0.5:3980/api/machines/vm-1"
        );
        for hostile in [
            "x/../../sandboxes/victim",
            "a/b",
            r"a\b",
            "a?b=c",
            "a#b",
            "a%2Fb",
            "a b",
            "\u{e9}",
        ] {
            let built = url(&["templates", hostile, "shares", "red"]);
            // Always exactly four segments: the text is inside one of them.
            assert_eq!(
                built.path_segments().unwrap().count(),
                4,
                "{hostile}: {built}"
            );
            assert!(
                built.query().is_none() && built.fragment().is_none(),
                "{built}"
            );
        }
        for refused in ["", ".", ".."] {
            assert!(
                node_url("http://10.0.0.5:3980", &["templates", refused]).is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_client_path_with_a_dot_segment_is_not_repeated() {
        for fine in [
            "/sandboxes/abc/exec",
            "/volumes/vol.1",
            "/templates/a..b",
            "/volumecontent/x/file?path=../../etc",
            "/x/..a/b",
            "/x/%2e%2ea",
        ] {
            assert!(forwards_verbatim(fine), "{fine}");
        }
        for refused in [
            "/sandboxes/../templates",
            "/sandboxes/./x",
            "/sandboxes/%2e%2e/x",
            "/sandboxes/%2E%2E",
            "/sandboxes/.%2e/x",
            "/sandboxes/%2e./x",
            "/sandboxes/%2e/x",
            "/a/..",
            r"/a\..\b",
            "/a/b\n",
            "relative",
        ] {
            assert!(!forwards_verbatim(refused), "{refused:?}");
        }
    }

    #[test]
    fn only_the_volume_content_api_gets_a_bearer_and_never_a_session() {
        assert!(forwards_authorization(
            "/volumecontent/v/file",
            b"Bearer volume-token"
        ));
        assert!(!forwards_authorization(
            "/volumes/v",
            b"Bearer volume-token"
        ));
        assert!(!forwards_authorization("/sandboxes", b"Basic dXNlcjpwdw=="));
        for session in ["Bearer hms1.a.b", "bearer HMS1.a.b", "BEARER hms1."] {
            assert!(
                !forwards_authorization("/volumecontent/v/file", session.as_bytes()),
                "{session}"
            );
        }
    }
}
