//! This node's shields: rules an operator lays over running sandboxes'
//! networks without restarting them, signed, approved, expiring and measured.
//! See `ih2-shield` for what a shield is, and docs/SHIELDS.md for the whole.
//!
//! A sandbox here is a microVM, so what a shield refuses here is network:
//! every sandbox's gateway asks [`GatewayShield`] on each DNS question and
//! connection. Its system calls are made to its own kernel, which the node
//! cannot trap; the guest agent can, for the programs it starts, and
//! [`crate::guest_shields`] pushes the syscall rules in force to it and reads
//! back what it matched. A guest whose agent cannot do that (an old template,
//! a kernel without seccomp user-notify) is listed as such under
//! `syscallGuests` in `GET /shields`.
//!
//! # Who may do what
//!
//! Every route is behind the node's cluster token. Beyond that:
//!
//! - anyone holding it may *propose* a shield, which does nothing;
//! - a shield is *loaded*, in monitor mode, only signed by a key in the
//!   node's keyring (`<shield-dir>/keyring.json`, which only the operator
//!   writes);
//! - it is *enforced*, returned to monitor, or *removed* only by a signed
//!   directive, and with `--shield-two-keys` the key enforcing it must be
//!   another than the one that signed it;
//! - it leaves force on its own when it expires.
//!
//! Each change is an event in a hash-chained log whose register this node
//! signs, over a verifier's nonce, with its own key: an attestation of what
//! has been in force here.
//!
//! The directory, the registry and the `/shields` routes are
//! `ih2_shield::node`'s, which `ih jobs serve` keeps its shields with too.
//! What this node adds is its guests: a change nudges the sweep that pushes
//! rules to them, and `GET /shields` lists how far each got.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::Response;
use ih2_net::gateway::{Attempt, AttemptKind, ConnectionShield};
use ih2_shield::node::{Enforcers, NodeOptions};
use ih2_shield::registry::Policy;
use ih2_shield::{now_secs, Connection, Live, Protocol};

use crate::guest_shields::GuestShields;
use crate::{api_error, AppState};

/// The node's shields, and its guests' view of them.
pub(crate) struct NodeShields {
    pub(crate) node: Arc<ih2_shield::node::NodeShields>,
    pub(crate) live: Arc<Live>,
    /// What each guest has been given of the syscall rules, and a way to
    /// wake the sweep that gives it.
    pub(crate) guests: Arc<GuestShields>,
}

/// What `--shield-*` options set.
#[derive(Debug, Clone, Default)]
pub(crate) struct ShieldOptions {
    pub(crate) dir: Option<PathBuf>,
    pub(crate) policy: Policy,
    /// `--shield-guests`: send syscall rules to guest agents too.
    pub(crate) guests: bool,
}

/// The guests, as enforcers of this node's shields.
struct Guests(Arc<GuestShields>);

impl Enforcers for Guests {
    fn changed(&self) {
        self.0.nudge();
    }

    fn status(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut status = serde_json::Map::new();
        status.insert("syscallGuests".into(), self.0.status());
        status
    }
}

impl NodeShields {
    /// Open this node's shields: see `ih2_shield::node::NodeShields::open`.
    pub(crate) fn open(options: &ShieldOptions) -> Result<Self, String> {
        let guests = Arc::new(GuestShields::new(options.guests));
        let node = ih2_shield::node::NodeShields::open(
            &NodeOptions {
                dir: options.dir.clone(),
                policy: options.policy,
            },
            Guests(Arc::clone(&guests)),
        )?;
        Ok(Self {
            live: Arc::clone(&node.live),
            node: Arc::new(node),
            guests,
        })
    }

    /// Retire what has expired. Run every few seconds.
    pub(crate) fn tick(&self) {
        self.node.tick();
    }
}

/// What a sandbox's gateway asks: the node's shields, for that sandbox.
pub(crate) struct GatewayShield {
    pub(crate) live: Arc<Live>,
    pub(crate) sandbox: String,
}

impl ConnectionShield for GatewayShield {
    fn refuses(&self, attempt: &Attempt<'_>) -> Option<String> {
        let protocol = match attempt.kind {
            AttemptKind::Tcp => Protocol::Tcp,
            AttemptKind::Udp => Protocol::Udp,
            // A rule for either refuses the question that would lead to it.
            AttemptKind::Dns => Protocol::Any,
        };
        let connection = Connection {
            address: attempt.address,
            port: attempt.port,
            name: attempt.name,
            protocol,
        };
        self.live.connection(&self.sandbox, &connection, now_secs())
    }

    fn wants_names(&self) -> bool {
        self.live.names_matter(&self.sandbox, now_secs())
    }
}

/// The shield routes, for the node's operator alone.
pub(crate) fn router(shields: &NodeShields) -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .merge(ih2_shield::node::router(Arc::clone(&shields.node)))
        .route_layer(axum::middleware::from_fn(operator_only))
}

/// Shields cover every sandbox on the node, and what they record names other
/// tenants' sandboxes and destinations: a request made for a team, which the
/// control plane marks with the team header, does not reach them.
async fn operator_only(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if request
        .headers()
        .contains_key(ih2_cluster::ownership::TEAM_HEADER)
    {
        return api_error(
            StatusCode::FORBIDDEN,
            "shields are the node operator's: a team's request cannot read or change them",
        );
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ih2_shield::{SignedShield, SigningKey};

    /// A temporary directory only its owner can write, as a shield directory
    /// must be (under a umask of 002 a plain one is not).
    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    /// Open shields this process has just dropped. Other tests in this binary
    /// start programs, and a child between its fork and its exec shares the
    /// lock file's open description, and so holds the directory's `flock`,
    /// until its exec closes the descriptor: a reopen can find it held for
    /// that moment. A daemon opens its shields once, and never races itself.
    fn reopen(options: &ShieldOptions) -> NodeShields {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match NodeShields::open(options) {
                Ok(node) => return node,
                Err(e) if e.contains("is held") && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => panic!("reopening the shields: {e}"),
            }
        }
    }

    fn keyring_file(dir: &std::path::Path, key: &SigningKey) {
        let file = ih2_shield::KeyringFile {
            keys: vec![ih2_shield::sign::KeyringEntry {
                public_key: key.public_key().to_hex(),
                label: "operator".into(),
            }],
            ..Default::default()
        };
        ih2_shield::dir::write_private(
            &dir.join(ih2_shield::dir::KEYRING),
            serde_json::to_string(&file).unwrap().as_bytes(),
        )
        .unwrap();
    }

    const SPEC: &str =
        r#"{"name":"block-c2","network":[{"name":"*.c2.example"}],"expiresAt":4102444800}"#;

    #[test]
    fn a_gateway_asks_the_shields_the_node_restored() {
        let dir = private_tempdir();
        let operator = SigningKey::generate().unwrap();
        keyring_file(dir.path(), &operator);
        let options = ShieldOptions {
            dir: Some(dir.path().to_path_buf()),
            policy: Policy::default(),
            guests: false,
        };
        let node = NodeShields::open(&options).unwrap();
        let signed = SignedShield::sign(SPEC, &operator).unwrap();
        node.live
            .update(|r, k| r.load(&signed, k, &signed.signer, now_secs()))
            .unwrap();
        node.node.save().unwrap();
        drop(node);

        let node = reopen(&options);
        let shield = GatewayShield {
            live: node.live.clone(),
            sandbox: "sb".into(),
        };
        assert!(shield.wants_names());
        let attempt = Attempt {
            kind: AttemptKind::Dns,
            address: None,
            port: 0,
            name: Some("x.c2.example"),
        };
        assert_eq!(shield.refuses(&attempt), None, "monitored: recorded only");
        assert_eq!(node.live.hits().recorded, 1);
    }

    #[tokio::test]
    async fn a_team_s_request_does_not_reach_the_shields() {
        let app: axum::Router = axum::Router::new()
            .route("/shields", axum::routing::get(|| async { "in" }))
            .route_layer(axum::middleware::from_fn(operator_only));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/shields", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = ih2_tls::http_client_new();
        let operator = client.get(&url).send().await.unwrap();
        assert_eq!(operator.status(), StatusCode::OK);
        let team = client
            .get(&url)
            .header(ih2_cluster::ownership::TEAM_HEADER, "team-a")
            .send()
            .await
            .unwrap();
        assert_eq!(team.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn guests_are_listed_with_the_shields() {
        let node = NodeShields::open(&ShieldOptions::default()).unwrap();
        let status = Guests(Arc::clone(&node.guests)).status();
        assert!(status.contains_key("syscallGuests"));
    }
}
