//! A node's shields as a service keeps them: in a [directory](crate::dir),
//! written by this process alone, and served under `/shields`.
//!
//! hv2-sandboxd and `hm jobs serve` both keep their shields with this, so an
//! operator's `hm shield` speaks to either. What each adds is an
//! [`Enforcers`]: who else enforces the shields (guest agents, jobs workers),
//! what they say about themselves, and what they matched.
//!
//! The routes answer errors as `{"code": <status>, "message": "..."}`. They
//! check no caller: the service puts them behind its own authentication.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::dir::{self, REGISTRY};
use crate::live::{HitSnapshot, Live};
use crate::registry::{Policy, Registry};
use crate::sign::{Keyring, SignedDirective, SignedShield, SigningKey};
use crate::{from_hex, now_secs, Event, ShieldError};

/// Where a node keeps its shields, and the rules it holds them to.
#[derive(Debug, Clone, Default)]
pub struct NodeOptions {
    /// `None` keeps them in memory with an empty keyring, so nothing can be
    /// loaded.
    pub dir: Option<PathBuf>,
    pub policy: Policy,
}

/// Who enforces a node's shields besides its own [`Live`], as the node's
/// service knows them.
pub trait Enforcers: Send + Sync + 'static {
    /// The shields changed: tell whoever enforces them elsewhere.
    fn changed(&self) {}
    /// Fields added to `GET /shields`, such as how far each guest has got.
    fn status(&self) -> Map<String, Value> {
        Map::new()
    }
    /// What enforcers elsewhere have matched, added to the node's own hits.
    fn hits(&self) -> Vec<HitSnapshot> {
        Vec::new()
    }
}

/// No one but the node itself.
pub struct NoEnforcers;
impl Enforcers for NoEnforcers {}

/// A node's shields, and what keeps them.
pub struct NodeShields {
    pub live: Arc<Live>,
    /// Signs this node's attestations.
    key: SigningKey,
    dir: Option<PathBuf>,
    /// One save at a time, so an older registry never overwrites a newer.
    saving: Mutex<()>,
    /// The directory's lock, held for as long as this node keeps it.
    _held: Option<std::fs::File>,
    enforcers: Box<dyn Enforcers>,
}

impl NodeShields {
    /// Open a node's shields: hold its directory, read its keyring and key,
    /// and restore its registry, checking the log and every signature again.
    ///
    /// # Errors
    ///
    /// If another process holds the directory, or a file is unreadable or
    /// does not check out. A registry that does not is not discarded: the
    /// node refuses to start until an operator moves it away, since
    /// discarding it would discard what is in force.
    pub fn open(options: &NodeOptions, enforcers: impl Enforcers) -> Result<Self, String> {
        let Some(path) = options.dir.clone() else {
            return Ok(Self {
                live: Arc::new(Live::new(Registry::new(options.policy), Keyring::default())),
                key: SigningKey::generate().map_err(|e| format!("shield key: {e}"))?,
                dir: None,
                saving: Mutex::new(()),
                _held: None,
                enforcers: Box::new(enforcers),
            });
        };
        dir::make_private(&path)?;
        let held = dir::hold(&path)?;
        let keyring = dir::read_keyring(&path)?;
        let key = dir::node_key(&path)?;
        let (registry, events, _) = dir::read_registry(&path, options.policy, &keyring, now_secs())
            .map_err(|e| format!("{e}; move {REGISTRY} away to start with no shields"))?;
        let node = Self {
            live: Arc::new(Live::new(registry, keyring)),
            key,
            dir: Some(path),
            saving: Mutex::new(()),
            _held: Some(held),
            enforcers: Box::new(enforcers),
        };
        if !events.is_empty() {
            node.save()?;
        }
        Ok(node)
    }

    /// The key this node attests with.
    pub fn key(&self) -> &SigningKey {
        &self.key
    }

    /// The directory, if the shields are kept in one.
    pub fn dir(&self) -> Option<&std::path::Path> {
        self.dir.as_deref()
    }

    /// Write the registry, whole, in place of the last.
    ///
    /// # Errors
    ///
    /// If it cannot be written.
    pub fn save(&self) -> Result<(), String> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let _one = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        let saved = self.live.registry().save();
        let text = serde_json::to_string(&saved).map_err(|e| e.to_string())?;
        dir::write_private(&dir.join(REGISTRY), text.as_bytes())
    }

    /// Retire what has expired. Run every few seconds.
    pub fn tick(&self) {
        let events = self.live.update(|registry, _| registry.expire(now_secs()));
        if !events.is_empty() {
            self.enforcers.changed();
            if let Err(e) = self.save() {
                tracing::error!("shields: saving after expiry: {e}");
            }
        }
    }

    /// The node's own hits and every other enforcer's, as one.
    pub fn hits(&self) -> HitSnapshot {
        let mut all = self.live.hits();
        for other in self.enforcers.hits() {
            all.hits.extend(other.hits);
            all.recorded = all.recorded.saturating_add(other.recorded);
            all.dropped = all.dropped.saturating_add(other.dropped);
            all.lost = all.lost.saturating_add(other.lost);
            for (digest, tally) in other.tally {
                let sum = all.tally.entry(digest).or_default();
                sum.monitored = sum.monitored.saturating_add(tally.monitored);
                sum.refused = sum.refused.saturating_add(tally.refused);
            }
        }
        all.hits.sort_by_key(|hit| hit.at);
        all
    }
}

/// The shield routes over `node`, for whatever state the service's router
/// has. Put them behind the service's authentication.
pub fn router<S: Clone + Send + Sync + 'static>(node: Arc<NodeShields>) -> axum::Router<S> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/shields", get(list).post(load))
        .route("/shields/proposals", post(propose))
        .route("/shields/proposals/{digest}", delete(withdraw))
        .route("/shields/directives", post(direct))
        .route("/shields/keyring", post(reload_keyring))
        .route("/shields/hits", get(hits))
        .route("/shields/events", get(events))
        .route("/shields/attestation", post(attest))
        .with_state(node)
}

type Node = State<Arc<NodeShields>>;

/// An error as the routes answer it.
pub fn api_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (
        status,
        Json(json!({ "code": status.as_u16(), "message": message.to_string() })),
    )
        .into_response()
}

fn refused(e: ShieldError) -> Response {
    let status = match &e {
        ShieldError::NotFound(_) => StatusCode::NOT_FOUND,
        ShieldError::Signature(_) => StatusCode::FORBIDDEN,
        ShieldError::State(_) => StatusCode::CONFLICT,
        ShieldError::Invalid(_) | ShieldError::Key(_) => StatusCode::BAD_REQUEST,
    };
    api_error(status, e)
}

/// After a change: tell the enforcers, save, and answer with the event.
fn changed(node: &NodeShields, event: Option<Event>) -> Response {
    // In force in memory whether or not it could be saved: the enforcers
    // are told either way.
    node.enforcers.changed();
    if let Err(e) = node.save() {
        // In force in memory, and not on disk: say so rather than pretend.
        tracing::error!("shields: saving: {e}");
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("applied, but not saved, so a restart would undo it: {e}"),
        );
    }
    Json(json!({ "event": event })).into_response()
}

/// `GET /shields`.
async fn list(State(node): Node) -> Response {
    let registry = node.live.registry();
    let entries: Vec<_> = registry.entries().cloned().collect();
    let policy = registry.policy();
    let register = crate::to_hex(&registry.log().register());
    drop(registry);
    let mut body = Map::new();
    body.insert("nodeKey".into(), json!(node.key.public_key().id()));
    body.insert(
        "nodePublicKey".into(),
        json!(node.key.public_key().to_hex()),
    );
    body.insert("register".into(), json!(register));
    body.insert("persistent".into(), json!(node.dir.is_some()));
    body.insert(
        "policy".into(),
        json!({
            "minMonitorSecs": policy.min_monitor_secs,
            "distinctEnforcer": policy.distinct_enforcer,
        }),
    );
    body.insert("shields".into(), json!(entries));
    body.extend(node.enforcers.status());
    Json(Value::Object(body)).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Proposal {
    /// The shield's JSON, as a string: its digest is of these bytes.
    spec: String,
    /// Who proposes it, as they describe themselves. Not checked.
    #[serde(default)]
    proposed_by: Option<String>,
}

/// `POST /shields/proposals` -- a shield for an operator to review. It does
/// nothing until one signs and loads it.
async fn propose(State(node): Node, Json(proposal): Json<Proposal>) -> Response {
    let by = proposal
        .proposed_by
        .unwrap_or_else(|| "unnamed".to_string());
    let by: String = by.chars().take(128).collect();
    let result = node
        .live
        .update(|registry, _| registry.propose(&proposal.spec, &by, now_secs()).cloned());
    match result {
        Ok(entry) => match node.save() {
            Ok(()) => (StatusCode::CREATED, Json(entry)).into_response(),
            Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e),
        },
        Err(e) => refused(e),
    }
}

/// `DELETE /shields/proposals/{digest}` -- withdraw a proposal. A loaded
/// shield is removed only by a signed directive.
async fn withdraw(State(node): Node, Path(digest): Path<String>) -> Response {
    let result = node
        .live
        .update(|registry, _| match registry.get(&digest).map(|e| e.state) {
            Some(crate::State::Proposed) => registry.remove(&digest, "", now_secs()),
            Some(_) => Err(ShieldError::State(
                "a loaded shield is removed by a signed directive".into(),
            )),
            None => Err(ShieldError::NotFound(format!("no shield {digest}"))),
        });
    match result {
        Ok(_) => match node.save() {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e),
        },
        Err(e) => refused(e),
    }
}

/// `POST /shields` -- load a signed shield, in monitor mode.
async fn load(State(node): Node, Json(signed): Json<SignedShield>) -> Response {
    let result = node
        .live
        .update(|registry, keyring| registry.load(&signed, keyring, &signed.signer, now_secs()));
    match result {
        Ok(event) => changed(&node, Some(event)),
        Err(e) => refused(e),
    }
}

/// `POST /shields/directives` -- enforce, monitor or remove a loaded shield.
async fn direct(State(node): Node, Json(signed): Json<SignedDirective>) -> Response {
    let result = node
        .live
        .update(|registry, keyring| registry.apply(&signed, keyring, now_secs()));
    match result {
        Ok(event) => changed(&node, event),
        Err(e) => refused(e),
    }
}

/// `POST /shields/keyring` -- read the keyring file again, and retire
/// whatever it no longer vouches for.
async fn reload_keyring(State(node): Node) -> Response {
    let Some(path) = &node.dir else {
        return api_error(
            StatusCode::CONFLICT,
            "this node keeps no shield directory (--shield-dir), so it has no keyring file",
        );
    };
    let keyring = match dir::read_keyring(path) {
        Ok(keyring) => keyring,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    let signers = keyring.signers().count();
    let events = node.live.set_keyring(keyring, now_secs());
    // A retired shield must leave the other enforcers too.
    node.enforcers.changed();
    if let Err(e) = node.save() {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    Json(json!({ "signers": signers, "retired": events })).into_response()
}

/// `GET /shields/hits` -- what shields matched: refused when enforced,
/// recorded only when monitored.
async fn hits(State(node): Node) -> Response {
    Json(node.hits()).into_response()
}

/// `GET /shields/events` -- the measured log, to replay against an
/// attestation's register.
async fn events(State(node): Node) -> Response {
    let registry = node.live.registry();
    Json(json!({
        "register": crate::to_hex(&registry.log().register()),
        "events": registry.log().events(),
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttestRequest {
    /// The verifier's nonce, in hex: 16 to 64 bytes.
    nonce: String,
}

/// `POST /shields/attestation` -- this node's signed register, over the
/// caller's nonce.
async fn attest(State(node): Node, Json(request): Json<AttestRequest>) -> Response {
    let Some(nonce) = from_hex(&request.nonce) else {
        return api_error(StatusCode::BAD_REQUEST, "the nonce is hex");
    };
    let result = node
        .live
        .registry()
        .log()
        .attest(&node.key, &nonce, now_secs());
    match result {
        Ok(attestation) => Json(attestation).into_response(),
        Err(e) => refused(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dir::KEYRING;
    use crate::sign::{KeyringEntry, KeyringFile};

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

    fn options(dir: &std::path::Path) -> NodeOptions {
        NodeOptions {
            dir: Some(dir.to_path_buf()),
            policy: Policy::default(),
        }
    }

    fn keyring_file(dir: &std::path::Path, key: &SigningKey) {
        let file = KeyringFile {
            keys: vec![KeyringEntry {
                public_key: key.public_key().to_hex(),
                label: "operator".into(),
            }],
            ..Default::default()
        };
        dir::write_private(
            &dir.join(KEYRING),
            serde_json::to_string(&file).unwrap().as_bytes(),
        )
        .unwrap();
    }

    const SPEC: &str =
        r#"{"name":"block-c2","network":[{"name":"*.c2.example"}],"expiresAt":4102444800}"#;

    #[test]
    fn shields_outlive_a_restart_and_an_edited_registry_stops_the_node() {
        let dir = private_tempdir();
        let operator = SigningKey::generate().unwrap();
        keyring_file(dir.path(), &operator);

        let node = NodeShields::open(&options(dir.path()), NoEnforcers).unwrap();
        let attesting = node.key().public_key().id();
        let signed = SignedShield::sign(SPEC, &operator).unwrap();
        node.live
            .update(|r, k| r.load(&signed, k, &signed.signer, now_secs()))
            .unwrap();
        node.save().unwrap();
        // Held: a second node on the directory is refused while this runs.
        assert!(NodeShields::open(&options(dir.path()), NoEnforcers)
            .err()
            .unwrap()
            .contains("is held"));
        drop(node);

        let node = NodeShields::open(&options(dir.path()), NoEnforcers).unwrap();
        assert_eq!(node.key().public_key().id(), attesting, "the same key");
        assert!(!node.live.is_empty(), "still loaded");
        drop(node);

        // A shield put in force by editing the file stops the node: the
        // log says it is monitored.
        let path = dir.path().join(REGISTRY);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"monitor\""));
        std::fs::write(&path, text.replace("\"monitor\"", "\"enforce\"")).unwrap();
        assert!(NodeShields::open(&options(dir.path()), NoEnforcers).is_err());

        // One whose log no longer replays stops the node.
        std::fs::write(&path, text.replace("\"seq\":1", "\"seq\":2")).unwrap();
        assert!(NodeShields::open(&options(dir.path()), NoEnforcers).is_err());
    }

    #[test]
    fn without_a_directory_nothing_can_be_loaded() {
        let node = NodeShields::open(&NodeOptions::default(), NoEnforcers).unwrap();
        let operator = SigningKey::generate().unwrap();
        let signed = SignedShield::sign(SPEC, &operator).unwrap();
        assert!(node
            .live
            .update(|r, k| r.load(&signed, k, &signed.signer, now_secs()))
            .is_err());
    }

    struct Elsewhere;
    impl Enforcers for Elsewhere {
        fn hits(&self) -> Vec<HitSnapshot> {
            let mut tally = std::collections::BTreeMap::new();
            tally.insert(
                "d".to_string(),
                crate::Tally {
                    monitored: 2,
                    refused: 1,
                },
            );
            vec![HitSnapshot {
                hits: Vec::new(),
                recorded: 3,
                dropped: 3,
                lost: 1,
                tally,
            }]
        }
    }

    #[test]
    fn hits_elsewhere_are_added_to_the_nodes_own() {
        let node = NodeShields::open(&NodeOptions::default(), Elsewhere).unwrap();
        node.live.record_lost(2);
        let all = node.hits();
        assert_eq!((all.recorded, all.dropped, all.lost), (3, 3, 3));
        assert_eq!(all.tally["d"].refused, 1);
    }
}
