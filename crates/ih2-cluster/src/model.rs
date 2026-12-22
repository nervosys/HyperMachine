//! What the cluster stores: nodes, sandboxes, and what happened to them.
//!
//! One shape, written by nodes and read by control planes, and the E2B wire
//! shapes built from it in one place so a node answering on its own and a
//! control plane answering for the cluster cannot describe a sandbox two
//! different ways.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

fn is_false(value: &bool) -> bool {
    !*value
}

/// Milliseconds since the Unix epoch, now.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// RFC 3339 with milliseconds, UTC -- what E2B's `date-time` fields carry.
#[must_use]
pub fn rfc3339(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A template's actual preparation state and guest resources on one node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateInfo {
    pub snapshot: bool,
    pub cpu_count: u32,
    pub memory_mb: u64,
    /// The team whose snapshot it is, which alone may use it. `None` for an
    /// operator's template, which every team may use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<crate::ownership::TeamId>,
    /// Other teams its owner let use it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<crate::ownership::TeamId>,
}

/// A node, as it last reported itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub id: String,
    /// Base URL of the node's E2B API, e.g. `http://10.0.0.5:3980`.
    pub api: String,
    /// The node's envd proxy.
    pub proxy: SocketAddr,
    /// Sandboxes it will run at once.
    pub capacity: u32,
    /// Sandboxes it was running at its last heartbeat.
    pub running: u32,
    pub heartbeat_ms: u64,
    pub version: String,
    /// The public key this node signs sandboxes' workload tokens with, as
    /// a JWK -- what a control plane's JWKS publishes, so a token from any
    /// node verifies against the cluster's issuer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwk: Option<Value>,
    /// The templates this node can start sandboxes from. Empty from a node
    /// older than templates, which offered `base` alone.
    #[serde(default)]
    pub templates: Vec<String>,
    /// Preparation state and resources, absent on older node heartbeats.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub template_metadata: BTreeMap<String, TemplateInfo>,
    /// Whether this node runs the software-isolated `--backend wasm` backend
    /// (`unkernel.wasm`, 1 vCPU, `.iusnap` snapshots) rather than microVMs.
    #[serde(default, skip_serializing_if = "is_false")]
    pub wasm: bool,
    /// Allocatable CPU core budget on this node (`IH2_NODE_CPU_BUDGET`), when bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocatable_cores: Option<u32>,
    /// CPU cores currently committed to running sandboxes on this node.
    #[serde(default)]
    pub cores_used: u32,
}

impl NodeInfo {
    /// Whether this node can start a sandbox from `template`.
    #[must_use]
    pub fn offers(&self, template: &str) -> bool {
        let template = untagged(template);
        if self.templates.is_empty() {
            template == "base"
        } else {
            self.templates.iter().any(|t| t == template)
        }
    }

    /// Whether it offers `template` to a caller acting for `team`: offered
    /// here, and either an operator's template or the team's own.
    #[must_use]
    pub fn offers_to(&self, template: &str, team: &crate::ownership::RequestTeam) -> bool {
        self.offers(template)
            && team.may_use_shared_template(
                self.template_metadata
                    .get(untagged(template))
                    .and_then(|info| info.team.as_ref()),
                self.template_metadata
                    .get(untagged(template))
                    .map_or(&[][..], |info| info.shared_with.as_slice()),
            )
    }

    /// Room for one more, as of its last heartbeat. The node itself is the
    /// authority -- it refuses a create it has no room for -- so this is a
    /// scheduling hint and a stale one is safe.
    #[must_use]
    pub fn has_room(&self) -> bool {
        self.running < self.capacity
    }

    /// Remaining sandbox slots on this node.
    #[must_use]
    pub fn free_slots(&self) -> u32 {
        self.capacity.saturating_sub(self.running)
    }

    /// Remaining allocatable CPU cores on this node, when bounded.
    #[must_use]
    pub fn free_cores(&self) -> Option<u32> {
        self.allocatable_cores
            .map(|budget| budget.saturating_sub(self.cores_used))
    }

    /// Whether this node has both a free sandbox slot and enough free cores
    /// for a request needing `cpus` cores.
    #[must_use]
    pub fn has_room_for(&self, cpus: u32) -> bool {
        self.has_room()
            && (!self.wasm || cpus <= 1)
            && self
                .allocatable_cores
                .is_none_or(|budget| self.cores_used.saturating_add(cpus) <= budget)
    }

    /// Maximum single-sandbox CPU request this node can ever accept (when not
    /// draining), or `None` if unbounded beyond the node's own host CPU count.
    #[must_use]
    pub fn max_request_cores(&self) -> Option<u32> {
        if self.wasm {
            Some(1)
        } else {
            self.allocatable_cores
        }
    }
}

/// Sandbox metadata keys that were renamed with the project (HyperMachine is
/// now IronHypervisor), old name first.
///
/// Records written before the rename, and clients written against it, still
/// use the old keys; [`normalize_metadata`] turns them into the new ones, so
/// a sandbox keeps its name and its compose network across the upgrade.
pub const RENAMED_METADATA_KEYS: [(&str, &str); 3] = [
    ("hm.name", "ih.name"),
    ("hm.compose.project", "ih.compose.project"),
    ("hm.compose.service", "ih.compose.service"),
];

/// Move each old metadata key to its new name. Where both are present the
/// new one wins and the old one is dropped, so there is only ever one name.
pub fn normalize_metadata(metadata: &mut BTreeMap<String, String>) {
    for (old, new) in RENAMED_METADATA_KEYS {
        if let Some(value) = metadata.remove(old) {
            metadata.entry(new.to_string()).or_insert(value);
        }
    }
}

/// `deserialize_with` for a metadata map: [`normalize_metadata`] on the way in.
///
/// # Errors
/// Whatever deserializing the map itself fails with.
pub fn deserialize_metadata<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut metadata = BTreeMap::<String, String>::deserialize(deserializer)?;
    normalize_metadata(&mut metadata);
    Ok(metadata)
}

/// A JSON request body with [`normalize_metadata`] applied to its `metadata`
/// object, or `None` when there is nothing to change (not JSON, no metadata,
/// or no old key in it). Values are moved as they are, string or not, so the
/// checks that follow see exactly what the client sent under the new name.
#[must_use]
pub fn normalize_metadata_body(body: &[u8]) -> Option<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    let metadata = value.get_mut("metadata")?.as_object_mut()?;
    let mut changed = false;
    for (old, new) in RENAMED_METADATA_KEYS {
        if let Some(moved) = metadata.remove(old) {
            changed = true;
            if !metadata.contains_key(new) {
                metadata.insert(new.to_string(), moved);
            }
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&value).ok()
}

/// A sandbox, as the node running it recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRecord {
    pub sandbox_id: String,
    /// Trusted creator principal; legacy records remain explicitly ownerless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<crate::ownership::OwnerId>,
    /// The creating key's team: who else may see and use it. `None` outside
    /// a multi-tenant deployment, and for records from before one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<crate::ownership::TeamId>,
    pub node_id: String,
    pub template_id: String,
    pub started_at_ms: u64,
    pub end_at_ms: u64,
    pub cpu_count: u32,
    pub memory_mb: u64,
    #[serde(default, deserialize_with = "deserialize_metadata")]
    pub metadata: BTreeMap<String, String>,
    pub envd_version: String,
    /// What `POST /sandboxes` answered with, verbatim, so `connect` and
    /// detail can repeat it rather than rebuild it.
    pub descriptor: Value,
    /// Suspended to its node's disk rather than running: it holds no VM and
    /// counts against no capacity until something resumes it.
    #[serde(default)]
    pub paused: bool,
    /// Paused into a snapshot store every node shares, so any node can
    /// resume it: it outlives the node that paused it, and a request for it
    /// goes to whichever node has room.
    #[serde(default)]
    pub portable: bool,
    /// Volumes mounted in it, remounted wherever it is resumed or forked.
    #[serde(
        default,
        rename = "volumeMounts",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub volume_mounts: Vec<VolumeMount>,
    /// Whether this sandbox runs on `--backend wasm` (`.iusnap` snapshots).
    #[serde(default, skip_serializing_if = "is_false")]
    pub wasm: bool,
}

/// The ID of the volume named `name`: derived, not drawn, so a control
/// plane knows which node holds a volume from its name as from its ID.
#[must_use]
pub fn volume_id(name: &str) -> String {
    let fnv = |seed: u64| {
        name.bytes().fold(seed, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
    };
    format!(
        "vol-{:016x}",
        fnv(0xcbf2_9ce4_8422_2325) ^ fnv(0x8422_2325_cbf2_9ce4).rotate_left(29)
    )
}

/// The ID of `team`'s volume named `name`. Outside a team, [`volume_id`]
/// itself; inside one, derived from the team too, so two teams each have
/// their own volume of a name and neither can reach the other's by it.
#[must_use]
pub fn team_volume_id(team: Option<&crate::ownership::TeamId>, name: &str) -> String {
    match team {
        None => volume_id(name),
        // A `/` is in no team label and no volume name, so no pair of them
        // collides with another, or with a teamless name.
        Some(team) => volume_id(&format!("{}/{name}", team.as_str())),
    }
}

/// A volume, by name, mounted at a path in a sandbox: E2B's
/// `SandboxVolumeMount`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMount {
    pub name: String,
    pub path: String,
}

impl SandboxRecord {
    /// Whether this sandbox survives its node: paused, into shared storage.
    #[must_use]
    pub fn survives_its_node(&self) -> bool {
        self.paused && self.portable
    }

    /// E2B's `SandboxState`: `running` or `paused`.
    #[must_use]
    pub fn state(&self) -> &'static str {
        if self.paused {
            "paused"
        } else {
            "running"
        }
    }

    /// E2B's `ListedSandbox`.
    #[must_use]
    pub fn listed(&self) -> Value {
        json!({
            "templateID": self.template_id,
            "sandboxID": self.sandbox_id,
            "clientID": self.sandbox_id,
            "startedAt": rfc3339(self.started_at_ms),
            "endAt": rfc3339(self.end_at_ms),
            "cpuCount": self.cpu_count,
            "memoryMB": self.memory_mb,
            // No disk of its own: the root filesystem is an initramfs in RAM.
            "diskSizeMB": 0,
            "metadata": self.metadata,
            "state": self.state(),
            "envdVersion": self.envd_version,
            // Not E2B's; which node runs it, for an operator.
            "nodeID": self.node_id,
        })
    }

    /// E2B's `SandboxDetail`: `ListedSandbox` plus the access token and
    /// domain a client needs to reach it.
    #[must_use]
    pub fn detail(&self) -> Value {
        let mut detail = self.listed();
        if let (Some(detail), Some(descriptor)) =
            (detail.as_object_mut(), self.descriptor.as_object())
        {
            for key in ["envdAccessToken", "domain"] {
                if let Some(value) = descriptor.get(key) {
                    detail.insert(key.to_string(), value.clone());
                }
            }
        }
        detail
    }
}

/// Something that happened, for the event stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterEvent {
    /// Unique, so a webhook delivery names the event it carried.
    #[serde(default)]
    pub id: String,
    pub at_ms: u64,
    /// `node-joined`, `sandbox-created`, `sandbox-deleted`, `sandbox-expired`,
    /// `sandbox-lost`.
    pub kind: String,
    pub node_id: String,
    #[serde(default)]
    pub sandbox_id: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    /// The template of the sandbox it concerns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    /// What E2B's webhook payload carries as `event_data`: the sandbox's
    /// metadata, and for a pause or an end, its execution so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// The team of the sandbox it concerns: who may read it, and whose
    /// webhooks receive it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<crate::ownership::TeamId>,
    /// The machine it concerns, by name, when it concerns one and not a
    /// sandbox: `machine-created`, `machine-started`, `machine-stopped`,
    /// `machine-deleted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl ClusterEvent {
    #[must_use]
    pub fn new(kind: &str, node_id: &str, sandbox_id: Option<&str>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            at_ms: now_ms(),
            kind: kind.to_string(),
            node_id: node_id.to_string(),
            sandbox_id: sandbox_id.map(str::to_string),
            detail: None,
            template_id: None,
            data: None,
            team_id: None,
            machine: None,
        }
    }

    /// The event for `record`'s sandbox: its template, its metadata, and --
    /// for a pause or an end -- how long it ran on what, as E2B reports it.
    #[must_use]
    pub fn with_record(mut self, record: &SandboxRecord) -> Self {
        self.template_id = Some(record.template_id.clone());
        self.team_id.clone_from(&record.team_id);
        let mut data = json!({ "sandbox_metadata": record.metadata });
        if matches!(
            self.kind.as_str(),
            "sandbox-paused" | "sandbox-deleted" | "sandbox-expired" | "sandbox-lost"
        ) {
            data["execution"] = json!({
                "started_at": rfc3339(record.started_at_ms),
                "vcpu_count": record.cpu_count,
                "memory_mb": record.memory_mb,
                "execution_time": self.at_ms.saturating_sub(record.started_at_ms),
            });
        }
        // What usage is added up from; not E2B's, and taken out of what an
        // E2B client or a webhook is given. See usage.rs.
        if let Some(entry) = crate::usage::entry(&self.kind, record) {
            data["ih_usage"] = entry;
        }
        self.data = Some(data);
        self
    }

    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    #[must_use]
    pub fn with_template(mut self, template_id: impl Into<String>) -> Self {
        self.template_id = Some(template_id.into());
        self
    }
}

/// A webhook: where a cluster sends the sandbox events it subscribes to,
/// signed with its secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Webhook {
    pub id: String,
    pub name: String,
    pub url: String,
    /// E2B event types (`sandbox.lifecycle.created`, ...); empty is all.
    pub events: Vec<String>,
    pub enabled: bool,
    /// Signs each payload; never returned by the API.
    pub secret: String,
    pub created_ms: u64,
    /// The team that made it, which receives only that team's events. `None`
    /// for an administrator's, which receives every event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<crate::ownership::TeamId>,
    /// The secret before the last rotation, which signs deliveries beside the
    /// new one until `previous_until_ms`, so a receiver can switch without a
    /// gap. Never returned by the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_until_ms: Option<u64>,
}

/// One attempt to deliver an event to a webhook: E2B's `WebhookDelivery`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub webhook_id: String,
    pub event_id: String,
    pub sandbox_id: String,
    pub event_type: String,
    /// `success` or `failed`.
    pub status: String,
    pub duration_ms: u64,
    pub request_body: String,
    pub request_url: String,
    pub response_status: Option<u16>,
    pub response_body: Option<String>,
    /// E2B's `errorClass`: `http_error`, `dns_error`, `timeout`,
    /// `transport_error`, `request_error`.
    pub error_class: Option<String>,
    pub error_message: Option<String>,
    pub at_ms: u64,
}

/// E2B's `metadata` query parameter: a URL-encoded `key=value&key=value`
/// string. A sandbox matches if it carries every pair.
#[must_use]
pub fn parse_metadata_query(query: &str) -> BTreeMap<String, String> {
    form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

/// Does `record` carry every pair in `wanted`?
#[must_use]
pub fn metadata_matches(record: &SandboxRecord, wanted: &BTreeMap<String, String>) -> bool {
    wanted
        .iter()
        .all(|(k, v)| record.metadata.get(k).is_some_and(|have| have == v))
}

/// A template name as E2B's clients may spell it -- `team/name:tag` -- as
/// a node names it. Template names hold neither `/` nor `:`.
#[must_use]
pub fn untagged(template: &str) -> &str {
    let name = template.rsplit_once('/').map_or(template, |(_, name)| name);
    name.split_once(':').map_or(name, |(name, _)| name)
}

#[cfg(test)]
mod tests {
    /// Two teams' volumes of one name are two volumes, and neither is the
    /// teamless volume of that name.
    #[test]
    fn a_volume_id_is_per_team() {
        use crate::ownership::TeamId;
        let red = TeamId::parse("red").unwrap();
        let blue = TeamId::parse("blue").unwrap();
        assert_eq!(
            super::team_volume_id(None, "data"),
            super::volume_id("data")
        );
        let ids = [
            super::team_volume_id(None, "data"),
            super::team_volume_id(Some(&red), "data"),
            super::team_volume_id(Some(&blue), "data"),
        ];
        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
        assert_ne!(ids[0], ids[2]);
        assert_eq!(super::team_volume_id(Some(&red), "data"), ids[1], "stable");
    }

    use super::*;

    #[test]
    fn template_names_as_e2b_spells_them() {
        assert_eq!(untagged("my-snap"), "my-snap");
        assert_eq!(untagged("my-snap:default"), "my-snap");
        assert_eq!(untagged("team/my-snap:v2"), "my-snap");
        assert_eq!(untagged("team/my-snap"), "my-snap");
    }

    fn record() -> SandboxRecord {
        SandboxRecord {
            owner_id: None,
            team_id: None,
            sandbox_id: "sbx-1".into(),
            node_id: "node-a".into(),
            template_id: "base".into(),
            started_at_ms: 1_700_000_000_000,
            end_at_ms: 1_700_000_300_000,
            cpu_count: 2,
            memory_mb: 1024,
            metadata: [("team".to_string(), "red".to_string())].into(),
            envd_version: "0.6.3".into(),
            descriptor: json!({"envdAccessToken": "tok", "sandboxID": "sbx-1"}),
            paused: false,
            portable: false,
            volume_mounts: Vec::new(),
            wasm: false,
        }
    }

    #[test]
    fn trusted_owner_roundtrips_and_legacy_records_stay_ownerless() {
        let mut owned = record();
        owned.owner_id = Some(crate::ownership::OwnerId::parse("principal-a").unwrap());
        let encoded = serde_json::to_value(&owned).unwrap();
        assert_eq!(encoded["owner_id"], "principal-a");
        assert_eq!(
            serde_json::from_value::<SandboxRecord>(encoded.clone()).unwrap(),
            owned
        );
        let mut legacy = encoded;
        legacy.as_object_mut().unwrap().remove("owner_id");
        assert!(serde_json::from_value::<SandboxRecord>(legacy)
            .unwrap()
            .owner_id
            .is_none());
        let mut malformed = serde_json::to_value(&owned).unwrap();
        malformed["owner_id"] = json!("untrusted/owner");
        assert!(serde_json::from_value::<SandboxRecord>(malformed).is_err());
        assert!(owned.listed().get("owner_id").is_none());
    }

    /// Every field E2B's `ListedSandbox` requires, because the SDK's
    /// generated parser raises on a missing one.
    #[test]
    fn listed_carries_every_required_field() {
        let listed = record().listed();
        for field in [
            "templateID",
            "sandboxID",
            "clientID",
            "startedAt",
            "cpuCount",
            "memoryMB",
            "diskSizeMB",
            "endAt",
            "state",
            "envdVersion",
        ] {
            assert!(listed.get(field).is_some(), "{field}");
        }
        assert_eq!(listed["startedAt"], "2023-11-14T22:13:20.000Z");
    }

    /// A paused sandbox lists as `paused`, which the SDK filters on; and a
    /// record written before the field existed reads as running.
    #[test]
    fn a_paused_record_lists_as_paused() {
        let mut r = record();
        assert_eq!(r.listed()["state"], "running");
        r.paused = true;
        assert_eq!(r.listed()["state"], "paused");
        let mut old = serde_json::to_value(record()).expect("encodes");
        old.as_object_mut().expect("an object").remove("paused");
        let old: SandboxRecord = serde_json::from_value(old).expect("still decodes");
        assert!(!old.paused);
    }

    #[test]
    fn detail_adds_the_token_and_where_it_runs() {
        let detail = record().detail();
        assert_eq!(detail["envdAccessToken"], "tok");
        assert_eq!(detail["nodeID"], "node-a");
    }

    #[test]
    fn metadata_filters_need_every_pair() {
        let r = record();
        assert!(metadata_matches(&r, &parse_metadata_query("team=red")));
        assert!(!metadata_matches(
            &r,
            &parse_metadata_query("team=red&env=prod")
        ));
        assert!(!metadata_matches(&r, &parse_metadata_query("team=blue")));
        assert!(metadata_matches(&r, &parse_metadata_query("")));
    }

    #[test]
    fn wasm_flag_is_omitted_when_false_and_defaults_false_for_legacy_records() {
        let mut r = record();
        let encoded = serde_json::to_value(&r).unwrap();
        assert!(encoded.get("wasm").is_none());
        let decoded: SandboxRecord = serde_json::from_value(encoded).unwrap();
        assert!(!decoded.wasm);

        r.wasm = true;
        let encoded_wasm = serde_json::to_value(&r).unwrap();
        assert_eq!(encoded_wasm["wasm"], json!(true));
        let decoded_wasm: SandboxRecord = serde_json::from_value(encoded_wasm).unwrap();
        assert!(decoded_wasm.wasm);

        let node = NodeInfo {
            id: "node-w".into(),
            api: "http://127.0.0.1:3980".into(),
            proxy: "127.0.0.1:3981".parse().unwrap(),
            capacity: 4,
            running: 0,
            heartbeat_ms: 0,
            version: "1.0.0".into(),
            jwk: None,
            templates: vec!["base".into()],
            template_metadata: BTreeMap::new(),
            wasm: false,
            allocatable_cores: None,
            cores_used: 0,
        };
        let encoded_node = serde_json::to_value(&node).unwrap();
        assert!(encoded_node.get("wasm").is_none());
        let decoded_node: NodeInfo = serde_json::from_value(encoded_node).unwrap();
        assert!(!decoded_node.wasm);

        let mut wasm_node = node;
        wasm_node.wasm = true;
        let encoded_wasm_node = serde_json::to_value(&wasm_node).unwrap();
        assert_eq!(encoded_wasm_node["wasm"], json!(true));
        let decoded_wasm_node: NodeInfo = serde_json::from_value(encoded_wasm_node).unwrap();
        assert!(decoded_wasm_node.wasm);
    }

    #[test]
    fn metadata_from_before_the_rename_keeps_its_name_and_network() {
        let mut metadata = BTreeMap::from([
            ("hm.name".to_string(), "api".to_string()),
            ("hm.compose.project".to_string(), "shop".to_string()),
            ("hm.compose.service".to_string(), "web".to_string()),
            ("team".to_string(), "red".to_string()),
        ]);
        normalize_metadata(&mut metadata);
        assert_eq!(
            metadata,
            BTreeMap::from([
                ("ih.name".to_string(), "api".to_string()),
                ("ih.compose.project".to_string(), "shop".to_string()),
                ("ih.compose.service".to_string(), "web".to_string()),
                ("team".to_string(), "red".to_string()),
            ])
        );
        // Both spellings: the new one wins and only one name is left.
        let mut both = BTreeMap::from([
            ("hm.name".to_string(), "old".to_string()),
            ("ih.name".to_string(), "new".to_string()),
        ]);
        normalize_metadata(&mut both);
        assert_eq!(
            both,
            BTreeMap::from([("ih.name".to_string(), "new".to_string())])
        );
    }

    #[test]
    fn a_stored_record_with_old_keys_reads_back_with_new_ones() {
        let mut value = serde_json::to_value(record()).unwrap();
        value["metadata"] = json!({"hm.name": "api", "hm.compose.project": "shop"});
        let record: SandboxRecord = serde_json::from_value(value).unwrap();
        assert_eq!(
            record.metadata.get("ih.name").map(String::as_str),
            Some("api")
        );
        assert_eq!(
            record
                .metadata
                .get("ih.compose.project")
                .map(String::as_str),
            Some("shop")
        );
        assert!(!record.metadata.contains_key("hm.name"));
    }

    #[test]
    fn a_create_body_with_old_keys_is_rewritten_and_others_are_left_alone() {
        let body = br#"{"templateID":"base","metadata":{"hm.name":42,"x":"y"}}"#;
        let rewritten: Value =
            serde_json::from_slice(&normalize_metadata_body(body).unwrap()).unwrap();
        // Moved as sent, not validated: the name check that follows rejects 42.
        assert_eq!(rewritten["metadata"], json!({"ih.name": 42, "x": "y"}));
        assert_eq!(rewritten["templateID"], json!("base"));
        for untouched in [
            &br#"{"metadata":{"ih.name":"api"}}"#[..],
            br#"{"templateID":"base"}"#,
            b"not json",
        ] {
            assert_eq!(normalize_metadata_body(untouched), None);
        }
    }
}
