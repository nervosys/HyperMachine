//! `ih2-sandboxd`: E2B's sandbox API and envd, for microVMs on one host.
//!
//! This began as `ih2-api/examples/e2b_compat.rs`, Phase 1 of
//! `docs/CUBESANDBOX_PARITY_ROADMAP.md`, and became a daemon in Phase 4 when
//! it gained what a node in a cluster needs: a capacity it enforces,
//! sandbox lifetimes (E2B's `timeout`), and registration with a shared store
//! so `ih2-control-plane` can schedule onto it. It runs the same alone.
//!
//! # What this actually is
//!
//! E2B's real architecture splits into two protocols: a control-plane REST
//! API (`api.e2b.app`, `POST /sandboxes` etc. â€” `spec/openapi.yml` in
//! `e2b-dev/E2B`) for lifecycle, and a separate in-guest daemon ("envd")
//! the SDK talks to *directly* for code execution, using its own
//! Connect-RPC/REST protocol. This implements the control-plane shape for
//! sandbox creation/deletion against `NewSandbox`/`Sandbox` from that spec
//! (real field names: `templateID`, `sandboxID`, `clientID`,
//! `envdVersion`), backed by a real VM boot -- `POST /sandboxes` here boots
//! an actual `ih2-agent` guest, the same one `cold_start.rs` measures.
//!
//! It also boots, per sandbox, a real per-VM envd endpoint --
//! `ih2_api::envd_process` and `ih2_api::envd_filesystem`, speaking both gRPC
//! and the Connect protocol on one port -- rather than leaving `exec` as this
//! file's only way to run something. `POST /sandboxes` returns a non-standard
//! `processPort` naming where that listener is bound, alongside the hostname
//! E2B's own SDK would use; `ih2_api::sandbox_proxy` resolves that hostname,
//! so an unmodified SDK does point at this. `exec` remains as the simpler
//! non-gRPC path for a plain `curl` test.
//!
//! # A sandbox's network
//!
//! Without `--network`, a guest has a vsock channel to its agent and nothing
//! else: no NIC, no route out. That remains the default, because it is the
//! strongest form of the control NVIDIA's sandboxing guidance puts first --
//! block outbound access to unknown destinations.
//!
//! With `--network`, every sandbox gets a virtio-net device whose far end is
//! an `ih2_net::gateway::Gateway`: a userspace router that decides each
//! connection and DNS query against the sandbox's policy and opens the
//! allowed ones from the host. The policy is E2B's own `NewSandbox` fields --
//! `allow_internet_access`, `network.allowOut`, `network.denyOut`, and
//! `network.rules` for header injection into HTTPS -- and
//! `PUT /sandboxes/{id}/network` replaces it on a running sandbox, as E2B's
//! does. A sandbox that configures nothing gets `--egress-default`, which is
//! `deny` unless the operator says otherwise; see `ih2_net::network_policy`
//! for that and the other deliberate differences from E2B.
//!
//! # In a cluster
//!
//! With `--cluster-store redis://...`, the node joins a cluster: it
//! announces itself (API URL, proxy address, capacity, load) with a TTL it
//! renews, writes a record for every sandbox it runs and deletes it when the
//! sandbox ends, and refuses API calls that do not carry the cluster token --
//! so a node's port is not a way around the control plane's API key. See
//! `ih2_cluster`.
//!
//! # Pausing, resuming, forking
//!
//! E2B's lifecycle API, on sandboxes restored from the template: `pause`
//! writes a sandbox to disk as only the pages it changed since its restore
//! and releases its VM; `connect` (or `resume`) brings it back under the same
//! ID and token; `lifecycle.on_timeout = "pause"` pauses at the timeout
//! instead of killing; `auto_resume` lets a request through the proxy resume
//! it; and `fork` checkpoints a running sandbox in place and starts copies of
//! it. With `--evict-idle-after`, a full node pauses its longest-idle
//! `auto_resume` sandbox to make room, and parks requests for a slot rather
//! than refusing them -- many more sandboxes than VMs, the way Agent
//! Substrate multiplexes actors onto workers. Paused sandboxes live on this
//! node's disk, over this node's template, and end with the process.
//!
//! # Who can reach it
//!
//! The API and the sandbox proxy listen on `127.0.0.1` unless the node has a
//! `--cluster-token` (or mTLS), in which case they listen on `0.0.0.0` so a
//! control plane can dial them. `--bind ADDR` chooses the address for both. A
//! non-loopback address with neither is refused at start unless
//! `--allow-unauthenticated` is given, which logs a warning. The token guards
//! the API, and also the proxy: with a token, every connection to the proxy port
//! must open with an `IH2-PROXY` authentication line only a holder of the token
//! (the control plane) can make, or it is closed. `--proxy-open` keeps the old
//! unauthenticated proxy. See `docs/SANDBOXES.md`, "Where a node listens".
//!
//! # Running it
//!
//! ```text
//! IH2_KERNEL=/var/tmp/kbuild/bzImage IH2_INITRD=/var/tmp/kbuild/initramfs.cpio.gz \
//!   cargo run --release -p ih2-sandboxd -- --port 3980
//! ```
//!
//! Then, from another shell (a v1 create lives 15 s unless `timeout` says
//! otherwise, as in E2B):
//!
//! ```text
//! curl -s -X POST localhost:3980/sandboxes -d '{"templateID":"base","timeout":300}' | tee /tmp/sbx.json
//! SBX=$(jq -r .sandboxID /tmp/sbx.json)
//! PORT=$(jq -r .processPort /tmp/sbx.json)
//! TOKEN=$(jq -r .envdAccessToken /tmp/sbx.json)
//! curl -s -X POST localhost:3980/sandboxes/$SBX/exec -d '{"cmd":"echo hello from a real microVM"}'
//! grpcurl -plaintext -H "X-Access-Token: $TOKEN" -import-path crates/ih2-api/proto -proto process.proto \
//!   -d '{"process":{"cmd":"/bin/sh","args":["-c","echo via envd-shaped grpc"]}}' \
//!   localhost:$PORT process.Process/Start
//! curl -s -X DELETE localhost:3980/sandboxes/$SBX
//! ```

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use ih2_agent::{AgentVM, Capability, CapabilitySet};
use ih2_api::sandbox_proxy::{self, PortMap};
use ih2_cluster::control::CLUSTER_TOKEN_HEADER;
use ih2_cluster::metrics::{Counter, Exposition, Histogram};
use ih2_cluster::model::{
    metadata_matches, now_ms, parse_metadata_query, ClusterEvent, SandboxRecord,
};
use ih2_cluster::names::{NameReservation, SandboxName, NAME_OPERATION_HEADER};
use ih2_cluster::node::{NodeAgent, NodeConfig};
use ih2_net::gateway::socks::Socks5Proxy;
use ih2_net::gateway::{mitm::Authority, Gateway, GatewayConfig, GatewayHandle};
use ih2_net::network_policy::{Cidr, Headers, NetworkPolicy, Verdict};

use guest_setup::{append_ca_without_shell, guest_has_no_shell};

mod boot_diagnostics;
mod builds;
mod checkpoint_files;
mod checkpoints;
mod cloud_login;
#[cfg(target_os = "linux")]
mod cpu_watch;
mod daytona;
mod disk_cap;
#[cfg(target_os = "linux")]
mod disk_image;
mod disks;
#[cfg(target_os = "linux")]
mod e2fs_jail;
#[cfg(target_os = "linux")]
mod memory_watch;
// Machines boot from ext4 root disks made with mkfs.ext4 and Unix file
// modes; see machines_unsupported.rs for other hosts.
mod env_vars;
mod forwards;
mod git_repos;
mod guest_setup;
mod guest_shields;
mod history;
mod identity;
mod idle;
mod initramfs;
mod lit_repos;
mod local_network;
#[cfg(any(target_os = "linux", windows))]
mod machines;
#[cfg(not(any(target_os = "linux", windows)))]
#[path = "machines_unsupported.rs"]
mod machines;
mod networks;
mod pool;
mod private_source;
mod process_backend;
mod processes;
mod reboot;
#[cfg(any(target_os = "linux", windows))]
mod seed;
mod shares;
mod shields;
mod sized;
// Volumes are served with openat2 and O_PATH, which only Linux has; see
// volumes_unsupported.rs for what other hosts answer.
#[cfg(target_os = "linux")]
mod ninep;
mod oci;
mod snapshots;
mod telemetry;
#[cfg(target_os = "linux")]
mod volumes;
#[cfg(not(target_os = "linux"))]
#[path = "volumes_unsupported.rs"]
mod volumes;

const GUEST_CID_BASE: u64 = 100;

/// The port an E2B client asks for when it wants a sandbox's envd.
///
/// Not a port anything here binds: it is the number in the hostname
/// `{port}-{sandboxID}.{domain}`, which the proxy resolves to whichever local
/// port that sandbox's listener actually got. E2B's own envd listens on this,
/// so an SDK asks for it by name and should not have to know what it became.
const ENVD_PORT: u16 = 49983;

/// What `envdVersion` reports.
///
/// It has to be a version number, not a description: the SDK parses this
/// with PEP 440 and compares it against thresholds to decide which features
/// to use. The honest string this used to return -- "ih2-guest-agentd/0 (not
/// envd)" -- made every `Sandbox.connect()` raise `InvalidVersion` before it
/// did anything else.
///
/// A single number cannot be accurate, because what is implemented here is
/// not a prefix of envd's history. The SDK's own thresholds, against what
/// this actually does:
///
/// | threshold | feature | here |
/// | --- | --- | --- |
/// | 0.1.4 | recursive watch | yes |
/// | 0.3.0 | stdin on commands | yes |
/// | 0.4.0 | default user | no users at all; the field is ignored |
/// | 0.5.2 | CloseStdin | yes |
/// | 0.5.7 | octet-stream upload | yes -- `ih2_api::envd_files`, multipart too; not gzip |
/// | 0.6.2 | xattr file metadata | **no** -- `metadata` is always empty |
/// | 0.6.3 | entry info on watch events | yes |
///
/// 0.6.3 is chosen because the alternative is worse: a lower number would
/// turn off watch entry info, which really works, to avoid claiming xattrs,
/// which fail gracefully anyway -- absent metadata reads as empty rather
/// than as an error. Claiming less would cost a working feature and buy
/// nothing. A gzip-compressed upload is refused with 415, which only a
/// caller asking for `gzip=True` sends.
const ENVD_VERSION: &str = "0.6.3";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Backend {
    #[default]
    Vm,
    Process,
    /// Wasm machines: unkernel's Linux compiled to WebAssembly, run by
    /// IronUnkernel's `iu`. No VM, no KVM, no root, no namespaces.
    Wasm,
}

impl Backend {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "vm" => Ok(Self::Vm),
            "process" => Ok(Self::Process),
            "wasm" => Ok(Self::Wasm),
            other => Err(format!("--backend is vm, process or wasm, not {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum GuestTransport {
    #[default]
    Mmio,
    Pci,
}

impl GuestTransport {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "mmio" => Ok(Self::Mmio),
            "pci" => Ok(Self::Pci),
            other => Err(format!("--guest-transport is mmio or pci, not {other}")),
        }
    }
}

#[derive(Clone)]
struct Options {
    /// Folders a machine may mount, by name (`--share`, `--share-ro`). Only
    /// a Windows node can share one.
    shares: std::collections::BTreeMap<String, shares::Offered>,
    /// Whether a machine may ask for this host's GPUs (`--share-gpus`). Only
    /// a Windows node can share them.
    share_gpus: bool,
    /// How sandboxes run: microVMs (`vm`, default), Linux namespaces and
    /// overlayfs (`process`, no VM, no KVM, no root), or wasm machines
    /// (`wasm`, no VM, no KVM, no root, no namespaces).
    backend: Backend,
    /// IronUnkernel's `iu`, for `--backend wasm` (`--wasm-iu` or `IH2_IU`).
    wasm_iu: Option<std::path::PathBuf>,
    /// The base kernel for `--backend wasm`, an unkernel `.wasm` with its
    /// initrd bundled (`--wasm-kernel` or `IH2_WASM_KERNEL`).
    wasm_kernel: Option<String>,
    /// Refuse `--backend wasm` startup if the host Linux kernel lacks Landlock
    /// confinement for `iu` (`--require-wasm-confinement`).
    require_wasm_confinement: bool,
    /// Base rootfs directory for `--backend process` (`--rootfs` or `IH2_ROOTFS`).
    rootfs: Option<String>,
    /// Directory for process-backend unpacked images and per-sandbox state
    /// (`--process-dir`).
    process_dir: Option<std::path::PathBuf>,
    /// Extra read-only host binds for `--backend process` (`--process-bind`).
    process_binds: Vec<ih2_sandbox::Bind>,
    /// The disk a `--backend process` sandbox may use, in bytes
    /// (`--process-disk-mb`); see `disk_cap`.
    process_disk_bytes: Option<u64>,
    /// Whether a daemon that cannot give each sandbox a disk image of its own
    /// holds it to `process_disk_bytes` through `ih2_quotafs` instead of
    /// measuring (`--process-disk-fuse auto|off`); see
    /// `process_backend::DiskHold`.
    process_disk_fuse: bool,
    /// Whether `--backend process` moves into a delegated systemd scope when
    /// it has no delegated cgroup (`--process-scope auto|off`); see
    /// `process_backend::enter_delegated_scope`.
    process_scope: bool,
    /// Whether each `--backend process` sandbox gets the users `/etc/subuid`
    /// gives this one beyond root (`--process-ids auto|off`); see
    /// `process_backend::users_beyond_root`.
    process_ids: bool,
    port: u16,
    proxy_port: u16,
    /// `--bind`: the address both listeners (API and proxy) bind. Unset, it is
    /// loopback, or every address when the node authenticates its callers.
    bind: Option<String>,
    /// `--allow-unauthenticated`: bind beyond loopback with no cluster token
    /// and no mTLS, so that anyone who can reach the node can use it.
    allow_unauthenticated: bool,
    /// `--proxy-open`: do not require the cluster token's authentication line
    /// on the proxy port, as before it existed. Only matters with a token.
    proxy_open: bool,
    /// What `bind` and the rest decided: where the listeners are bound.
    bind_ip: std::net::IpAddr,
    /// Both must be given for the proxy to speak TLS; either alone is an
    /// error rather than a silent downgrade to plaintext.
    tls_cert: Option<String>,
    tls_key: Option<String>,
    kernel: String,
    initrd: String,
    /// A sandbox's memory and vCPUs, unless its template sets its own.
    memory_mb: u64,
    cpu_cores: u32,
    ready_timeout: Duration,
    cold_start_concurrency: Option<usize>,
    guest_transport: GuestTransport,
    /// Give each sandbox a NIC behind a gateway. Off by default.
    network: bool,
    /// Private operator policy; exact sandbox IDs, never guest-supplied secrets.
    egress_secrets_file: Option<String>,
    /// Additional operator trust roots for intercepted upstream TLS.
    egress_upstream_ca: Option<String>,
    /// What a sandbox that configures no network policy gets.
    egress_default: Verdict,
    /// Accept an `egressProxy` on a private or internal address.
    allow_private_egress_proxy: bool,
    /// `--shield-dir`, `--shield-min-monitor`, `--shield-two-keys`,
    /// `--shield-guests`.
    shields: shields::ShieldOptions,
    /// Refuse a template-build upload whose name is not the SHA-256 of its
    /// bytes. Off by default: the E2B SDK names one by its own digest of the
    /// file list, not of the tar.
    verify_upload_hash: bool,
    /// Reserved ranges a sandbox's `allowOut` may open. Empty: none may, so
    /// no tenant rule reaches this host's network or the cluster's store.
    tenant_reserved: Vec<Cidr>,
    /// Sandboxes this node runs at once. A create beyond it is refused with
    /// 503, which a control plane reads as "try another node".
    capacity: u32,
    /// Join a cluster through this store (`redis://...`).
    cluster_store: Option<String>,
    cluster_namespace: String,
    node_id: Option<String>,
    /// How a control plane reaches this node's API and proxy. Required in a
    /// cluster: the addresses this binds (0.0.0.0) are not ones to dial.
    advertise_api: Option<String>,
    /// `host:port`; a name is resolved once, at startup, since the store
    /// records an address.
    advertise_proxy: Option<String>,
    /// Required on every API call when set.
    cluster_token: Option<String>,
    node_ttl: Duration,
    registration_reconcile_interval: Option<Duration>,
    /// Boot every sandbox instead of restoring it from a template.
    no_template: bool,
    /// Refuse startup if any configured snapshot template cannot be prepared.
    require_template: bool,
    /// A directory shared by every node, mounted at the same path on each:
    /// templates, the egress CA and paused sandboxes, so a sandbox paused on
    /// one node resumes on any.
    snapshot_store: Option<std::path::PathBuf>,
    /// Mutual TLS for the API and the envd proxy: the CA peers must be
    /// signed by, and this node's certificate (carrying the nodes' shared
    /// name) and key.
    mtls_ca: Option<String>,
    mtls_cert: Option<String>,
    mtls_key: Option<String>,
    /// Workload identity: the issuer URL tokens name (and that serves their
    /// keys), the SPIFFE trust domain, and a signing key to use rather than
    /// share through the snapshot store or generate.
    identity_issuer: Option<String>,
    trust_domain: String,
    identity_key: Option<std::path::PathBuf>,
    /// Do not offer sandboxes' NICs checksum and segmentation offload.
    no_net_offload: bool,
    /// Refuse to start unless this is the FIPS build and IronCrypto passes its
    /// self-tests and enters approved mode: TLS then offers only FIPS 140-3
    /// approved algorithms. IronCrypto holds no CMVP certificate.
    fips: bool,
    /// Templates beyond `base` (which is `IH2_INITRD`): name and initramfs,
    /// from `--template NAME=PATH`.
    templates: Vec<(String, String)>,
    /// What a template built from an OCI image gets beside it: the guest
    /// agent, busybox, init, and optionally a bash shim and CA bundle.
    guest_kit: Option<std::path::PathBuf>,
    /// Where volumes are kept; the snapshot store's `volumes` when unset,
    /// so every node sharing it has them.
    volume_dir: Option<String>,
    /// Where disks are kept: this node's own, never the snapshot store. See
    /// disks.rs.
    disk_dir: Option<String>,
    /// Where machines -- long-lived VMs -- are kept: this node's own.
    machine_dir: Option<String>,
    /// The node's ports that may be published for machines, first and last.
    /// See machines/ports.rs.
    machine_ports: (u16, u16),
    /// The node's address those ports listen on. Its loopback unless said:
    /// publishing a port does not by itself put a guest on a network.
    machine_port_address: std::net::IpAddr,
    /// PVH firmware that machines created from a disk image boot.
    firmware: Option<String>,
    /// The guest agent's binary, for machines from a disk image that ask to
    /// run it: built for the guest's own userspace, since it is a
    /// distribution's and not this project's. See machines.rs.
    guest_agent: Option<String>,
    /// Where the raw disk images machines may be created from are.
    image_dir: Option<String>,
    /// The `lit` binary environments' repositories are cloned with.
    lit: Option<std::path::PathBuf>,
    /// The Lit remotes they may be cloned from. See lit_repos.rs.
    lit_remotes: Vec<String>,
    /// Remotes a Git repository may be cloned from, by `--git-remote`.
    git_remotes: Vec<String>,
    /// What a private Git remote is cloned with, by `--git-credential`.
    git_credentials: Vec<git_repos::Credential>,
    /// Whether a sandbox's own `git` may use them too, by
    /// `--git-credential-in-sandbox`: the gateway sets them on its requests.
    git_in_sandbox: bool,
    /// A team's own credentials, by `--team-git-credential TEAM=PREFIX=VAR`:
    /// used by that team's sandboxes' own `git`, first, whether or not the
    /// node-wide ones are shared.
    team_git_credentials: Vec<(ih2_cluster::ownership::TeamId, git_repos::Credential)>,
    /// What the flags said about pushing metrics over OTLP; the environment
    /// is consulted when they are parsed. See ih2_cluster::otlp.
    otlp_flags: ih2_cluster::otlp::Flags,
    /// Where metrics are pushed, if anywhere.
    otlp: Option<ih2_cluster::otlp::Config>,
    /// Let webhooks reach loopback, private and link-local addresses.
    allow_private_webhooks: bool,
    /// Let image pulls reach registries (and bearer realms) on loopback,
    /// private, link-local and other non-public addresses.
    allow_private_registries: bool,
    /// When non-empty, the only registry hosts (and realm hosts) a pull may
    /// use: `--registry-allow HOST`, repeatable.
    registry_allow: Vec<String>,
    /// Run e2fsprogs on guest-written filesystems even where it cannot be
    /// confined (see `e2fs_jail`); refused otherwise.
    allow_unconfined_e2fs_tools: bool,
    /// Prefault a restored guest's working set. Off by default: it halves
    /// the page faults and exits a restore takes, and did not change create
    /// latency measurably on the nested-KVM host it was tried on, where it
    /// also costs a probe restore at startup and ~3 ms of each launch. Kept,
    /// and opt-in, for a bare-metal host to measure.
    prefault: bool,
    /// When full, pause a sandbox that resumes on traffic and has been idle
    /// this long, to make room.
    evict_idle_after: Option<Duration>,
    /// How many restored sandboxes to keep ready for creates to take.
    warm_pool: usize,
    /// How many templates at sizes not their own to keep. See sized.rs.
    sized_templates: usize,
    /// The disk they may take together, in GiB of guest memory.
    sized_template_disk_gb: u64,
    /// Sizes to build the base template at when the node starts.
    template_sizes: Vec<Sizes>,
    /// Boot template guests with a placeholder disk, so a sandbox that asks
    /// for a disk can be restored from a template and given it.
    disk_slot: bool,
    /// Pause a sandbox that has been idle this long, whether or not the node
    /// is full, unless its create set `idleTimeout` itself. See idle.rs.
    idle_pause_after: Option<Duration>,
    /// Put a sandbox idle this long in standby: vCPUs stopped, memory kept.
    idle_standby_after: Option<Duration>,
    /// Checkpoint every sandbox this often without being asked, unless its
    /// create set `autoCheckpoint` itself. See checkpoints.rs.
    auto_checkpoint_every: Option<Duration>,
}

fn parse_options() -> Result<Options, String> {
    let mut opts = Options {
        shares: std::collections::BTreeMap::new(),
        share_gpus: false,
        backend: Backend::default(),
        rootfs: std::env::var("IH2_ROOTFS").ok().filter(|v| !v.is_empty()),
        process_dir: None,
        process_binds: Vec::new(),
        process_disk_bytes: None,
        process_disk_fuse: true,
        process_scope: true,
        process_ids: true,
        wasm_iu: None,
        wasm_kernel: None,
        require_wasm_confinement: false,
        port: 3980,
        proxy_port: 3981,
        bind: None,
        allow_unauthenticated: false,
        proxy_open: false,
        bind_ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        tls_cert: None,
        tls_key: None,
        kernel: String::new(),
        initrd: String::new(),
        memory_mb: 1024,
        cpu_cores: 1,
        ready_timeout: Duration::from_secs(15),
        cold_start_concurrency: None,
        guest_transport: GuestTransport::default(),
        network: false,
        egress_secrets_file: None,
        egress_upstream_ca: None,
        egress_default: Verdict::Deny,
        allow_private_egress_proxy: false,
        shields: shields::ShieldOptions::default(),
        verify_upload_hash: false,
        tenant_reserved: Vec::new(),
        capacity: 16,
        cluster_store: None,
        cluster_namespace: "default".to_string(),
        node_id: None,
        advertise_api: None,
        advertise_proxy: None,
        cluster_token: std::env::var("IH2_CLUSTER_TOKEN")
            .ok()
            .filter(|t| !t.is_empty()),
        node_ttl: Duration::from_secs(9),
        registration_reconcile_interval: None,
        no_template: false,
        require_template: false,
        prefault: false,
        no_net_offload: false,
        fips: false,
        templates: Vec::new(),
        guest_kit: std::env::var_os("IH2_GUEST_KIT").map(Into::into),
        volume_dir: None,
        disk_dir: None,
        machine_dir: None,
        machine_ports: (20000, 29999),
        machine_port_address: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        firmware: None,
        guest_agent: None,
        image_dir: None,
        lit: None,
        lit_remotes: Vec::new(),
        git_remotes: Vec::new(),
        git_credentials: Vec::new(),
        git_in_sandbox: false,
        team_git_credentials: Vec::new(),
        otlp_flags: ih2_cluster::otlp::Flags::default(),
        otlp: None,
        allow_private_webhooks: false,
        allow_private_registries: false,
        registry_allow: Vec::new(),
        allow_unconfined_e2fs_tools: false,
        snapshot_store: None,
        mtls_ca: None,
        mtls_cert: None,
        mtls_key: None,
        identity_issuer: None,
        trust_domain: "hv2.local".to_string(),
        identity_key: None,
        evict_idle_after: None,
        warm_pool: 0,
        sized_templates: sized::DEFAULT_LIMIT,
        sized_template_disk_gb: sized::DEFAULT_DISK_GB,
        template_sizes: Vec::new(),
        disk_slot: false,
        idle_pause_after: None,
        auto_checkpoint_every: None,
        idle_standby_after: None,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].clone();
        let value = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match args[i].as_str() {
            "--backend" => opts.backend = Backend::parse(&value(&mut i)?)?,
            "--rootfs" => opts.rootfs = Some(value(&mut i)?),
            "--process-dir" => opts.process_dir = Some(value(&mut i)?.into()),
            "--wasm-iu" => opts.wasm_iu = Some(value(&mut i)?.into()),
            "--wasm-kernel" => opts.wasm_kernel = Some(value(&mut i)?),
            "--require-wasm-confinement" => opts.require_wasm_confinement = true,
            "--process-bind" => opts
                .process_binds
                .push(process_backend::parse_bind(&value(&mut i)?)?),
            "--process-disk-mb" => {
                opts.process_disk_bytes = Some(disk_cap::parse_mb(&value(&mut i)?)?);
            }
            "--process-disk-fuse" => {
                opts.process_disk_fuse = match value(&mut i)?.as_str() {
                    "auto" => true,
                    "off" => false,
                    other => {
                        return Err(format!("--process-disk-fuse: {other:?} is not auto or off"));
                    }
                };
            }
            "--process-ids" => {
                opts.process_ids = match value(&mut i)?.as_str() {
                    "auto" => true,
                    "off" => false,
                    other => {
                        return Err(format!("--process-ids: {other:?} is not auto or off"));
                    }
                };
            }
            "--process-scope" => {
                opts.process_scope = match value(&mut i)?.as_str() {
                    "auto" => true,
                    "off" => false,
                    other => {
                        return Err(format!("--process-scope: {other:?} is not auto or off"));
                    }
                };
            }
            "--port" => opts.port = value(&mut i)?.parse().map_err(|e| format!("{e}"))?,
            "--proxy-port" => {
                opts.proxy_port = value(&mut i)?.parse().map_err(|e| format!("{e}"))?;
            }
            "--bind" => opts.bind = Some(value(&mut i)?),
            "--allow-unauthenticated" => opts.allow_unauthenticated = true,
            "--proxy-open" => opts.proxy_open = true,
            "--tls-cert" => opts.tls_cert = Some(value(&mut i)?),
            "--tls-key" => opts.tls_key = Some(value(&mut i)?),
            "--memory-gb" => {
                opts.memory_mb = parse_guest_memory(&value(&mut i)?, 1024)?;
            }
            "--memory-mb" => opts.memory_mb = parse_guest_memory(&value(&mut i)?, 1)?,
            "--cpu-cores" => {
                opts.cpu_cores = value(&mut i)?
                    .parse()
                    .map_err(|_| "--cpu-cores requires a positive u32 integer".to_string())?;
                if opts.cpu_cores == 0 {
                    return Err("--cpu-cores requires a positive u32 integer".to_string());
                }
            }
            "--guest-transport" => opts.guest_transport = GuestTransport::parse(&value(&mut i)?)?,
            "--network" => opts.network = true,
            "--egress-secrets-file" => opts.egress_secrets_file = Some(value(&mut i)?),
            "--egress-upstream-ca" => opts.egress_upstream_ca = Some(value(&mut i)?),
            "--no-template" => opts.no_template = true,
            "--no-command-history" => history::disable_node(),
            "--require-template" => opts.require_template = true,
            "--prefault" => opts.prefault = true,
            "--no-net-offload" => opts.no_net_offload = true,
            "--fips" => opts.fips = true,
            "--guest-kit" => opts.guest_kit = Some(value(&mut i)?.into()),
            "--volume-dir" => opts.volume_dir = Some(value(&mut i)?),
            "--volume-reserve-percent" => {
                let percent: u64 = value(&mut i)?.parse().map_err(|e| format!("{e}"))?;
                if percent > 100 {
                    return Err("--volume-reserve-percent: 0 to 100".to_string());
                }
                volumes::set_reserve_percent(percent);
            }
            "--volume-max-bytes" => {
                volumes::set_max_bytes(value(&mut i)?.parse().map_err(|e| format!("{e}"))?);
            }
            "--volume-max-inodes" => {
                volumes::set_max_inodes(value(&mut i)?.parse().map_err(|e| format!("{e}"))?);
            }
            "--disk-dir" => opts.disk_dir = Some(value(&mut i)?),
            "--machine-dir" => opts.machine_dir = Some(value(&mut i)?),
            "--share" => shares::offer(&mut opts.shares, &value(&mut i)?, false)?,
            "--share-ro" => shares::offer(&mut opts.shares, &value(&mut i)?, true)?,
            "--share-gpus" => opts.share_gpus = true,
            "--machine-ports" => {
                opts.machine_ports = machine_port_range(&value(&mut i)?)?;
            }
            "--machine-port-address" => {
                let given = value(&mut i)?;
                opts.machine_port_address = given
                    .parse()
                    .map_err(|e| format!("--machine-port-address {given}: {e}"))?;
            }
            "--firmware" => opts.firmware = Some(value(&mut i)?),
            "--guest-agent" => opts.guest_agent = Some(value(&mut i)?),
            "--image-dir" => opts.image_dir = Some(value(&mut i)?),
            "--lit" => opts.lit = Some(value(&mut i)?.into()),
            "--lit-remote" => {
                let remote = value(&mut i)?;
                reqwest::Url::parse(&remote).map_err(|e| format!("--lit-remote {remote}: {e}"))?;
                opts.lit_remotes.push(remote);
            }
            "--git-remote" => {
                let remote = value(&mut i)?;
                reqwest::Url::parse(&remote).map_err(|e| format!("--git-remote {remote}: {e}"))?;
                opts.git_remotes.push(remote);
            }
            "--git-credential" => {
                let given = value(&mut i)?;
                let (prefix, variable) = given
                    .split_once('=')
                    .ok_or("--git-credential takes PREFIX=ENVIRONMENT_VARIABLE")?;
                reqwest::Url::parse(prefix)
                    .map_err(|e| format!("--git-credential {prefix}: {e}"))?;
                let userinfo = std::env::var(variable)
                    .map_err(|_| format!("--git-credential: {variable} is not set"))?;
                opts.git_credentials
                    .push(git_repos::Credential::new(prefix, &userinfo)?);
            }
            "--git-credential-in-sandbox" => opts.git_in_sandbox = true,
            "--team-git-credential" => {
                let given = value(&mut i)?;
                let usage = "--team-git-credential takes TEAM=PREFIX=ENVIRONMENT_VARIABLE";
                let (team, rest) = given.split_once('=').ok_or(usage)?;
                let (prefix, variable) = rest.split_once('=').ok_or(usage)?;
                let team = ih2_cluster::ownership::TeamId::parse(team)
                    .map_err(|e| format!("--team-git-credential {team}: {e}"))?;
                reqwest::Url::parse(prefix)
                    .map_err(|e| format!("--team-git-credential {prefix}: {e}"))?;
                let userinfo = std::env::var(variable)
                    .map_err(|_| format!("--team-git-credential: {variable} is not set"))?;
                opts.team_git_credentials
                    .push((team, git_repos::Credential::new(prefix, &userinfo)?));
            }
            "--otlp-endpoint" => opts.otlp_flags.endpoint = Some(value(&mut i)?),
            "--otlp-header" => opts.otlp_flags.headers.push(value(&mut i)?),
            "--otlp-interval" => {
                let given = value(&mut i)?;
                opts.otlp_flags.interval_secs = Some(
                    given
                        .parse()
                        .map_err(|_| format!("--otlp-interval {given}: seconds"))?,
                );
            }
            "--allow-private-webhooks" => opts.allow_private_webhooks = true,
            "--allow-private-registries" => opts.allow_private_registries = true,
            "--registry-allow" => opts.registry_allow.push(value(&mut i)?),
            "--allow-unconfined-e2fs-tools" => opts.allow_unconfined_e2fs_tools = true,
            "--template" => {
                let spec = value(&mut i)?;
                let (name, path) = spec
                    .split_once('=')
                    .ok_or_else(|| format!("--template is NAME=INITRAMFS, not {spec}"))?;
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                {
                    return Err(format!(
                        "--template name {name:?}: letters, digits, - _ . only"
                    ));
                }
                opts.templates.push((name.to_string(), path.to_string()));
            }
            "--snapshot-store" => opts.snapshot_store = Some(value(&mut i)?.into()),
            "--mtls-ca" => opts.mtls_ca = Some(value(&mut i)?),
            "--mtls-cert" => opts.mtls_cert = Some(value(&mut i)?),
            "--mtls-key" => opts.mtls_key = Some(value(&mut i)?),
            "--identity-issuer" => opts.identity_issuer = Some(value(&mut i)?),
            "--trust-domain" => opts.trust_domain = value(&mut i)?,
            "--identity-key" => opts.identity_key = Some(value(&mut i)?.into()),
            "--cold-start-concurrency" => {
                let limit: usize = value(&mut i)?
                    .parse()
                    .map_err(|_| "--cold-start-concurrency requires 1..1024")?;
                if !(1..=1024).contains(&limit) {
                    return Err("--cold-start-concurrency requires 1..1024".into());
                }
                opts.cold_start_concurrency = Some(limit);
            }
            "--capacity" => opts.capacity = value(&mut i)?.parse().map_err(|e| format!("{e}"))?,
            "--cluster-store" => opts.cluster_store = Some(value(&mut i)?),
            "--cluster-namespace" => opts.cluster_namespace = value(&mut i)?,
            "--node-id" => opts.node_id = Some(value(&mut i)?),
            "--advertise-api" => opts.advertise_api = Some(value(&mut i)?),
            "--advertise-proxy" => {
                opts.advertise_proxy = Some(value(&mut i)?);
            }
            "--cluster-token" => opts.cluster_token = Some(value(&mut i)?),
            "--registration-reconcile-interval" => {
                opts.registration_reconcile_interval =
                    Some(parse_registration_reconcile_interval(&value(&mut i)?)?);
            }
            "--node-ttl" => {
                opts.node_ttl =
                    Duration::from_secs(value(&mut i)?.parse().map_err(|e| format!("{e}"))?);
            }
            "--allow-private-egress-proxy" => opts.allow_private_egress_proxy = true,
            "--verify-upload-hash" => opts.verify_upload_hash = true,
            "--tenant-reserved-cidr" => {
                let text = value(&mut i)?;
                opts.tenant_reserved
                    .push(Cidr::parse(&text).map_err(|e| format!("--tenant-reserved-cidr: {e}"))?);
            }
            "--idle-pause-after" => {
                let secs: u64 = value(&mut i)?.parse().map_err(|e| format!("{e}"))?;
                idle::check_window(secs).map_err(|e| format!("--idle-pause-after: {e}"))?;
                opts.idle_pause_after = (secs > 0).then(|| Duration::from_secs(secs));
            }
            "--auto-checkpoint-every" => {
                let secs: u64 = value(&mut i)?.parse().map_err(|e| format!("{e}"))?;
                checkpoints::check_interval(secs)
                    .map_err(|e| format!("--auto-checkpoint-every: {e}"))?;
                opts.auto_checkpoint_every = (secs > 0).then(|| Duration::from_secs(secs));
            }
            "--idle-standby-after" => {
                let secs: u64 = value(&mut i)?.parse().map_err(|e| format!("{e}"))?;
                idle::check_window(secs).map_err(|e| format!("--idle-standby-after: {e}"))?;
                opts.idle_standby_after = (secs > 0).then(|| Duration::from_secs(secs));
            }
            "--disk-slot" => opts.disk_slot = true,
            "--sized-templates" => {
                let most: usize = value(&mut i)?.parse().map_err(|e| format!("{e}"))?;
                if most > 64 {
                    return Err("--sized-templates is at most 64".into());
                }
                opts.sized_templates = most;
            }
            "--template-size" => opts.template_sizes.push(sized::parse(&value(&mut i)?)?),
            "--sized-template-disk-gb" => {
                let gb: u64 = value(&mut i)?.parse().map_err(|e| format!("{e}"))?;
                if gb > 4096 {
                    return Err("--sized-template-disk-gb is at most 4096".into());
                }
                opts.sized_template_disk_gb = gb;
            }
            "--warm-pool" => {
                let spares: usize = value(&mut i)?.parse().map_err(|e| format!("{e}"))?;
                if spares > 64 {
                    return Err("--warm-pool is at most 64".into());
                }
                opts.warm_pool = spares;
            }
            "--evict-idle-after" => {
                opts.evict_idle_after = Some(Duration::from_secs(
                    value(&mut i)?.parse().map_err(|e| format!("{e}"))?,
                ));
            }
            "--shield-dir" => opts.shields.dir = Some(value(&mut i)?.into()),
            "--shield-min-monitor" => {
                opts.shields.policy.min_monitor_secs = value(&mut i)?
                    .parse()
                    .map_err(|e| format!("--shield-min-monitor: {e}"))?;
            }
            "--shield-two-keys" => opts.shields.policy.distinct_enforcer = true,
            "--shield-guests" => opts.shields.guests = true,
            "--egress-default" => {
                opts.egress_default = match value(&mut i)?.as_str() {
                    "deny" => Verdict::Deny,
                    "allow" => Verdict::Allow,
                    other => return Err(format!("--egress-default is allow or deny, not {other}")),
                };
            }
            "--help" | "-h" => {
                println!(
                    "usage: ih2-sandboxd [--backend vm|process|wasm] [--rootfs DIR] [--process-dir DIR] [--process-bind HOST:INSIDE ...] [--process-disk-mb N] [--process-disk-fuse auto|off] [--process-scope auto|off] [--process-ids auto|off] [--wasm-iu BIN] [--wasm-kernel FILE] [--require-wasm-confinement] [--port N] [--proxy-port N] [--bind ADDR] [--allow-unauthenticated] [--proxy-open] [--memory-gb N | --memory-mb N] [--cpu-cores N] \
                     [--capacity N] [--guest-transport mmio|pci] [--cold-start-concurrency N] [--no-template | --require-template] [--prefault] [--sized-templates N] [--sized-template-disk-gb N] [--template-size CPUSxMB ...] [--no-net-offload] [--template NAME=PATH ...] [--guest-kit DIR] [--guest-agent BIN] [--snapshot-store DIR] [--shield-dir DIR [--shield-min-monitor SECS] [--shield-two-keys] [--shield-guests]] [--mtls-ca F --mtls-cert F --mtls-key F] [--identity-issuer URL] [--trust-domain D] [--identity-key PKCS8-DER] [--evict-idle-after SECS] [--idle-pause-after SECS] \
                     [--network [--egress-default deny|allow] [--allow-private-egress-proxy] \
                     [--tenant-reserved-cidr CIDR]...] \
                     [--tls-cert F --tls-key F] \
                     [--registry-allow HOST]... [--allow-private-registries] [--allow-unconfined-e2fs-tools] \
                     [--otlp-endpoint URL [--otlp-header KEY=VALUE]... [--otlp-interval SECS]] \
                     [--lit BIN [--lit-remote URL]...] [--git-remote URL]... [--git-credential PREFIX=ENV]... \
                     [--cluster-store redis://H:P --advertise-api URL --advertise-proxy H:P \
                     [--node-id ID] [--cluster-namespace NS] [--cluster-token T] [--node-ttl SECS] [--registration-reconcile-interval SECS]]\n\
                     With --backend vm (default): IH2_KERNEL and IH2_INITRD name the guest.\n\
                     With --backend process (Linux, no VM/KVM/root): --guest-agent (or IH2_GUEST_AGENTD) names ih2-guest-agentd, and --rootfs (or IH2_ROOTFS) / --template NAME=DIR name rootfs directories.\n\
                     With --backend wasm (Linux, no VM/KVM/root/namespaces): --wasm-iu (or IH2_IU) names IronUnkernel's iu, --wasm-kernel (or IH2_WASM_KERNEL) / --template NAME=FILE name unkernel .wasm kernels, and --guest-agent (or IH2_WASM_AGENTD) names ih2-guest-agentd built for aarch64 Linux; --process-dir holds its state.\n\
                     IH2_CLUSTER_TOKEN may carry the cluster token.\n\
                     --bind ADDR is the address the API and the proxy listen on: 127.0.0.1 unless the node \
                     has a cluster token or mTLS, then 0.0.0.0. A non-loopback ADDR with neither is refused \
                     unless --allow-unauthenticated. With a cluster token the proxy port also requires the \
                     token's authentication line (only the control plane sends it); --proxy-open turns that off."
                );
                std::process::exit(0);
            }
            other => return Err(format!("unrecognised argument {other}")),
        }
        i += 1;
    }
    if opts.require_wasm_confinement && opts.backend != Backend::Wasm {
        return Err("--require-wasm-confinement requires --backend wasm".to_string());
    }
    if opts.process_disk_bytes.is_some() && opts.backend != Backend::Process {
        return Err("--process-disk-mb requires --backend process".to_string());
    }
    match opts.backend {
        Backend::Vm => {
            opts.kernel = std::env::var("IH2_KERNEL").map_err(|_| {
                "IH2_KERNEL must name a bzImage -- this server has no template store yet, \
                 only the one guest image cold_start.rs also uses"
                    .to_string()
            })?;
            opts.initrd = std::env::var("IH2_INITRD").map_err(|_| {
                "IH2_INITRD must name an initramfs running ih2-guest-agentd".to_string()
            })?;
        }
        Backend::Process | Backend::Wasm => {
            if opts.network && opts.backend == Backend::Process {
                return Err(
                    "--network is not yet supported with --backend process (process sandboxes \
                     run in an isolated loopback-only network namespace)"
                        .to_string(),
                );
            }
            if opts.require_template && opts.backend == Backend::Process {
                return Err(
                    "--require-template applies to snapshot templates (--backend vm or \
                     --backend wasm), not --backend process"
                        .to_string(),
                );
            }
            if opts.warm_pool > 0 && opts.backend == Backend::Process {
                return Err("--warm-pool requires --backend vm or --backend wasm".to_string());
            }
            if opts.disk_slot {
                return Err("--disk-slot requires --backend vm".to_string());
            }
            if !opts.template_sizes.is_empty() && opts.backend == Backend::Process {
                return Err("--template-size requires --backend vm or --backend wasm".to_string());
            }
            if opts.backend == Backend::Wasm {
                for size in &opts.template_sizes {
                    if size.cpus != 1 {
                        return Err(format!(
                            "--template-size {}x{}: a wasm machine has one vCPU",
                            size.cpus, size.memory_mb
                        ));
                    }
                }
            }
            if opts.idle_standby_after.is_some() && opts.backend == Backend::Process {
                return Err(
                    "--idle-standby-after requires --backend vm or --backend wasm".to_string(),
                );
            }
            if opts.auto_checkpoint_every.is_some() && opts.backend == Backend::Process {
                return Err(
                    "--auto-checkpoint-every requires --backend vm or --backend wasm".to_string(),
                );
            }
            if opts.backend == Backend::Wasm {
                let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
                if opts.wasm_iu.is_none() {
                    opts.wasm_iu = env("IH2_IU").map(Into::into);
                }
                if opts.wasm_kernel.is_none() {
                    opts.wasm_kernel = env("IH2_WASM_KERNEL");
                }
                // Not IH2_GUEST_AGENTD or the guest kit's: those are built for
                // the host, and a wasm machine runs aarch64 programs.
                if opts.guest_agent.is_none() {
                    opts.guest_agent = env("IH2_WASM_AGENTD");
                }
                if opts.wasm_iu.is_none() {
                    return Err(
                        "--backend wasm needs IronUnkernel's iu: pass --wasm-iu PATH or \
                                set IH2_IU"
                            .to_string(),
                    );
                }
                if opts.wasm_kernel.is_none() {
                    return Err("--backend wasm needs a guest kernel: pass --wasm-kernel \
                                unkernel.wasm or set IH2_WASM_KERNEL"
                        .to_string());
                }
                if opts.guest_agent.is_none() {
                    return Err(
                        "--backend wasm needs ih2-guest-agentd built for aarch64 Linux: \
                                pass --guest-agent PATH or set IH2_WASM_AGENTD"
                            .to_string(),
                    );
                }
            }
            if opts.guest_agent.is_none() {
                opts.guest_agent = std::env::var("IH2_GUEST_AGENTD")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .or_else(|| {
                        opts.guest_kit
                            .as_ref()
                            .map(|dir| dir.join("ih2-guest-agentd").to_string_lossy().into_owned())
                    });
            }
            if opts.guest_agent.is_none() {
                return Err(
                    "--backend process needs ih2-guest-agentd: pass --guest-agent PATH or set \
                     IH2_GUEST_AGENTD"
                        .to_string(),
                );
            }
        }
    }
    if opts.no_template && opts.require_template {
        return Err("--require-template conflicts with --no-template".to_string());
    }
    if opts.registration_reconcile_interval.is_some()
        && (opts.cluster_store.is_none() || opts.cluster_token.as_deref().unwrap_or("").is_empty())
    {
        return Err("--registration-reconcile-interval requires --cluster-store and a nonempty cluster token".into());
    }
    opts.otlp = ih2_cluster::otlp::configure(
        &opts.otlp_flags,
        |name| std::env::var(name).ok(),
        "ih2-sandboxd",
    )?;
    opts.bind_ip = bind_address(
        opts.bind.as_deref(),
        opts.authenticates(),
        opts.allow_unauthenticated,
        opts.cluster_store
            .is_some()
            .then_some(opts.advertise_api.as_deref())
            .flatten(),
    )?;
    Ok(opts)
}

impl Options {
    /// Whether this node asks its callers to prove who they are: a cluster
    /// token on the API, or mutual TLS on both ports.
    fn authenticates(&self) -> bool {
        self.cluster_token.as_deref().is_some_and(|t| !t.is_empty())
            || (self.mtls_ca.is_some() && self.mtls_cert.is_some() && self.mtls_key.is_some())
    }
}

/// Where the API and the proxy listen.
///
/// The node's API runs commands in guests, reads their files, and makes
/// machines; its proxy reaches whatever a machine publishes with `proxy:true`,
/// a desktop among them. Neither is safe to offer to a network unless callers
/// are authenticated, so with no `--bind` the node listens on loopback alone --
/// until it has a cluster token (or mTLS), which is cluster mode, where the
/// control plane must reach it, and then on every address. A `--bind` beyond
/// loopback without either is a node open to whoever can reach it: refused,
/// unless `--allow-unauthenticated` says that is meant. A node in a cluster
/// that advertises an address other than loopback but listens on loopback
/// could never be reached, which is also refused, rather than left to fail
/// quietly.
fn bind_address(
    bind: Option<&str>,
    authenticated: bool,
    allow_unauthenticated: bool,
    advertised_api: Option<&str>,
) -> Result<std::net::IpAddr, String> {
    use std::net::{IpAddr, Ipv4Addr};
    let ip = match bind {
        Some(text) => text
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .map_err(|_| {
                format!("--bind takes an IP address (127.0.0.1, 0.0.0.0, ::), not {text:?}")
            })?,
        None if authenticated => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    if !ip.is_loopback() && !authenticated && !allow_unauthenticated {
        return Err(format!(
            "--bind {ip} would offer this node, unauthenticated, to every host that can reach              it: anyone could run commands in its sandboxes, read their files, create machines,              and reach the ports they publish. Give the node a --cluster-token (or \
             IH2_CLUSTER_TOKEN) or mTLS, or bind 127.0.0.1, or pass --allow-unauthenticated if \
             that is really intended"
        ));
    }
    if ip.is_loopback() {
        if let Some(api) = advertised_api {
            let host = api
                .split_once("://")
                .map_or(api, |(_, rest)| rest)
                .split('/')
                .next()
                .unwrap_or_default();
            let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
            let host = host.trim_start_matches('[').trim_end_matches(']');
            if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
                return Err(format!(
                    "this node listens on loopback only ({ip}) but advertises {api}, where \
                     a control plane could not reach it. Give it a --cluster-token (or \
                     IH2_CLUSTER_TOKEN), which lets it listen on every address, or pass \
                     --bind ADDR --allow-unauthenticated"
                ));
            }
        }
    }
    Ok(ip)
}

/// `FIRST-LAST`, as `--machine-ports` gives it: the node's ports that may be
/// published for machines.
fn machine_port_range(text: &str) -> Result<(u16, u16), String> {
    let (first, last) = text
        .split_once('-')
        .ok_or_else(|| format!("--machine-ports {text}: FIRST-LAST"))?;
    let port = |part: &str| {
        part.trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| format!("--machine-ports {text}: {part:?} is not a port"))
    };
    let (first, last) = (port(first)?, port(last)?);
    if first > last {
        return Err(format!(
            "--machine-ports {text}: the first is after the last"
        ));
    }
    Ok((first, last))
}

fn parse_registration_reconcile_interval(value: &str) -> Result<Duration, String> {
    let seconds: u64 = value
        .parse()
        .map_err(|_| "--registration-reconcile-interval requires 1..3600 seconds".to_string())?;
    if !(1..=3600).contains(&seconds) {
        return Err("--registration-reconcile-interval requires 1..3600 seconds".into());
    }
    Ok(Duration::from_secs(seconds))
}

fn parse_guest_memory(value: &str, multiplier: u64) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|amount| *amount > 0)
        .and_then(|amount| amount.checked_mul(multiplier))
        .ok_or_else(|| {
            "guest memory requires a positive integer with a representable MiB size".to_string()
        })
}

#[cfg(test)]
mod guest_transport_tests {
    use super::{guest_cmdline, GuestTransport};
    #[test]
    fn selection_is_explicit_and_invalid_values_are_refused() {
        assert_eq!(GuestTransport::default(), GuestTransport::Mmio);
        assert_eq!(GuestTransport::parse("mmio").unwrap(), GuestTransport::Mmio);
        assert_eq!(GuestTransport::parse("pci").unwrap(), GuestTransport::Pci);
        for value in ["", "PCI", "automatic", "none"] {
            assert!(GuestTransport::parse(value).is_err());
        }
    }
    #[test]
    fn equal_boot_arguments_cannot_share_cross_transport_templates() {
        let historical = format!(
            "{}\0{}\0{}\0{}\0{}",
            guest_cmdline(false, GuestTransport::Mmio),
            1024,
            1,
            false,
            ""
        );
        let mut mmio = historical.clone();
        let mut pci = historical.clone();
        super::append_template_transport(&mut mmio, GuestTransport::Mmio);
        super::append_template_transport(&mut pci, GuestTransport::Pci);
        assert_eq!(
            mmio, historical,
            "existing MMIO cache identity must remain stable"
        );
        assert_ne!(mmio, pci, "PCI snapshots cannot be used by MMIO guests");
    }
    #[test]
    fn pci_boot_keeps_network_config_and_interrupt_discovery() {
        let mmio = guest_cmdline(false, GuestTransport::Mmio);
        let pci = guest_cmdline(false, GuestTransport::Pci);
        assert!(mmio.contains(ih2_core::BootSource::MICROVM_FAST_BOOT_ARGS));
        for option in [
            "8250.nr_uarts=1",
            "i8042.noaux",
            "i8042.nomux",
            "i8042.nopnp",
            "i8042.dumbkbd",
        ] {
            assert!(
                pci.split_whitespace().any(|arg| arg == option),
                "missing {option}"
            );
        }
        for option in ["pci=off", "noapic", "nolapic"] {
            assert!(
                !pci.split_whitespace().any(|arg| arg == option),
                "PCI requires enumeration and interrupts: {option}"
            );
        }
        assert!(guest_cmdline(true, GuestTransport::Pci)
            .contains(&super::GatewayConfig::default().kernel_ip_arg()));
    }
    #[test]
    fn mmio_guests_skip_pci_enumeration_and_pci_guests_keep_it() {
        let has = |line: String, arg: &str| line.split_whitespace().any(|a| a == arg);
        assert!(has(guest_cmdline(false, GuestTransport::Mmio), "pci=off"));
        assert!(has(guest_cmdline(true, GuestTransport::Mmio), "pci=off"));
        assert!(!has(guest_cmdline(false, GuestTransport::Pci), "pci=off"));
        // The rest of the fast set is unchanged.
        assert!(super::MMIO_BOOT_ARGS.starts_with(ih2_core::BootSource::MICROVM_FAST_BOOT_ARGS));
    }
}

#[cfg(test)]
mod guest_sizing_tests {
    use super::parse_guest_memory;

    #[test]
    fn memory_conversion_rejects_zero_invalid_and_overflow() {
        for value in ["0", "-1", "true", "1.5", "18446744073709551616"] {
            assert!(parse_guest_memory(value, 1).is_err());
            assert!(parse_guest_memory(value, 1024).is_err());
        }
        assert!(parse_guest_memory("18014398509481984", 1024).is_err());
        assert_eq!(
            parse_guest_memory("18014398509481983", 1024).unwrap(),
            u64::MAX - 1023
        );
        assert_eq!(parse_guest_memory("2", 1024).unwrap(), 2048);
        assert_eq!(parse_guest_memory("512", 1).unwrap(), 512);
    }
}

/// One booted sandbox: the VM handle, and the handle needed to shut down
/// its own `process.Process` gRPC listener when the sandbox is destroyed.
/// `templateID` is echoed back to the caller at creation time but nothing
/// here needs to remember it afterward -- there's no template store yet
/// (every sandbox boots the same `IH2_KERNEL`/`IH2_INITRD`), so tracking it
/// per-sandbox would be a field nothing reads.
struct LiveSandbox {
    vm: Arc<AgentVM>,
    process_shutdown: tokio::sync::oneshot::Sender<()>,
    /// Where that listener is, so a failed pause can route to it again.
    process_addr: std::net::SocketAddr,
    /// Its share of capacity, given back when it pauses or ends.
    _slot: Slot,
    /// What its timeout does, and whether traffic resumes it.
    lifecycle: Lifecycle,
    /// Its network as asked for, kept current by `PUT .../network`, for
    /// when it pauses into a store another node may resume it from.
    network_request: Option<NetworkRequest>,
    /// Requests in flight to it through the proxy, and when it was last used.
    activity: Arc<Activity>,
    /// What `POST /sandboxes` answered with.
    ///
    /// Kept so `POST /sandboxes/{id}/connect` can answer with exactly the
    /// same thing. The SDK calls that on every `Sandbox.connect()` and reads
    /// the reply as the sandbox's identity; reconstructing it from parts
    /// would be two descriptions of one sandbox, free to drift apart.
    descriptor: SandboxResponse,
    /// The sandbox's network, when the server gives it one.
    network: Option<LiveNetwork>,
    /// What listing, detail and the cluster store say about it -- including
    /// when it ends, which the expiry task enforces.
    record: SandboxRecord,
    /// Original trusted owner, retained only while registration is uncertain.
    /// This is local state and is never serialized into records or guests.
    pending_registration: Option<PendingRegistration>,
}

#[derive(Clone)]
enum PendingRegistration {
    Named(NameReservation),
    Unnamed { event: String },
}

struct LiveNetwork {
    gateway: GatewayHandle,
    /// The loop carrying frames between the guest's NIC and the gateway.
    bridge: tokio::task::JoinHandle<()>,
}

struct AppState {
    opts: Options,
    /// Present when `--backend process`: Linux namespaces + overlayfs config;
    /// or `--backend wasm`, with its `wasm` set.
    process: Option<process_backend::ProcessConfig>,
    /// Signs the leaves the gateway presents when a rule injects headers.
    /// One per server process; its certificate is installed in each guest.
    authority: Option<Arc<Authority>>,
    secret_scopes: Option<Arc<ih2_net::secret_substitution::ScopedStores>>,
    /// The Git credentials the gateway presents to a sandbox's own requests.
    host_git: HostGit,
    upstream_roots: Vec<tokio_rustls::rustls::pki_types::CertificateDer<'static>>,
    /// Test-only DNS resolver override for deterministic gateway interception tests.
    #[cfg(test)]
    resolver: Option<Arc<dyn ih2_net::gateway::Resolver>>,
    sandboxes: Mutex<HashMap<String, LiveSandbox>>,
    next_cid: Mutex<u64>,
    /// What the proxy resolves a sandbox hostname to. Shared with the proxy
    /// task, which only reads it; every write happens here, on create and
    /// destroy, so a name stops resolving the moment its VM goes away.
    routes: Arc<PortMap>,
    /// Capacity, as permits: one held by every running sandbox and every
    /// one being brought up. Held from the moment a create is accepted, not
    /// from when its VM is up, or a burst of creates all see room for
    /// themselves. A semaphore because its waiters are served in order: a
    /// request parked for a slot is not overtaken, again and again, by
    /// creates that arrived after it.
    slots: Arc<tokio::sync::Semaphore>,
    core_slots: Option<(u32, Arc<tokio::sync::Semaphore>)>,
    /// Optional cold-boot budget, held through agent readiness. Restores bypass it.
    cold_boot_slots: Option<Arc<tokio::sync::Semaphore>>,
    /// This node's membership of a cluster, if it has one.
    node: Option<NodeAgent>,
    /// Sends lifecycle events to webhooks; over the cluster store, or this
    /// node's own in memory when it has no cluster.
    events: ih2_cluster::events::Dispatcher,
    /// What sandboxes are restored from, by template name, when not booted.
    /// Grows while the node runs, as templates are built.
    templates: parking_lot::RwLock<BTreeMap<String, Arc<Template>>>,
    /// Every template this node offers, and its initramfs -- `base` always.
    initrds: parking_lot::RwLock<BTreeMap<String, String>>,
    /// Process-backend templates built by steps (`builds::finalize`), mapped to
    /// their owning team (`None` for operator/personal builds), so team isolation
    /// and deletion work identically to VM snapshots.
    built_process_templates:
        parking_lot::RwLock<BTreeMap<String, Option<ih2_cluster::ownership::TeamId>>>,
    /// Extra `newc` cpio rootfs archives for OCI-built `--backend wasm`
    /// templates, keyed by template name (used on cold boot or sized-template
    /// builds; restores map `template.iusnap` directly).
    wasm_initrds: parking_lot::RwLock<BTreeMap<String, std::path::PathBuf>>,
    /// Templates being built, or whose build failed, by name.
    builds: Mutex<BTreeMap<String, TemplateBuild>>,
    /// Guest ports reached through the proxy, by sandbox and port.
    forwards: forwards::Forwards,
    /// Each sandbox's metric samples and log, by sandbox ID.
    telemetry: telemetry::Telemetry,
    /// Sandboxes restored ahead of the creates that will take them.
    pool: pool::Pool,
    /// Templates' sandboxes' sizes, where they are not the node's.
    sizes: parking_lot::RwLock<BTreeMap<String, Sizes>>,
    /// Templates built again at sizes not their own. See sized.rs.
    sized: sized::SizedTemplates,
    /// Sandboxes' snapshots, by name: templates too, to a create.
    snapshots: parking_lot::RwLock<BTreeMap<String, Arc<snapshots::Snapshot>>>,
    /// Template builds by steps (E2B's `Template.build`), by build ID.
    step_builds: builds::Builds,
    /// The upload tokens offered for `COPY` files, each good for one scope's
    /// upload of one hash to one template.
    uploads: builds::UploadGrants,
    /// For pulling images to build templates from.
    http: reqwest::Client,
    metrics: NodeMetrics,
    /// Sandboxes this node suspended to disk, under `suspend_dir`.
    paused: Mutex<HashMap<String, PausedSandbox>>,
    suspend_dir: std::path::PathBuf,
    /// Each sandbox's checkpoints on this node: see checkpoints.rs.
    checkpoints: checkpoints::Index,
    /// Shared with other nodes, when `--snapshot-store` names one.
    store: Option<SnapshotStore>,
    /// This node's name in the cluster, or `local`.
    node_id: String,
    /// Signs sandboxes' workload tokens, when sandboxes have a network.
    identity: Option<Arc<identity::Identity>>,
    /// One lock per sandbox that has paused, resumed or forked.
    transitions: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Named networks joining sandboxes on this node to each other, with no
    /// cluster or mTLS required: see `local_network`. Shared with every
    /// sandbox's gateway, which looks membership up live on every DNS
    /// question and every connection, so a `connect` or `disconnect` takes
    /// effect at once rather than needing the gateway rebuilt.
    local_networks: Arc<local_network::Registry>,
    /// Shields laid over every sandbox's network: see shields.rs.
    shields: shields::NodeShields,
}

/// What `/metrics` reports beyond live gauges.
#[derive(Default)]
struct NodeMetrics {
    creates_ok: Counter,
    creates_full: Counter,
    creates_rejected: Counter,
    creates_error: Counter,
    create_latency: Histogram,
    ended_deleted: Counter,
    ended_expired: Counter,
    pauses: Counter,
    resumes: Counter,
    auto_resumes: Counter,
    evictions: Counter,
    forks_ok: Counter,
    forks_failed: Counter,
    reboots: Counter,
    pause_latency: Histogram,
    resume_latency: Histogram,
    checkpoint_latency: Histogram,
    /// How pushes over OTLP went, when there are any.
    otlp: Arc<ih2_cluster::otlp::Outcomes>,
}

impl AppState {
    fn sync_cores_used_locked(&self, guard: &HashMap<String, LiveSandbox>) {
        if let Some(node) = &self.node {
            let cores_used = match &self.core_slots {
                Some((budget, sem)) => {
                    budget.saturating_sub(u32::try_from(sem.available_permits()).unwrap_or(*budget))
                }
                None => guard
                    .values()
                    .fold(0u32, |acc, live| acc.saturating_add(live.record.cpu_count)),
            };
            node.set_cores_used(cores_used);
        }
    }

    pub(crate) fn sync_cores_used(&self) {
        let guard = self.sandboxes.lock();
        self.sync_cores_used_locked(&guard);
    }

    pub(crate) fn running(&self) -> u32 {
        let guard = self.sandboxes.lock();
        let count = u32::try_from(guard.len()).unwrap_or(u32::MAX);
        self.sync_cores_used_locked(&guard);
        count
    }

    /// Whether this node reads the team header, from the same settings
    /// `require_cluster_token` gates on.
    fn team_attribution(&self) -> TeamAttribution {
        TeamAttribution {
            clustered: self.node.is_some(),
            authenticated_cluster: self
                .opts
                .cluster_token
                .as_ref()
                .is_some_and(|token| !token.is_empty()),
        }
    }
}

/// A slot against capacity, given back when dropped -- so a create that fails
/// halfway, by error or by panic, does not leak one, and a sandbox that
/// pauses or ends gives its back without being told to.
struct Slot {
    _guest: tokio::sync::OwnedSemaphorePermit,
    _cores: Option<tokio::sync::OwnedSemaphorePermit>,
}

// â”€â”€ E2B wire shapes -- field names taken directly from e2b-dev/E2B's
// spec/openapi.yml (`NewSandbox`, `Sandbox` schemas), not invented. â”€â”€

#[derive(Debug, Deserialize)]
struct NewSandbox {
    #[serde(rename = "templateID")]
    template_id: Option<String>,
    /// Seconds to live. The spec's default differs by route: 15 on
    /// `POST /sandboxes`, 300 on `POST /v2/sandboxes`.
    timeout: Option<u64>,
    #[serde(default, deserialize_with = "ih2_cluster::model::deserialize_metadata")]
    metadata: BTreeMap<String, String>,
    /// Snake case in the spec, unlike every other field.
    allow_internet_access: Option<bool>,
    network: Option<SandboxNetworkConfig>,
    #[serde(rename = "autoPause")]
    auto_pause: Option<bool>,
    #[serde(rename = "autoPauseMemory")]
    auto_pause_memory: Option<bool>,
    #[serde(rename = "autoResume")]
    auto_resume: Option<AutoResume>,
    /// Workload identity: named tokens the egress gateway mints per request.
    iam: Option<SandboxIam>,
    /// Volumes to mount, by name, at paths in the guest.
    #[serde(rename = "volumeMounts", default)]
    volume_mounts: Vec<ih2_cluster::model::VolumeMount>,
    /// A disk to attach, held by this sandbox alone until it ends. Not
    /// E2B's: see disks.rs.
    #[serde(rename = "diskMount")]
    disk_mount: Option<disks::DiskMount>,
    /// Environment variables for every command the sandbox runs. Never
    /// returned: see env_vars.rs.
    #[serde(rename = "envVars", default)]
    env_vars: BTreeMap<String, String>,
    /// Processors and memory of its own, where the template's are not what
    /// is wanted. A sandbox of a size its template was not snapshotted at
    /// is booted rather than restored, which takes longer than a restore.
    /// Not E2B's.
    #[serde(rename = "cpuCount")]
    cpu_count: Option<u32>,
    #[serde(rename = "memoryMB")]
    memory_mb: Option<u64>,
    /// A named set of variables and files of the caller's team to start
    /// with, under `envVars`. See ih2_cluster::environments.
    environment: Option<String>,
    /// `false` keeps no history of its commands; see history.rs. Not E2B's.
    #[serde(rename = "commandHistory")]
    command_history: Option<bool>,
    /// Seconds without use after which the sandbox pauses -- to disk, and
    /// resumed by the next request when `autoResume` is on. 0 turns off a
    /// node's `--idle-pause-after`. Not E2B's: see idle.rs.
    #[serde(rename = "idleTimeout")]
    idle_timeout: Option<u64>,
    /// Seconds between checkpoints the node takes of the sandbox by itself,
    /// each replacing the last. 0 turns off a node's
    /// `--auto-checkpoint-every`. Not E2B's: see checkpoints.rs.
    #[serde(rename = "autoCheckpoint")]
    auto_checkpoint: Option<u64>,
}

/// `SandboxIam`: a non-empty `tokens` map turns workload identity on.
#[derive(Debug, Default, Deserialize)]
struct SandboxIam {
    #[serde(default)]
    tokens: BTreeMap<String, SandboxIamToken>,
}

/// `SandboxIamToken`: who a token is for, and what kind it is.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SandboxIamToken {
    audience: String,
    #[serde(rename = "tokenType")]
    token_type: String,
}

/// E2B's `iam.tokens`, checked: names a placeholder can carry, and the one
/// type the API accepts. A sandbox with tokens needs a network to use them
/// through, and a node with an identity to mint them.
fn iam_tokens(
    iam: Option<&SandboxIam>,
    network: bool,
) -> Result<BTreeMap<String, SandboxIamToken>, String> {
    let Some(iam) = iam else {
        return Ok(BTreeMap::new());
    };
    for (name, token) in &iam.tokens {
        if !identity::valid_token_name(name) {
            return Err(format!(
                "iam token name {name:?} cannot carry '{{', '}}' or control characters"
            ));
        }
        if token.token_type != identity::JWT_SVID {
            return Err(format!(
                "iam token {name:?}: tokenType {:?} is not supported; {} is",
                token.token_type,
                identity::JWT_SVID
            ));
        }
        if token.audience.is_empty() {
            return Err(format!("iam token {name:?} needs an audience"));
        }
    }
    if !iam.tokens.is_empty() && !network {
        return Err(
            "iam tokens are injected by the egress gateway, and this server gives sandboxes no \
             network (start it with --network)"
                .into(),
        );
    }
    Ok(iam.tokens.clone())
}

/// `SandboxAutoResumeConfig`.
#[derive(Debug, Deserialize)]
struct AutoResume {
    #[serde(default)]
    enabled: bool,
}

/// The longest a sandbox may be asked to live, in seconds: E2B's own limit
/// for its paid tier, 24 hours. A lifetime is a resource claim.
const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// `SandboxNetworkConfig`, and `SandboxNetworkUpdateConfig` -- the same
/// fields that matter here.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct SandboxNetworkConfig {
    #[serde(rename = "allowOut", default)]
    allow_out: Vec<String>,
    #[serde(rename = "denyOut", default)]
    deny_out: Vec<String>,
    #[serde(default)]
    rules: HashMap<String, Vec<SandboxNetworkRule>>,
    #[serde(rename = "egressProxy")]
    egress_proxy: Option<SandboxEgressProxyConfig>,
    /// Only on the update shape.
    allow_internet_access: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SandboxEgressProxyConfig {
    address: String,
    username: Option<String>,
    password: Option<String>,
}

/// The egress proxy a request names, checked the way E2B checks it: an
/// address that does not resolve, or resolves into a private or internal
/// range, is refused before the sandbox exists -- unless the operator has
/// said their proxy lives on such a network.
async fn egress_proxy_from(
    opts: &Options,
    network: Option<&SandboxNetworkConfig>,
) -> Result<Option<Socks5Proxy>, String> {
    resolve_egress_proxy(opts.allow_private_egress_proxy, network).await
}

async fn resolve_egress_proxy(
    allow_private: bool,
    network: Option<&SandboxNetworkConfig>,
) -> Result<Option<Socks5Proxy>, String> {
    let Some(config) = network.and_then(|n| n.egress_proxy.as_ref()) else {
        return Ok(None);
    };
    let proxy = Socks5Proxy::new(
        &config.address,
        config.username.as_deref(),
        config.password.as_deref(),
    )?;
    let addresses: Vec<_> = tokio::net::lookup_host(&proxy.address)
        .await
        .map_err(|e| format!("egress proxy {}: {e}", proxy.address))?
        .collect();
    if addresses.is_empty() {
        return Err(format!("egress proxy {} does not resolve", proxy.address));
    }
    if !allow_private && addresses.iter().any(|a| NetworkPolicy::is_reserved(a.ip())) {
        return Err(format!(
            "egress proxy {} resolves into a private or internal range \
             (start the server with --allow-private-egress-proxy if that is intended)",
            proxy.address
        ));
    }
    Ok(Some(proxy))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SandboxNetworkRule {
    transform: Option<SandboxNetworkTransform>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SandboxNetworkTransform {
    #[serde(default)]
    headers: Headers,
}

/// E2B's fields as a policy, or the reason they cannot be one.
fn policy_from(
    allow_internet_access: Option<bool>,
    network: Option<&SandboxNetworkConfig>,
    operator_default: Verdict,
    tenant_reserved: &[Cidr],
) -> Result<NetworkPolicy, String> {
    let empty = SandboxNetworkConfig::default();
    let network = network.unwrap_or(&empty);
    let mut rules = Vec::new();
    for (pattern, list) in &network.rules {
        // "Matching rule sets are not merged": a key's own list is one set,
        // so its transforms are applied in order, later ones overriding.
        let mut headers = Headers::new();
        for rule in list {
            if let Some(transform) = &rule.transform {
                headers.extend(transform.headers.clone());
            }
        }
        rules.push((pattern.clone(), headers));
    }
    NetworkPolicy::from_e2b(
        allow_internet_access.or(network.allow_internet_access),
        &network.allow_out,
        &network.deny_out,
        &rules,
        operator_default,
    )
    .map(|policy| policy.with_tenant_reserved(tenant_reserved))
    .map_err(|e| e.to_string())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct SandboxResponse {
    #[serde(rename = "templateID")]
    template_id: String,
    #[serde(rename = "sandboxID")]
    sandbox_id: String,
    #[serde(rename = "clientID")]
    client_id: String,
    /// A version number, because the SDK parses it as one. See
    /// [`ENVD_VERSION`] for which capabilities that claims and which of
    /// those are real.
    #[serde(rename = "envdVersion")]
    envd_version: String,
    /// Not a real E2B field. Real E2B routes to a per-sandbox envd through
    /// a shared proxy keyed by domain; this names where this specific
    /// sandbox's `process.Process` gRPC listener is bound instead, since
    /// that proxy isn't built here.
    #[serde(rename = "processPort")]
    process_port: u16,
    /// The hostname to send this sandbox's gRPC to, and where to send it.
    ///
    /// Both non-standard, like `processPort`. A real deployment would put the
    /// proxy behind DNS for `*.{domain}` and an SDK would need neither; with
    /// no DNS here, a client has to be told the authority to ask for and the
    /// address to connect to.
    #[serde(rename = "envdHost")]
    envd_host: String,
    #[serde(rename = "proxyPort")]
    proxy_port: u16,
    /// Required on every request to this sandbox's envd, as `X-Access-Token`.
    /// Always issued: E2B's v2 creation route is secure-only, and a sandbox
    /// reachable by anyone who learns its ID is not one worth issuing.
    #[serde(rename = "envdAccessToken")]
    envd_access_token: String,
}

/// An error in the shape E2B's own API returns.
///
/// `{"code": ..., "message": ...}`, which is what the SDK's generated client
/// parses for *every* non-2xx status. A body of any other shape -- including
/// axum's own plain-text 404 -- makes it raise a `JSONDecodeError` from
/// inside its parser rather than reporting the status, which is how a missing
/// route here first showed up: as a stack trace ending in `json.decoder`,
/// naming nothing.
fn api_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (
        status,
        Json(json!({ "code": status.as_u16(), "message": message.to_string() })),
    )
        .into_response()
}

/// What `Sandbox.connect()` sends. `timeout` extends the sandbox's life --
/// "TTL is only extended", in the spec's words, never shortened.
#[derive(Debug, Deserialize)]
struct ConnectSandbox {
    timeout: Option<u64>,
    /// `false` asks to resume from disk alone, dropping memory -- which here
    /// is the filesystem too, so it is refused rather than approximated.
    memory: Option<bool>,
}

/// `POST /sandboxes/{id}/connect` -- attach to a sandbox that already exists,
/// resuming it first if it is paused.
///
/// The SDK calls this before anything else, so without it every
/// `Sandbox.connect()` fails, and the failure surfaced as a JSON parse error
/// rather than a 404 because the 404 body was not JSON.
async fn connect_sandbox(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    body: Option<Json<ConnectSandbox>>,
) -> Response {
    // `Option` means "the SDK sent nothing", not "anything goes": a
    // malformed body is still refused by the extractor.
    let body = body.map(|Json(b)| b);
    if state.process.is_some() && !is_wasm(&state) {
        if body.as_ref().and_then(|b| b.memory) == Some(true) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "memory=true (restoring live processes) requires --backend vm or --backend wasm; \
                 with --backend process, resuming starts fresh processes over the sandbox's kept \
                 files",
            );
        }
    } else if body.as_ref().and_then(|b| b.memory) == Some(false) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "memory=false (resume from disk only) is not available here: a sandbox's \
             filesystem lives in its memory",
        );
    }
    let requested = body.and_then(|b| b.timeout);
    // Paused: resumed, and answered 201 rather than 200, as E2B does.
    // `Ok(None)` means it was running after all, and falls through.
    let paused_here = state.paused.lock().contains_key(&sandbox_id);
    let paused_in_store = !state.sandboxes.lock().contains_key(&sandbox_id)
        && state
            .store
            .as_ref()
            .is_some_and(|store| store.peek(&sandbox_id).is_some());
    if paused_here || paused_in_store {
        match resume_sandbox(
            &state,
            &sandbox_id,
            Some(requested.unwrap_or(300)),
            None,
            (None, None),
        )
        .await
        {
            Ok(Some(descriptor)) => return (StatusCode::CREATED, Json(descriptor)).into_response(),
            Ok(None) => {}
            Err((status, e)) => return api_error(status, e),
        }
    }
    let extend_to = requested.map(|secs| now_ms() + secs.min(MAX_TIMEOUT_SECS) * 1000);
    let lock = transition_lock(&state, &sandbox_id);
    let _held = lock.lock().await;
    let found = {
        let mut sandboxes = state.sandboxes.lock();
        if extend_to.is_some()
            && sandboxes
                .get(&sandbox_id)
                .is_some_and(|live| live.pending_registration.is_some())
        {
            return api_error(
                StatusCode::CONFLICT,
                "reconcile registration before changing timeout",
            );
        }
        sandboxes.get_mut(&sandbox_id).map(|live| {
            let mut changed = None;
            if let Some(end) = extend_to {
                if end > live.record.end_at_ms {
                    live.record.end_at_ms = end;
                    changed = Some(live.record.clone());
                }
            }
            (live.descriptor.clone(), changed)
        })
    };

    match found {
        Some((descriptor, changed)) => {
            if let (Some(record), Some(node)) = (changed, &state.node) {
                if let Err(e) = node.updated(&record).await {
                    tracing::warn!("recording {sandbox_id}'s new end time: {e}");
                }
            }
            (StatusCode::OK, Json(descriptor)).into_response()
        }
        None => api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}")),
    }
}

#[derive(Debug, Deserialize)]
struct TimeoutRequest {
    timeout: u64,
}

/// `POST /sandboxes/{id}/timeout` -- the sandbox now ends `timeout` seconds
/// from this request, whether that is sooner or later than before.
async fn set_timeout(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    Json(req): Json<TimeoutRequest>,
) -> Response {
    let lock = transition_lock(&state, &sandbox_id);
    let _held = lock.lock().await;
    let record = {
        let mut sandboxes = state.sandboxes.lock();
        if sandboxes
            .get(&sandbox_id)
            .is_some_and(|live| live.pending_registration.is_some())
        {
            return api_error(
                StatusCode::CONFLICT,
                "reconcile registration before changing timeout",
            );
        }
        sandboxes.get_mut(&sandbox_id).map(|live| {
            live.record.end_at_ms = now_ms() + req.timeout.min(MAX_TIMEOUT_SECS) * 1000;
            live.record.clone()
        })
    };
    let Some(record) = record else {
        return api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}"));
    };
    if let Some(node) = &state.node {
        if let Err(e) = node.updated(&record).await {
            tracing::warn!("recording {sandbox_id}'s new end time: {e}");
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Debug, Deserialize)]
struct RefreshRequest {
    duration: Option<i64>,
}

/// What a refresh gives when it names no duration: E2B's default, 300 s.
const DEFAULT_REFRESH_SECS: i64 = 300;
/// The longest a refresh may ask for, in seconds: E2B's bound, which is
/// tighter than the 24-hour cap on a sandbox's lifetime.
const MAX_REFRESH_SECS: i64 = 3600;

/// The duration a refresh body asks for. An empty body, or one without a
/// `duration`, asks for the default; anything else must be an integer from
/// 0 to 3600 seconds.
fn refresh_duration(body: &[u8]) -> Result<u64, &'static str> {
    let request = if body.iter().all(u8::is_ascii_whitespace) {
        RefreshRequest { duration: None }
    } else {
        serde_json::from_slice::<RefreshRequest>(body)
            .map_err(|_| "the body must be JSON of the form {\"duration\": seconds}")?
    };
    match request.duration.unwrap_or(DEFAULT_REFRESH_SECS) {
        secs @ 0..=MAX_REFRESH_SECS => Ok(secs as u64),
        _ => Err("duration must be from 0 to 3600 seconds"),
    }
}

/// The end a refresh gives a sandbox: `duration` seconds from `now_ms`, or
/// the end it already has if that is later. A refresh extends a sandbox and
/// never shortens it, and the 24-hour cap `/timeout` applies holds here too.
fn refreshed_end_ms(current_end_ms: u64, now_ms: u64, duration_secs: u64) -> u64 {
    current_end_ms.max(now_ms + duration_secs.min(MAX_TIMEOUT_SECS) * 1000)
}

/// `POST /sandboxes/{id}/refreshes` -- E2B's keep-alive. The sandbox's end
/// is moved out to `duration` seconds from now, if that is later than the
/// end it has; it is never brought in.
async fn refresh_sandbox(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let duration = match refresh_duration(&body) {
        Ok(duration) => duration,
        Err(message) => return api_error(StatusCode::BAD_REQUEST, message),
    };
    let lock = transition_lock(&state, &sandbox_id);
    let _held = lock.lock().await;
    let record = {
        let mut sandboxes = state.sandboxes.lock();
        if sandboxes
            .get(&sandbox_id)
            .is_some_and(|live| live.pending_registration.is_some())
        {
            return api_error(
                StatusCode::CONFLICT,
                "reconcile registration before refreshing",
            );
        }
        sandboxes.get_mut(&sandbox_id).map(|live| {
            live.record.end_at_ms = refreshed_end_ms(live.record.end_at_ms, now_ms(), duration);
            live.record.clone()
        })
    };
    let Some(record) = record else {
        return api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}"));
    };
    if let Some(node) = &state.node {
        if let Err(e) = node.updated(&record).await {
            tracing::warn!("recording {sandbox_id}'s new end time: {e}");
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    metadata: Option<String>,
    state: Option<String>,
}

/// `GET /sandboxes` and `GET /v2/sandboxes`, for this node alone: running
/// and paused, filtered by `state` and `metadata`.
async fn list_sandboxes(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListQuery>,
) -> Response {
    let wanted = query
        .metadata
        .as_deref()
        .map(parse_metadata_query)
        .unwrap_or_default();
    let wants = |record: &SandboxRecord| {
        query
            .state
            .as_deref()
            .is_none_or(|s| s.split(',').any(|s| s == record.state()))
            && metadata_matches(record, &wanted)
    };
    let mut records: Vec<SandboxRecord> = state
        .sandboxes
        .lock()
        .values()
        .map(|live| live.record.clone())
        .chain(state.paused.lock().values().map(|p| p.record.clone()))
        .filter(|r| wants(r))
        .collect();
    records.sort_by(|a, b| (a.started_at_ms, &a.sandbox_id).cmp(&(b.started_at_ms, &b.sandbox_id)));
    Json(
        records
            .iter()
            .map(SandboxRecord::listed)
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// `GET /sandboxes/{id}` -- E2B's `SandboxDetail`.
async fn sandbox_detail(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
) -> Response {
    let running = state
        .sandboxes
        .lock()
        .get(&sandbox_id)
        .map(|live| live.record.clone());
    let record = running.or_else(|| {
        state
            .paused
            .lock()
            .get(&sandbox_id)
            .map(|p| p.record.clone())
    });
    match record {
        Some(record) => Json(record.detail()).into_response(),
        None => api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}")),
    }
}

/// Refuse any API call without the cluster token, when one is configured.
async fn require_cluster_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(token) = &state.opts.cluster_token {
        use subtle::ConstantTimeEq;
        let sent = request
            .headers()
            .get(CLUSTER_TOKEN_HEADER)
            .map(axum::http::HeaderValue::as_bytes)
            .unwrap_or_default();
        if !bool::from(sent.ct_eq(token.as_bytes())) {
            return api_error(
                StatusCode::UNAUTHORIZED,
                "this node answers its cluster's control plane only",
            );
        }
    }
    next.run(request).await
}

#[derive(Debug, Deserialize)]
struct ExecRequest {
    /// A shell line, run as `/bin/sh -c`. Exactly one of `cmd` and `argv`.
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    /// A program and its arguments, run directly with no shell anywhere:
    /// `argv[0]` is an absolute path. Exactly one of `cmd` and `argv`.
    #[serde(default)]
    argv: Option<Vec<String>>,
    timeout_secs: Option<u64>,
    /// Run it as this user, by name or number; root if absent.
    #[serde(default)]
    user: Option<String>,
}

#[derive(Debug, Serialize)]
struct ExecResponse {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

/// Most elements an exec `argv` may have.
const EXEC_ARGV_MAX_ELEMENTS: usize = 64;
/// Longest single element of an exec `argv`, in bytes.
const EXEC_ARGV_MAX_ELEMENT_BYTES: usize = 8192;

/// What to run for an exec request: the program, its arguments, and the line
/// recorded in the command history.
///
/// `cmd` keeps its old meaning exactly: `/bin/sh -c cmd args...`. `argv` is
/// run directly. Both or neither is refused, and so is `args` beside `argv`
/// (it would be a second place for arguments to hide).
fn exec_program(
    cmd: Option<String>,
    args: Vec<String>,
    argv: Option<Vec<String>>,
) -> Result<(String, Vec<String>, String), String> {
    match (cmd, argv) {
        (Some(_), Some(_)) => Err("give either \"cmd\" or \"argv\", not both".to_string()),
        (None, None) => {
            Err("give \"cmd\" (a shell line) or \"argv\" (a program and its arguments)".to_string())
        }
        (Some(cmd), None) => {
            let history = std::iter::once(cmd.as_str())
                .chain(args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            let args = ["-c".to_string(), cmd].into_iter().chain(args).collect();
            Ok(("/bin/sh".to_string(), args, history))
        }
        (None, Some(argv)) => {
            if !args.is_empty() {
                return Err(
                    "\"args\" goes with \"cmd\"; with \"argv\" put every argument in it"
                        .to_string(),
                );
            }
            if argv.is_empty() {
                return Err("\"argv\" must not be empty".to_string());
            }
            if argv.len() > EXEC_ARGV_MAX_ELEMENTS {
                return Err(format!(
                    "\"argv\" has {} elements; at most {EXEC_ARGV_MAX_ELEMENTS}",
                    argv.len()
                ));
            }
            if let Some(i) = argv
                .iter()
                .position(|a| a.len() > EXEC_ARGV_MAX_ELEMENT_BYTES)
            {
                return Err(format!(
                    "\"argv\"[{i}] is longer than {EXEC_ARGV_MAX_ELEMENT_BYTES} bytes"
                ));
            }
            if let Some(i) = argv.iter().position(|a| a.contains('\0')) {
                return Err(format!("\"argv\"[{i}] contains a NUL byte"));
            }
            if !argv[0].starts_with('/') {
                return Err("\"argv\"[0] must be an absolute path".to_string());
            }
            let history = argv.join(" ");
            let mut it = argv.into_iter();
            let program = it.next().unwrap_or_default();
            Ok((program, it.collect(), history))
        }
    }
}

/// `POST /sandboxes`: E2B's v1 route, whose default lifetime is 15 seconds.
async fn create_v1(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<NewSandbox>,
) -> Response {
    counted_create(state, req, 15, headers).await
}

/// `POST /v2/sandboxes`: what current SDKs call, default lifetime 300 s.
async fn create_v2(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<NewSandbox>,
) -> Response {
    counted_create(state, req, 300, headers).await
}

async fn counted_create(
    state: Arc<AppState>,
    req: NewSandbox,
    default_timeout: u64,
    headers: HeaderMap,
) -> Response {
    let started = std::time::Instant::now();
    let response = create_sandbox(Arc::clone(&state), req, default_timeout, headers).await;
    let m = &state.metrics;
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

/// `GET /metrics`: Prometheus text format. Outside the cluster token, as a
/// scraper holds none; counts are all it says.
async fn node_metrics(State(state): State<Arc<AppState>>) -> Response {
    (
        [("content-type", ih2_cluster::metrics::CONTENT_TYPE)],
        node_exposition(&state).finish(),
    )
        .into_response()
}

/// This node's metrics: what `/metrics` serves and what is pushed over OTLP.
fn node_exposition(state: &AppState) -> Exposition {
    let m = &state.metrics;
    let mut e = Exposition::new();
    e.gauge(
        "ih2_node_sandboxes_running",
        "Sandboxes running on this node.",
        f64::from(state.running()),
    );
    e.gauge(
        "ih2_node_sandboxes_paused",
        "Sandboxes suspended to this node's disk.",
        state.paused.lock().len() as f64,
    );
    e.gauge("ih2_node_sandboxes_booting", "Creations in flight.", {
        let held = state.opts.capacity as usize - state.slots.available_permits();
        held.saturating_sub(state.running() as usize) as f64
    });
    e.gauge(
        "ih2_node_capacity",
        "Sandboxes this node will run at once.",
        f64::from(state.opts.capacity),
    );
    if let Some((budget, permits)) = &state.core_slots {
        e.gauge(
            "ih2_node_cpu_budget_cores",
            "CPU cores available to this node.",
            f64::from(*budget),
        );
        e.gauge(
            "ih2_node_cpu_reserved_cores",
            "CPU cores reserved by guests and in-flight starts.",
            (*budget as usize).saturating_sub(permits.available_permits()) as f64,
        );
    }
    e.gauge(
        "ih2_node_template",
        "Templates sandboxes are restored from; 0 if they are booted.",
        state.templates.read().len() as f64,
    );
    e.counters(
        "ih2_node_creates_total",
        "Creations on this node, by outcome.",
        "result",
        &[
            ("ok", m.creates_ok.get()),
            ("full", m.creates_full.get()),
            ("rejected", m.creates_rejected.get()),
            ("error", m.creates_error.get()),
        ],
    );
    e.histogram(
        "ih2_node_create_seconds",
        "Time from request to a sandbox whose agent answers.",
        &m.create_latency,
    );
    e.counters(
        "ih2_node_sandbox_ends_total",
        "Sandboxes that ended, by why.",
        "reason",
        &[
            ("deleted", m.ended_deleted.get()),
            ("expired", m.ended_expired.get()),
        ],
    );
    e.counters(
        "ih2_node_transitions_total",
        "Pauses, resumes (and those a request triggered), evictions to make room, forks, and reboots.",
        "kind",
        &[
            ("pause", m.pauses.get()),
            ("resume", m.resumes.get()),
            ("auto_resume", m.auto_resumes.get()),
            ("evict", m.evictions.get()),
            ("fork_ok", m.forks_ok.get()),
            ("fork_failed", m.forks_failed.get()),
            ("reboot", m.reboots.get()),
        ],
    );
    e.histogram(
        "ih2_node_pause_seconds",
        "Time to suspend a running sandbox to disk.",
        &m.pause_latency,
    );
    e.histogram(
        "ih2_node_resume_seconds",
        "Time from a resume request to a sandbox whose agent answers.",
        &m.resume_latency,
    );
    e.histogram(
        "ih2_node_checkpoint_seconds",
        "Time a fork's source is paused to be checkpointed.",
        &m.checkpoint_latency,
    );
    if state.opts.otlp.is_some() {
        e.counters(
            "ih2_node_otlp_pushes_total",
            "Pushes of these metrics over OTLP, by how each went.",
            "result",
            &[("ok", m.otlp.sent.get()), ("failed", m.otlp.failed.get())],
        );
    }
    e
}

/// A slot against capacity, made or waited for.
///
/// Queued in order behind any request already waiting for one. With
/// `--evict-idle-after`, a full node makes room by pausing the sandbox idle
/// longest among those that resume themselves on traffic -- nothing is lost,
/// since the next request to it brings it back. With `park`, a request that
/// still finds no room waits up to that long rather than being refused: what
/// a request to a paused sandbox wants, since failing it would mean the
/// caller retries anyway.
async fn reserve(state: &Arc<AppState>, park: Option<Duration>, cpus: u32) -> Result<Slot, String> {
    if let Some((budget, _)) = &state.core_slots {
        if cpus > *budget {
            return Err(format!(
                "this node has a {budget}-core budget and the guest needs {cpus} cores"
            ));
        }
    }
    let deadline = park.map(|p| tokio::time::Instant::now() + p);
    // In the queue from here on, so a slot freed at any point below goes to
    // whoever asked first.
    let mut acquire = Box::pin(async {
        let cores = match &state.core_slots {
            Some((_, cores)) => Some(Arc::clone(cores).acquire_many_owned(cpus).await?),
            None => None,
        };
        Ok::<_, tokio::sync::AcquireError>(Slot {
            _guest: Arc::clone(&state.slots).acquire_owned().await?,
            _cores: cores,
        })
    });
    loop {
        let now = tokio::time::Instant::now();
        // Without a deadline, one look. With one, until it -- or, with
        // eviction on, briefly: a request ending makes a sandbox evictable
        // without freeing a slot, and nothing announces that.
        let wait = match deadline {
            None => Duration::ZERO,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(now);
                match state.opts.evict_idle_after {
                    Some(_) => left.min(Duration::from_millis(25)),
                    None => left,
                }
            }
        };
        if let Ok(permit) = tokio::time::timeout(wait, &mut acquire).await {
            tracing::debug!("slot granted after {:?}", now.elapsed());
            return permit.map_err(|_| "this node is shutting down".to_string());
        }
        if let Some(victim) = idle_victim(state) {
            tracing::info!("node full: pausing {victim}, idle longest, to make room");
            if pause_sandbox(state, &victim, true).await.is_ok() {
                state.metrics.evictions.inc();
                continue;
            }
        }
        if deadline.is_none_or(|deadline| tokio::time::Instant::now() >= deadline) {
            let held =
                (state.opts.capacity as usize).saturating_sub(state.slots.available_permits());
            let running = state.running() as usize;
            return Err(format!(
                "this node is full: {running} running and {} starting, of {}",
                held.saturating_sub(running),
                state.opts.capacity
            ));
        }
    }
}

async fn drain_on_shutdown(state: &AppState) {
    shutdown_signal().await;
    state.slots.close();
    if let Some((_, cores)) = &state.core_slots {
        cores.close();
    }
    if let Some(node) = &state.node {
        match tokio::time::timeout(Duration::from_secs(5), node.drain(state.running())).await {
            Ok(Ok(())) => tracing::info!("withdrew node placement capacity"),
            Ok(Err(error)) => tracing::warn!(%error, "could not withdraw node placement capacity"),
            Err(_) => tracing::warn!("timed out withdrawing node placement capacity"),
        }
    }
}

/// How long a create waits for room on a full node. Not at all, normally: a
/// control plane reads 503 as "try another node", which is faster than any
/// wait. With eviction on, a full node is expected to make room, so a create
/// is parked for up to the ready timeout rather than refused because every
/// running sandbox happened to be mid-request.
fn create_park(state: &AppState) -> Option<Duration> {
    state
        .opts
        .evict_idle_after
        .map(|_| state.opts.ready_timeout)
}

/// The running sandbox idle longest that may be paused to make room: one
/// that resumes itself on traffic, idle at least `--evict-idle-after`.
fn idle_victim(state: &AppState) -> Option<String> {
    let idle_after = state.opts.evict_idle_after?;
    let cutoff = now_ms().saturating_sub(u64::try_from(idle_after.as_millis()).unwrap_or(u64::MAX));
    state
        .sandboxes
        .lock()
        .iter()
        .filter(|(_, live)| {
            live.pending_registration.is_none()
                && live.lifecycle.auto_resume
                && !live.activity.busy()
                && live.activity.last_active_ms() <= cutoff
        })
        .min_by_key(|(_, live)| live.activity.last_active_ms())
        .map(|(id, _)| id.clone())
}

/// A sandbox's VM up and wired: what create, resume and fork all end with.
struct Running {
    vm: Arc<AgentVM>,
    startup_cleanup: StartupVmCleanup,
    network: Option<LiveNetwork>,
    process_shutdown: tokio::sync::oneshot::Sender<()>,
    process_addr: std::net::SocketAddr,
}

/// Own an unregistered guest until the local registry takes responsibility.
/// Cancellation drops this guard, including while waiting for the transition lock.
struct StartupVmCleanup {
    vm: Option<Arc<AgentVM>>,
    network_abort: Option<tokio::task::AbortHandle>,
}

impl StartupVmCleanup {
    fn new(vm: Arc<AgentVM>) -> Self {
        Self {
            vm: Some(vm),
            network_abort: None,
        }
    }
    fn disarm(&mut self) {
        self.vm = None;
        self.network_abort = None;
    }
    async fn stop(&mut self) {
        if let Some(bridge) = self.network_abort.take() {
            bridge.abort();
        }
        if let Some(vm) = &self.vm {
            if vm.stop().await.is_ok() {
                self.disarm();
            }
        }
    }
}

impl Drop for StartupVmCleanup {
    fn drop(&mut self) {
        if let Some(bridge) = self.network_abort.take() {
            bridge.abort();
        }
        let Some(vm) = self.vm.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Err(error) = vm.stop().await {
                        tracing::warn!(%error, "stopping canceled unregistered guest failed");
                    }
                });
            }
            Err(error) => {
                tracing::warn!(%error, "unregistered guest cleanup requires a live runtime");
            }
        }
    }
}

/// One cold-boot permit. Failures and cancellation release it through Drop.
struct ColdBootAdmission {
    _permit: tokio::sync::OwnedSemaphorePermit,
    sandbox_id: String,
}

impl Drop for ColdBootAdmission {
    fn drop(&mut self) {
        tracing::debug!(target: "ih2_sandboxd::cold_admission", vm = %self.sandbox_id,
            "cold boot admission released");
    }
}

/// Bring up a sandbox's VM: from `snapshot` when given, else from the
/// template, else by booting; then its network and its envd listener.
// Each is a distinct part of what a sandbox is brought up with, and every
// caller names each one.
#[allow(clippy::too_many_arguments)]
async fn bring_up(
    state: &Arc<AppState>,
    sandbox_id: &str,
    template_id: &str,
    snapshot: Option<&std::path::Path>,
    network: Option<NetworkSpec>,
    mounts: &[ih2_cluster::model::VolumeMount],
    team: Option<&ih2_cluster::ownership::TeamId>,
    disk: Option<&disks::Claim>,
    env: &BTreeMap<String, String>,
    files: &[ih2_cluster::environments::GuestFile],
    access_token: &str,
    size: Option<Sizes>,
) -> Result<Running, (StatusCode, String)> {
    let internal = |e: String| (StatusCode::INTERNAL_SERVER_ERROR, e);
    // The size this guest has: what a create asked for, or what a sandbox
    // already is; its template's unless either says otherwise. A template's
    // snapshot is of a guest the template's size, and cannot be restored as
    // another; so a create of another size boots.
    let template_size = sizes_of(state, template_id);
    let sizes = size.unwrap_or(template_size);
    let resized_create = snapshot.is_none() && sizes != template_size;
    // From a snapshot, every sandbox is the template's guest, restored, with
    // the same CID and MAC it was snapshotted with -- which is fine, because
    // each has its own vsock device and its own gateway, and nothing outside
    // this VM ever sees either.
    let template = state.templates.read().get(template_id).cloned();
    // A create, as against a resume or a fork, which name the snapshot they
    // restore.
    let plain_create = snapshot.is_none();
    // A create with a disk is a cold boot: the template's guest booted
    // without one, and virtio-mmio has no hot-plug to give it one now. A
    // resume of a sandbox with a disk restores its own snapshot, which was
    // taken with the disk attached.
    //
    // With `--disk-slot` a create with a disk is not a cold boot either: the
    // template's guest booted with a placeholder disk, so it is restored like
    // any other and the placeholder swapped for the real disk.
    let swap = plain_create && disk.is_some() && state.opts.disk_slot;
    // Of another size, restored from the template built at that size when
    // there is one, and otherwise booted while one is built (see sized.rs).
    let sized = if resized_create && disk.is_none() && (state.process.is_none() || is_wasm(state)) {
        let sized = sized::get(state, template_id, sizes);
        if sized.is_none() {
            sized::want(state, template_id, sizes);
        }
        sized
    } else {
        None
    };
    let template = sized.clone().or(template);
    let snapshot = if disk.is_some() && plain_create && !swap {
        None
    } else if disk.is_some() && !plain_create {
        snapshot
    } else if resized_create {
        sized.as_ref().map(|t| t.snapshot.as_path())
    } else {
        snapshot.or(template.as_ref().map(|t| t.snapshot.as_path()))
    };
    // A guest that cold-booted has a context ID and a MAC of its own, and is
    // given them back when it is resumed; one restored from a template has
    // the template's.
    let own = |cid: u64| {
        let [_, b, c, d] = u32::try_from(cid - GUEST_CID_BASE)
            .unwrap_or(u32::MAX)
            .to_be_bytes();
        (cid, [0x52, 0x54, 0x00, b, c, d])
    };
    let (cid, mac) = match (snapshot, disk.and_then(|d| d.guest_cid)) {
        (Some(_), Some(cid)) => own(cid),
        (Some(_), None) => (TEMPLATE_CID, TEMPLATE_MAC),
        (None, _) => {
            let mut next = state.next_cid.lock();
            let cid = *next;
            *next += 1;
            own(GUEST_CID_BASE + cid)
        }
    };
    if snapshot.is_none() && disk.is_some() {
        disks::remember_guest(state, sandbox_id, cid);
    }

    let t0 = std::time::Instant::now();
    if let Some(proc_cfg) = &state.process {
        let image_dir = state
            .initrds
            .read()
            .get(template_id)
            .cloned()
            .ok_or_else(|| {
                (
                    StatusCode::NOT_FOUND,
                    format!("template {template_id:?} not found"),
                )
            })?;
        // A plain create of the base template on `--backend wasm` takes a
        // pre-restored, already-reseeded spare from `--warm-pool` when ready.
        let wasm_spare = if is_wasm(state)
            && plain_create
            && !resized_create
            && disk.is_none()
            && snapshot.is_some()
        {
            pool::take(state, template_id, network.is_some()).await
        } else {
            None
        };
        let (vm, mut startup_cleanup, network) = if let Some(spare) = wasm_spare {
            let vm = spare.vm;
            let mut startup_cleanup = spare.cleanup;
            let network = match (network, spare.wasm_net) {
                (Some(spec), Some(spare_net)) => {
                    let net = match attach_wasm_spare_network(
                        state,
                        spare_net,
                        sandbox_id,
                        &vm,
                        spec,
                        team,
                        vm.wasm_waker(),
                    ) {
                        Ok(net) => net,
                        Err(e) => {
                            startup_cleanup.stop().await;
                            return Err(internal(e));
                        }
                    };
                    startup_cleanup.network_abort = Some(net.bridge.abort_handle());
                    // `template.iusnap` already has `eth0` configured from its
                    // DHCP lease at template build time; only run guest setup
                    // if this sandbox's gateway requires an intercepting CA.
                    if let Some(ca) = net.gateway.ca_pem() {
                        if let Err(e) = configure_wasm_guest_network(&vm, Some(&ca)).await {
                            startup_cleanup.stop().await;
                            return Err(internal(e));
                        }
                    }
                    Some(net)
                }
                (Some(_), None) => {
                    startup_cleanup.stop().await;
                    return Err(internal(
                        "wasm spare was missing its pre-accepted network socket".to_string(),
                    ));
                }
                (None, _) => None,
            };
            (vm, startup_cleanup, network)
        } else {
            // Each wasm launch gets its own short run directory so an in-place
            // checkpoint restore or temporary reader never collides with a
            // running machine's `vsock.sock`, `control.sock`, or `net.sock`.
            let wasm_run_dir = is_wasm(state).then(|| process_backend::next_wasm_run_dir(proc_cfg));
            // A wasm machine's network: its gateway listens before the machine
            // starts, so the guest's DHCP at boot is answered.
            let wasm_network = match network {
                Some(spec) => {
                    let run_dir = wasm_run_dir
                        .as_deref()
                        .ok_or_else(|| internal("network requires --backend wasm".to_string()))?;
                    Some(
                        start_wasm_network(state, run_dir, sandbox_id, spec, true, team)
                            .map_err(internal)?,
                    )
                }
                None => None,
            };
            let wasm_initrd_extra = is_wasm(state)
                .then(|| state.wasm_initrds.read().get(template_id).cloned())
                .flatten();
            let started = process_backend::start_sandbox(
                proc_cfg,
                sandbox_id,
                std::path::Path::new(&image_dir),
                sizes.cpus,
                sizes.memory_mb,
                state.opts.ready_timeout,
                wasm_network
                    .as_ref()
                    .map(|(socket, _, _, _)| socket.as_path()),
                snapshot.filter(|_| is_wasm(state)),
                disk.filter(|_| is_wasm(state)).map(|d| d.image.as_path()),
                wasm_run_dir.as_deref(),
                wasm_initrd_extra.as_deref(),
            )
            .await;
            let vm = match started {
                Ok(vm) => vm,
                Err(e) => {
                    if let Some((_, network, _, _)) = &wasm_network {
                        network.bridge.abort();
                    }
                    if let Some(dir) = &wasm_run_dir {
                        let _ = std::fs::remove_dir(dir);
                    }
                    return Err((StatusCode::SERVICE_UNAVAILABLE, e));
                }
            };
            let vm = Arc::new(vm);
            let mut startup_cleanup = StartupVmCleanup::new(Arc::clone(&vm));
            let (network, wake_slot, vm_slot) = match wasm_network {
                Some((_, network, wake_slot, vm_slot)) => (Some(network), Some(wake_slot), vm_slot),
                None => (None, None, None),
            };
            if let Some(slot) = vm_slot {
                let _ = slot.set(Arc::downgrade(&vm));
            }
            if let (Some(slot), Some(waker)) = (wake_slot, vm.wasm_waker()) {
                let _ = slot.set(waker);
            }
            startup_cleanup.network_abort = network
                .as_ref()
                .map(|network| network.bridge.abort_handle());
            // A restored wasm machine has its image's clock and RNG, as a
            // restored VM has its snapshot's: both reset here, and a machine
            // that would share random state with its source or its siblings is
            // not handed out.
            if snapshot.is_some() && is_wasm(state) {
                if let Err(e) = vm.after_restore(state.opts.ready_timeout).await {
                    startup_cleanup.stop().await;
                    return Err(internal(format!(
                        "resetting the restored wasm machine: {e}"
                    )));
                }
            }
            if let Some(network) = &network {
                if let Err(e) =
                    configure_wasm_guest_network(&vm, network.gateway.ca_pem().as_deref()).await
                {
                    startup_cleanup.stop().await;
                    return Err(internal(e));
                }
            }
            (vm, startup_cleanup, network)
        };
        // Its volumes, mounted before anyone can run a command that expects
        // them. After a restore, a mount the snapshot held is detached and
        // mounted anew over a fresh vsock 9P server.
        if !mounts.is_empty() && is_wasm(state) {
            if let Err(e) = volumes::mount(state, team, &vm, mounts).await {
                startup_cleanup.stop().await;
                return Err(internal(e));
            }
        }
        // A wasm machine's disk is its `/dev/wda`, mounted in a machine that
        // just booted. One restored from an image still has it mounted: that
        // is in its memory.
        if let Some(disk) = disk.filter(|_| snapshot.is_none() && is_wasm(state)) {
            if let Err(e) = disks::mount_device(&vm, "/dev/wda", &disk.path).await {
                startup_cleanup.stop().await;
                return Err(internal(e));
            }
        }
        let answered = t0.elapsed();
        if let Err(e) = env_vars::apply(&vm, env).await {
            startup_cleanup.stop().await;
            return Err(internal(e));
        }
        if let Err(e) = env_vars::write_files(&vm, files).await {
            startup_cleanup.stop().await;
            return Err(internal(e));
        }
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(e) => {
                startup_cleanup.stop().await;
                return Err(internal(format!(
                    "binding the sandbox's envd listener: {e}"
                )));
            }
        };
        let process_addr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(e) => {
                startup_cleanup.stop().await;
                return Err(internal(e.to_string()));
            }
        };
        let (process_shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let listener_token = Some(access_token.to_string());
        let process_vm = Arc::clone(&vm);
        let process_sandbox_id = sandbox_id.to_string();
        let observer = Arc::new(history::Observer {
            sandbox_id: sandbox_id.to_string(),
        });
        tokio::spawn(async move {
            let served = ih2_api::connect::serve_on(
                listener,
                ih2_api::envd_process::EnvdProcess::new(Arc::clone(&process_vm))
                    .with_observer(observer),
                ih2_api::envd_filesystem::EnvdFilesystem::new(process_vm),
                listener_token,
                shutdown_rx,
            )
            .await;
            if let Err(e) = served {
                tracing::warn!("envd listener for {process_sandbox_id} stopped: {e}");
            }
        });
        let total = t0.elapsed();
        tracing::info!(
            "sandbox {sandbox_id} ready in {total:?} (process backend, agent {answered:?}, \
             envd {process_addr})"
        );
        return Ok(Running {
            vm,
            startup_cleanup,
            process_shutdown,
            process_addr,
            network,
        });
    }
    let cold_boot_permit = if snapshot.is_none() {
        match &state.cold_boot_slots {
            Some(slots) => {
                let permit = Arc::clone(slots).acquire_owned().await.map_err(|_| {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "cold boot admission unavailable".to_string(),
                    )
                })?;
                tracing::debug!(target: "ih2_sandboxd::cold_admission", vm = sandbox_id,
                    queue_ms = t0.elapsed().as_secs_f64() * 1000.0, "cold boot admitted");
                Some(ColdBootAdmission {
                    _permit: permit,
                    sandbox_id: sandbox_id.to_owned(),
                })
            }
            None => None,
        }
    } else {
        None
    };
    let initrd = state
        .initrds
        .read()
        .get(template_id)
        .cloned()
        .unwrap_or_else(|| state.opts.initrd.clone());
    // A restore is of a guest the size it was snapshotted at, and must be
    // given those vCPUs and that memory: the template's, or the sandbox's
    // own when it was made another size.
    let sized;
    let opts = if sizes == Sizes::of(&state.opts) {
        &state.opts
    } else {
        sized = sizes.applied(&state.opts);
        &sized
    };
    // A plain create of the base template takes a guest restored before it
    // was asked for, when one is ready (see pool.rs). Everything from here to
    // the agent answering is what such a guest has already done.
    let spare = if plain_create && !resized_create && (disk.is_none() || swap) && snapshot.is_some()
    {
        pool::take(state, template_id, network.is_some()).await
    } else {
        None
    };
    let (vm, nic, mut startup_cleanup, built, launched_at, answered) = if let Some(spare) = spare {
        let taken = t0.elapsed();
        (spare.vm, spare.nic, spare.cleanup, taken, taken, taken)
    } else {
        let (vm, nic) = new_vm(
            opts,
            Some(&initrd),
            sandbox_id,
            cid,
            network.is_some().then_some(mac),
            // Swapped in once the guest is up, when it is restored with a
            // placeholder in the slot.
            disk.filter(|_| !swap)
                .map(|d| (d.image.as_path(), d.serial.as_str())),
        )
        .await
        .map_err(internal)?;
        let vm = Arc::new(vm);
        let mut startup_cleanup = StartupVmCleanup::new(Arc::clone(&vm));
        let built = t0.elapsed();
        let launched = match snapshot {
            Some(snapshot) => {
                let working_set = template
                    .as_ref()
                    .map_or(&[][..], |t| t.working_set.as_slice());
                vm.launch_from_snapshot_prefaulted(snapshot, working_set)
                    .await
            }
            None => vm.launch().await,
        };
        if let Err(e) = launched {
            startup_cleanup.stop().await;
            return Err(internal(format!("launching: {e}")));
        }
        let launched_at = t0.elapsed();
        // A caller creating a sandbox waits for one it can actually use --
        // returning before the guest agent answers would hand back a
        // sandboxID that fails the first real request against it.
        //
        // A restored guest has its snapshot's clock and RNG, which the agent
        // resets in one round trip -- and that round trip is also the proof it
        // answers, so a restore makes one call, not a ping and then another.
        // Half of what a create waited on was that second trip. Refused rather
        // than served if the reseed fails: a sandbox sharing random state with
        // its siblings -- or with the fork it came from -- is not one to hand out.
        let ready = match snapshot {
            Some(_) => vm.after_restore(state.opts.ready_timeout).await,
            None => vm.ping_guest(state.opts.ready_timeout).await.map(|_| ()),
        };
        if let Err(e) = ready {
            let tail = guest_report(&vm).await;
            tracing::warn!("{sandbox_id}: guest never became ready: {e}; {tail}");
            startup_cleanup.stop().await;
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                format!("guest never became ready: {e}; {tail}"),
            ));
        }
        drop(cold_boot_permit);
        let answered = t0.elapsed();
        (vm, nic, startup_cleanup, built, launched_at, answered)
    };

    let network = match (network, nic) {
        (Some(spec), Some(device)) => {
            match start_network(
                state,
                sandbox_id,
                &vm,
                device,
                spec,
                snapshot.is_none(),
                true,
                team,
            )
            .await
            {
                Ok(network) => Some(network),
                Err(e) => {
                    startup_cleanup.stop().await;
                    return Err(internal(e));
                }
            }
        }
        _ => None,
    };

    startup_cleanup.network_abort = network
        .as_ref()
        .map(|network| network.bridge.abort_handle());

    // Its volumes, mounted before anyone can run a command that expects
    // them. After a restore, a mount the snapshot held is detached and
    // mounted anew: its host end was the node that took the snapshot.
    if !mounts.is_empty() {
        if let Err(e) = volumes::mount(state, team, &vm, mounts).await {
            if let Some(network) = network {
                network.bridge.abort();
            }
            startup_cleanup.stop().await;
            return Err(internal(e));
        }
    }

    // Mounted in a guest that just booted. A resumed guest still has it
    // mounted: that is in the memory it was restored with.
    if let Some(disk) = disk.filter(|_| snapshot.is_none() || swap) {
        let mounted = if swap {
            match vm.vm().swap_block(&disk.image, &disk.serial).await {
                Ok(bytes) => disks::mount_swapped(&vm, &disk.path, bytes).await,
                Err(e) => Err(format!("putting the disk in its slot: {e}")),
            }
        } else {
            disks::mount(&vm, &disk.path).await
        };
        if let Err(e) = mounted {
            if let Some(network) = network {
                network.bridge.abort();
            }
            startup_cleanup.stop().await;
            return Err(internal(e));
        }
    }

    // Its envVars, in the guest before anyone can start a command. Only a
    // create passes any: a resume, a fork and a build restore a guest that
    // already holds its own.
    if let Err(e) = env_vars::apply(&vm, env).await {
        if let Some(network) = network {
            network.bridge.abort();
        }
        startup_cleanup.stop().await;
        return Err(internal(e));
    }
    // And its environment's files, as the variables are: before anyone can
    // start a command, and only for a create or a reboot.
    if let Err(e) = env_vars::write_files(&vm, files).await {
        if let Some(network) = network {
            network.bridge.abort();
        }
        startup_cleanup.stop().await;
        return Err(internal(e));
    }

    // Give this sandbox its own process.Process listener -- envd's real
    // shape, one daemon per sandbox, not one shared server multiplexing
    // by sandbox ID (see ih2_api::envd_process's doc comment).
    //
    // On loopback, on a port the kernel picks. Loopback because the proxy is
    // the way in from anywhere else; kernel-picked because a counter handing
    // out ports overflowed u16 after 56,000 sandboxes and reused ports still
    // bound by the ones before.
    let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => listener,
        Err(e) => {
            startup_cleanup.stop().await;
            return Err(internal(format!(
                "binding the sandbox's envd listener: {e}"
            )));
        }
    };
    let process_addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(e) => {
            startup_cleanup.stop().await;
            return Err(internal(e.to_string()));
        }
    };
    let (process_shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    let listener_token = Some(access_token.to_string());
    let process_vm = Arc::clone(&vm);
    let process_sandbox_id = sandbox_id.to_string();
    // Each process it starts is kept in the sandbox's history.
    let observer = Arc::new(history::Observer {
        sandbox_id: sandbox_id.to_string(),
    });
    tokio::spawn(async move {
        let served = ih2_api::connect::serve_on(
            listener,
            ih2_api::envd_process::EnvdProcess::new(Arc::clone(&process_vm))
                .with_observer(observer),
            ih2_api::envd_filesystem::EnvdFilesystem::new(process_vm),
            listener_token,
            shutdown_rx,
        )
        .await;
        if let Err(e) = served {
            tracing::warn!("envd listener for {process_sandbox_id} stopped: {e}");
        }
    });

    tracing::debug!(
        "{sandbox_id} up in {:?}: build {built:?}, launch {:?}, agent answering {:?}, network and envd {:?}",
        t0.elapsed(),
        launched_at - built,
        answered - launched_at,
        t0.elapsed() - answered,
    );
    Ok(Running {
        vm,
        startup_cleanup,
        network,
        process_shutdown,
        process_addr,
    })
}

/// 244 bits from the OS RNG, via two v4 UUIDs.
fn new_access_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// SHA-256 of a content token, as lowercase hex: the only form of a token
/// `meta.json` keeps (volumes), and of an upload token a node keeps (builds).
/// Tokens are random and long, so an unsalted digest is enough to make a
/// leaked file useless as a credential.
pub(crate) fn token_digest(token: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The team the control plane says the caller acts for, if any. Shared by
/// volumes and template builds, which scope what they keep by it.
// The error is the reply, returned by the handler at once.
#[allow(clippy::result_large_err)]
pub(crate) fn caller_team(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<ih2_cluster::ownership::TeamId>, Response> {
    let attribution = state.team_attribution();
    creator_team(
        headers,
        attribution.clustered,
        attribution.authenticated_cluster,
    )
    .map_err(|(status, error)| api_error(status, error))
}

/// When a node may read the team header: only when clustered, and only from
/// a control plane that authenticated (see [`creator_team`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct TeamAttribution {
    clustered: bool,
    authenticated_cluster: bool,
}

/// Sets the team a request acts for, from the header, on the store-backed
/// routes a node serves: environments, events, webhooks and usage. The same
/// rule volumes use: no header is an administrator's request, a header is
/// that team's alone.
async fn scope_team(
    State(attribution): State<TeamAttribution>,
    mut request: Request,
    next: Next,
) -> Response {
    match creator_team(
        request.headers(),
        attribution.clustered,
        attribution.authenticated_cluster,
    ) {
        Ok(team) => {
            request
                .extensions_mut()
                .insert(ih2_cluster::ownership::RequestTeam(team));
            next.run(request).await
        }
        Err((status, error)) => api_error(status, error),
    }
}

/// The store-backed routes, each request scoped by [`scope_team`]. Without
/// the layer a request has no team, which the event and webhook routes read
/// as every team's.
fn team_scoped_store_routes<S: Clone + Send + Sync + 'static>(
    store: Arc<dyn ih2_cluster::store::ClusterStore>,
    attribution: TeamAttribution,
) -> Router<S> {
    let scope = || axum::middleware::from_fn_with_state(attribution, scope_team);
    Router::new()
        .merge(ih2_cluster::environments::router(Arc::clone(&store)).layer(scope()))
        .merge(ih2_cluster::events::router(store).layer(scope()))
}

/// A new sandbox ID.
///
/// A hyphen, not an underscore. This id becomes a DNS label -- the SDK
/// addresses a sandbox as `{port}-{sandboxID}.{domain}` -- and an underscore
/// is not legal in one. With `sbx_...` the SDK built a name its own resolver
/// then refused: "Label contains invalid characters". The proxy splits on the
/// *first* hyphen, so further hyphens are harmless. Random, not a clock: in a
/// cluster two nodes mint IDs into one namespace, and two creates in the same
/// nanosecond on two hosts is not a case to rule out by hoping.
fn new_sandbox_id() -> String {
    format!("sbx-{}", &uuid::Uuid::new_v4().simple().to_string()[..20])
}

#[derive(Default)]
struct RegistrationContext<'a> {
    event: Option<&'a str>,
    name_operation: Option<&'a NameReservation>,
}

/// Make a running sandbox reachable and known: routed, listed, recorded.
async fn register(
    state: &AppState,
    slot: Slot,
    mut running: Running,
    descriptor: SandboxResponse,
    record: SandboxRecord,
    lifecycle: Lifecycle,
    network_request: Option<NetworkRequest>,
    context: RegistrationContext<'_>,
) -> Result<(), (StatusCode, String)> {
    let event = context.event;
    let sandbox_id = record.sandbox_id.clone();
    telemetry::log(
        state,
        &sandbox_id,
        "info",
        match event {
            None => format!("sandbox created from template {}", record.template_id),
            Some(kind) => kind.replace('-', " "),
        },
    );
    if !record.volume_mounts.is_empty() {
        let mounts: Vec<String> = record
            .volume_mounts
            .iter()
            .map(|m| format!("{} at {}", m.name, m.path))
            .collect();
        telemetry::log(
            state,
            &sandbox_id,
            "info",
            format!("volumes mounted: {}", mounts.join(", ")),
        );
    }
    // Resolvable by name before the sandbox is announced, so a client that
    // uses the response immediately does not race the registration.
    state
        .routes
        .insert(&sandbox_id, ENVD_PORT, running.process_addr);
    // Shielded before it is announced. Never fails the create: an agent that
    // cannot take the rules is listed under `syscallGuests`, not refused.
    guest_shields::push_now(state, &sandbox_id, &running.vm).await;
    let count = {
        let mut sandboxes = state.sandboxes.lock();
        // Reload also attaches stores under this registry lock. Refresh after
        // asynchronous bring-up, so a reload that missed this unpublished
        // gateway cannot leave it holding a removed or absent scope.
        if let (Some(scopes), Some(network)) = (&state.secret_scopes, &running.network) {
            network
                .gateway
                .set_secret_store(scopes.get(&sandbox_id))
                .map_err(|_| {
                    state.routes.remove_sandbox(&sandbox_id);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "configuring sandbox secret scope failed".to_string(),
                    )
                })?;
        }
        sandboxes.insert(
            sandbox_id.clone(),
            LiveSandbox {
                vm: running.vm,
                process_shutdown: running.process_shutdown,
                process_addr: running.process_addr,
                _slot: slot,
                descriptor,
                network: running.network,
                record: record.clone(),
                pending_registration: context
                    .name_operation
                    .cloned()
                    .map(PendingRegistration::Named)
                    .or_else(|| {
                        state.node.as_ref().map(|_| PendingRegistration::Unnamed {
                            event: event.unwrap_or("sandbox-created").to_string(),
                        })
                    }),
                lifecycle,
                network_request,
                activity: Activity::new(),
            },
        );
        running.startup_cleanup.disarm();
        state.sync_cores_used_locked(&sandboxes);
        u32::try_from(sandboxes.len()).unwrap_or(u32::MAX)
    };
    // Recorded before answering, so a control plane that routes the next
    // call by the store finds it.
    if let Some(operation) = context.name_operation {
        let Some(node) = &state.node else {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "named registration needs a cluster node".into(),
            ));
        };
        match node.created_named(&record, count, operation).await {
            Ok(Some(event)) => {
                if let Some(live) = state.sandboxes.lock().get_mut(&sandbox_id) {
                    live.pending_registration = None;
                }
                state.events.deliver(&event);
            }
            Ok(None) => {
                // Registration was refused before any shared writes. Remove
                // only this local guest; never delete another owner's record
                // or release uncertain pending ownership.
                let live = state.sandboxes.lock().remove(&sandbox_id);
                state.routes.remove_sandbox(&sandbox_id);
                telemetry::forget(state, &sandbox_id);
                state.transitions.lock().remove(&sandbox_id);
                if let Some(live) = live {
                    let _ = live.process_shutdown.send(());
                    if let Some(network) = live.network {
                        network.bridge.abort();
                    }
                    if let Err(error) = live.vm.stop().await {
                        tracing::warn!(%sandbox_id,%error,"stopping refused named guest failed");
                    }
                }
                if let Err(error) = node.announce(state.running()).await {
                    tracing::warn!(%error,"announcing named registration refusal failed");
                }
                return Err((
                    StatusCode::CONFLICT,
                    "named sandbox registration refused".into(),
                ));
            }
            Err(error) => {
                // The atomic write may have committed before a later failure.
                // Preserve the guest so a completed binding remains usable.
                tracing::warn!(%sandbox_id,%error,"named registration outcome requires reconciliation");
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "named registration outcome requires reconciliation".into(),
                ));
            }
        }
    } else if let Some(node) = &state.node {
        let kind = event.unwrap_or("sandbox-created");
        let published = if kind == "sandbox-created" {
            node.created(&record, count).await
        } else {
            node.transitioned(&record, kind, count).await
        };
        match published {
            Ok(event) => {
                if let Some(live) = state.sandboxes.lock().get_mut(&sandbox_id) {
                    live.pending_registration = None;
                }
                state.events.deliver(&event);
            }
            Err(error) => {
                tracing::warn!(%sandbox_id,%error,"registration outcome requires reconciliation");
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "registration outcome requires reconciliation".into(),
                ));
            }
        }
    } else {
        record_event(state, &record, event.unwrap_or("sandbox-created"), count).await;
    }
    Ok(())
}

fn authorize_registration_reconciliation(
    headers: &HeaderMap,
    clustered: bool,
    token: Option<&str>,
) -> Result<(), (StatusCode, &'static str)> {
    use subtle::ConstantTimeEq;
    if !clustered {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "registration reconciliation needs a cluster node",
        ));
    }
    let token = token.ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "registration reconciliation needs cluster authentication",
    ))?;
    let sent = headers
        .get(CLUSTER_TOKEN_HEADER)
        .map(axum::http::HeaderValue::as_bytes)
        .unwrap_or_default();
    if !bool::from(sent.ct_eq(token.as_bytes())) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "registration reconciliation requires cluster authorization",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingQuery {
    after: Option<String>,
}

async fn pending_registrations(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<PendingQuery>,
) -> Response {
    if let Err((status, message)) = authorize_registration_reconciliation(
        &headers,
        state.node.is_some(),
        state.opts.cluster_token.as_deref(),
    ) {
        return api_error(status, message);
    }
    if query.after.as_ref().is_some_and(|id| !valid_sandbox_id(id)) {
        return api_error(StatusCode::BAD_REQUEST, "invalid registration cursor");
    }
    let rows: Vec<_> = state
        .sandboxes
        .lock()
        .iter()
        .filter_map(|(id, live)| {
            live.pending_registration.as_ref().map(|pending| {
                (
                    id.clone(),
                    match pending {
                        PendingRegistration::Named(_) => "named",
                        PendingRegistration::Unnamed { .. } => "unnamed",
                    },
                )
            })
        })
        .collect();
    Json(pending_registration_page(rows, query.after.as_deref())).into_response()
}

fn pending_registration_page(
    mut rows: Vec<(String, &'static str)>,
    after: Option<&str>,
) -> serde_json::Value {
    rows.retain(|(id, _)| after.is_none_or(|after| id.as_str() > after));
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let more = rows.len() > 32;
    rows.truncate(32);
    let next = if more {
        rows.last().map(|row| row.0.clone())
    } else {
        None
    };
    let rows: Vec<_> = rows
        .into_iter()
        .map(|(id, kind)| json!({"sandboxID":id,"kind":kind}))
        .collect();
    json!({"registrations":rows,"nextCursor":next})
}

/// Recover the same preserved guest with locally retained trusted ownership.
/// Per-request authorization is checked here and by the node route middleware.
async fn reconcile_registration(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err((status, message)) = authorize_registration_reconciliation(
        &headers,
        state.node.is_some(),
        state.opts.cluster_token.as_deref(),
    ) {
        return api_error(status, message);
    }
    reconcile_local_registration(state, sandbox_id).await
}

async fn reconcile_local_registration(state: Arc<AppState>, sandbox_id: String) -> Response {
    let Some(node) = &state.node else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "registration reconciliation needs a cluster node",
        );
    };
    let lock = transition_lock(&state, &sandbox_id);
    let _held = lock.lock().await;
    let (operation, record, descriptor) = {
        let sandboxes = state.sandboxes.lock();
        let Some(live) = sandboxes.get(&sandbox_id) else {
            return api_error(StatusCode::NOT_FOUND, "no local running sandbox");
        };
        let Some(operation) = &live.pending_registration else {
            return api_error(StatusCode::CONFLICT, "no uncertain local registration");
        };
        (
            operation.clone(),
            live.record.clone(),
            live.descriptor.clone(),
        )
    };
    let published = match operation {
        PendingRegistration::Named(operation) => {
            node.created_named(&record, state.running(), &operation)
                .await
        }
        PendingRegistration::Unnamed { event } => {
            if event == "sandbox-created" {
                node.created(&record, state.running()).await.map(Some)
            } else {
                node.transitioned(&record, &event, state.running())
                    .await
                    .map(Some)
            }
        }
    };
    match published {
        Ok(Some(event)) => {
            if let Some(live) = state.sandboxes.lock().get_mut(&sandbox_id) {
                live.pending_registration = None;
            }
            state.events.deliver(&event);
            Json(descriptor).into_response()
        }
        Ok(None) => api_error(
            StatusCode::CONFLICT,
            "registration reconciliation ownership refused",
        ),
        Err(error) => {
            tracing::warn!(%sandbox_id,%error,"registration reconciliation remains uncertain");
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "registration outcome still requires reconciliation",
            )
        }
    }
}

/// Rotate selection even when a persistent failure survives every pass.
fn registration_reconcile_batch(mut ids: Vec<String>, after: Option<&str>) -> Vec<String> {
    ids.sort();
    if let Some(after) = after {
        let start = ids.partition_point(|id| id.as_str() <= after);
        ids.rotate_left(start);
    }
    ids.truncate(32);
    ids
}

async fn reconcile_pending_registrations(state: std::sync::Weak<AppState>, interval: Duration) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut cursor: Option<String> = None;
    loop {
        ticker.tick().await;
        let Some(state) = state.upgrade() else {
            return;
        };
        let ids = state
            .sandboxes
            .lock()
            .iter()
            .filter(|(_, live)| live.pending_registration.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        let batch = registration_reconcile_batch(ids, cursor.as_deref());
        for id in batch {
            cursor = Some(id.clone());
            if tokio::time::timeout(
                Duration::from_secs(5),
                reconcile_local_registration(Arc::clone(&state), id.clone()),
            )
            .await
            .is_err()
            {
                tracing::warn!(sandbox_id = %id, "automatic registration reconciliation timed out");
            }
        }
    }
}

/// Record a sandbox's lifecycle event -- in the cluster store, with its
/// record, or in this node's own when it has no cluster -- and send it to
/// the webhooks that want it.
async fn record_event(state: &AppState, record: &SandboxRecord, kind: &str, running: u32) {
    state.sync_cores_used();
    let event = match &state.node {
        Some(node) => {
            let recorded = if kind == "sandbox-created" {
                node.created(record, running).await
            } else {
                node.transitioned(record, kind, running).await
            };
            match recorded {
                Ok(event) => event,
                Err(e) => {
                    tracing::warn!("recording {} in the cluster store: {e}", record.sandbox_id);
                    return;
                }
            }
        }
        None => {
            let event =
                ClusterEvent::new(kind, "local", Some(&record.sandbox_id)).with_record(record);
            let _ = state.events.store().publish(&event).await;
            event
        }
    };
    state.events.deliver(&event);
}

/// Record that a sandbox ended, as [`record_event`] does.
async fn ended(
    state: &AppState,
    sandbox_id: &str,
    record: Option<&SandboxRecord>,
    kind: &str,
    running: u32,
) {
    checkpoints::forget(state, sandbox_id);
    disks::release(state, sandbox_id);
    env_vars::forget(sandbox_id);
    daytona::sandbox_ended(sandbox_id);
    history::forget(sandbox_id);
    reboot::forget(sandbox_id);
    state.sync_cores_used();
    let event = match &state.node {
        Some(node) => match node.ended(sandbox_id, record, kind, running).await {
            Ok(Some(event)) => event,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!("recording the end of {sandbox_id}: {e}");
                return;
            }
        },
        None => {
            let mut event = ClusterEvent::new(kind, "local", Some(sandbox_id));
            if let Some(record) = record {
                event = event.with_record(record);
            }
            let _ = state.events.store().publish(&event).await;
            event
        }
    };
    state.events.deliver(&event);
}

fn named_creation_operation(
    headers: &HeaderMap,
    metadata: &BTreeMap<String, String>,
    clustered: bool,
    authenticated_cluster: bool,
) -> Result<Option<NameReservation>, (StatusCode, &'static str)> {
    let header = headers.get(NAME_OPERATION_HEADER);
    let Some(name) = metadata.get("ih.name") else {
        return if header.is_some() {
            Err((
                StatusCode::BAD_REQUEST,
                "name operation requires named metadata",
            ))
        } else {
            Ok(None)
        };
    };
    let name =
        SandboxName::parse(name).map_err(|_| (StatusCode::BAD_REQUEST, "invalid sandbox name"))?;
    if !clustered {
        return if header.is_some() {
            Err((
                StatusCode::BAD_REQUEST,
                "name operation requires a cluster node",
            ))
        } else {
            Ok(None)
        };
    }
    let header = header.ok_or((
        StatusCode::CONFLICT,
        "named cluster creation requires reserved operation context",
    ))?;
    if !authenticated_cluster {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "named cluster creation requires cluster authentication",
        ));
    }
    let token = header
        .to_str()
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid name operation context"))?;
    NameReservation::from_operation(name, token)
        .map(Some)
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid name operation context"))
}

/// The creating key's team, from the control plane's header: under the same
/// rules as [`creator_owner`].
fn creator_team(
    headers: &HeaderMap,
    clustered: bool,
    authenticated_cluster: bool,
) -> Result<Option<ih2_cluster::ownership::TeamId>, (StatusCode, &'static str)> {
    use ih2_cluster::ownership::{TeamId, TEAM_HEADER};
    let mut values = headers.get_all(TEAM_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if !clustered || !authenticated_cluster {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "team attribution requires an authenticated cluster node",
        ));
    }
    if values.next().is_some() {
        return Err((StatusCode::BAD_REQUEST, "duplicate team context"));
    }
    let value = value
        .to_str()
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid team context"))?;
    TeamId::parse(value)
        .map(Some)
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid team context"))
}

fn creator_owner(
    headers: &HeaderMap,
    clustered: bool,
    authenticated_cluster: bool,
) -> Result<Option<ih2_cluster::ownership::OwnerId>, (StatusCode, &'static str)> {
    use ih2_cluster::ownership::{OwnerId, OWNER_HEADER};
    let mut values = headers.get_all(OWNER_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if !clustered || !authenticated_cluster {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "owner attribution requires an authenticated cluster node",
        ));
    }
    if values.next().is_some() {
        return Err((StatusCode::BAD_REQUEST, "duplicate owner context"));
    }
    let value = value
        .to_str()
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid owner context"))?;
    OwnerId::parse(value)
        .map(Some)
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid owner context"))
}

async fn create_sandbox(
    state: Arc<AppState>,
    req: NewSandbox,
    default_timeout: u64,
    headers: HeaderMap,
) -> Response {
    create_sandbox_with_id(state, req, default_timeout, headers, new_sandbox_id()).await
}

async fn create_sandbox_with_id(
    state: Arc<AppState>,
    req: NewSandbox,
    default_timeout: u64,
    headers: HeaderMap,
    sandbox_id: String,
) -> Response {
    let operation = match named_creation_operation(
        &headers,
        &req.metadata,
        state.node.is_some(),
        state.opts.cluster_token.is_some(),
    ) {
        Ok(operation) => operation,
        Err((status, error)) => return api_error(status, error),
    };
    let owner_id = match creator_owner(
        &headers,
        state.node.is_some(),
        state
            .opts
            .cluster_token
            .as_ref()
            .is_some_and(|token| !token.is_empty()),
    ) {
        Ok(owner) => owner,
        Err((status, error)) => return api_error(status, error),
    };
    let team_id = match creator_team(
        &headers,
        state.node.is_some(),
        state
            .opts
            .cluster_token
            .as_ref()
            .is_some_and(|token| !token.is_empty()),
    ) {
        Ok(team) => team,
        Err((status, error)) => return api_error(status, error),
    };
    drop(headers);
    if let (Some(node), Some(operation)) = (&state.node, &operation) {
        match node.name_operation_pending(operation).await {
            Ok(true) => {}
            Ok(false) => {
                return api_error(
                    StatusCode::CONFLICT,
                    "name operation is not pending for this owner",
                );
            }
            Err(_) => {
                return api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "name operation store unavailable",
                );
            }
        }
    }
    // A template this node does not have is the caller's mistake, answered
    // before a slot is taken -- as E2B answers an unknown template.
    // A snapshot is created from as a fork is: its template restored, its
    // pages copied in. Held until then: a delete meanwhile waits for it.
    let requested = snapshots::untagged(req.template_id.as_deref().unwrap_or("base")).to_string();
    let from_snapshot = snapshots::lookup(&state, &requested);
    // A team's snapshot starts that team's sandboxes and those of the teams
    // it was shared with -- not another team's, and not a teamless copy of
    // its data.
    if from_snapshot
        .as_ref()
        .is_some_and(|s| !snapshots::usable_by(s, team_id.as_ref()))
    {
        return api_error(
            StatusCode::NOT_FOUND,
            format!("template {requested:?} not found"),
        );
    }
    let template_id = from_snapshot
        .as_ref()
        .map_or_else(|| requested.clone(), |s| s.base.clone());
    if let Some(Some(owner)) = state
        .built_process_templates
        .read()
        .get(&template_id)
        .cloned()
    {
        if team_id.as_ref() != Some(&owner) {
            return api_error(
                StatusCode::NOT_FOUND,
                format!("template {requested:?} not found"),
            );
        }
    }
    if !state.initrds.read().contains_key(&template_id) {
        adopt_built_one(&state, &template_id).await;
    }
    if !state.initrds.read().contains_key(&template_id) {
        return api_error(
            StatusCode::NOT_FOUND,
            format!(
                "template {template_id:?} not found; this node has {}",
                state
                    .initrds
                    .read()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    }
    if state.process.is_some() {
        if from_snapshot.is_some() && !is_wasm(&state) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "starting from a snapshot requires --backend vm or --backend wasm",
            );
        }
        if !req.volume_mounts.is_empty() && !is_wasm(&state) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "9P volumeMounts require --backend vm or --backend wasm",
            );
        }
        if req.disk_mount.is_some() && !is_wasm(&state) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "block diskMount requires --backend vm or --backend wasm",
            );
        }
    }
    // Volumes that do not exist are the caller's mistake, found before a
    // slot is taken.
    let mounts = req.volume_mounts.clone();
    if let Err(e) = volumes::check(&state, team_id.as_ref(), &mounts) {
        return api_error(StatusCode::BAD_REQUEST, e);
    }
    // An environment's variables under the request's own, and its files.
    let (env, files) = match &req.environment {
        Some(name) => match ih2_cluster::environments::find(
            state.events.store().as_ref(),
            team_id.as_ref(),
            name,
        )
        .await
        {
            Ok(Some(environment)) => {
                let mut env = environment.env_vars;
                env.extend(req.env_vars.clone());
                // Its repositories, cloned now, before anything is booted:
                // one that cannot be is the caller's to hear of at once.
                let mut files = environment.files;
                match lit_repos::prepare(
                    state.opts.lit.as_deref(),
                    &state.opts.lit_remotes,
                    &state.opts.git_remotes,
                    &state.opts.git_credentials,
                    &state.http,
                    &environment.repositories,
                )
                .await
                {
                    Ok(cloned) => files.extend(cloned),
                    Err((status, why)) => return api_error(status, why),
                }
                (env, files)
            }
            Ok(None) => return api_error(StatusCode::NOT_FOUND, format!("no environment {name}")),
            Err(e) => return api_error(StatusCode::SERVICE_UNAVAILABLE, e),
        },
        None => (req.env_vars.clone(), Vec::new()),
    };
    if let Err(e) = env_vars::validate(&env) {
        return api_error(StatusCode::BAD_REQUEST, e);
    }
    // A size of its own, when one is asked for that is not the template's:
    // the sandbox boots that size rather than being restored.
    // A snapshot of a size of its own starts a sandbox that size.
    let snap_size = from_snapshot
        .as_ref()
        .and_then(|s| s.sizes)
        .filter(|s| *s != sizes_of(&state, &template_id));
    let size = if req.cpu_count.is_some() || req.memory_mb.is_some() {
        let template_size = from_snapshot.as_ref().map_or_else(
            || sizes_of(&state, &template_id),
            |s| snapshots::size_of(&state, s),
        );
        match Sizes::requested(req.cpu_count, req.memory_mb, template_size) {
            Ok(asked) if asked == template_size => snap_size,
            Ok(_) if from_snapshot.is_some() => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "a sandbox started from a snapshot is the snapshot's size; leave out cpuCount and memoryMB",
                )
            }
            Ok(asked) => Some(asked),
            Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
        }
    } else {
        snap_size
    };
    // A disk rules out starting from a snapshot, which would restore a
    // guest's memory against a disk it never had. It can pause: its own
    // snapshot is taken with the disk attached, and the disk stays claimed.
    if req.disk_mount.is_some() && from_snapshot.is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "a sandbox with a diskMount cannot start from a snapshot",
        );
    }
    // Room first, before anything is parsed or booted: a full node should
    // answer at once so a control plane can try the next one.
    let cpus = size.unwrap_or_else(|| sizes_of(&state, &template_id)).cpus;
    let slot = match reserve(&state, create_park(&state), cpus).await {
        Ok(slot) => slot,
        Err(e) => return api_error(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let lifetime_secs = req.timeout.unwrap_or(default_timeout).min(MAX_TIMEOUT_SECS);
    let started_at_ms = now_ms();

    let lifecycle = match Lifecycle::from_request(
        &req,
        lifetime_secs,
        state.opts.idle_pause_after,
        state.opts.auto_checkpoint_every,
    ) {
        Ok(lifecycle) => lifecycle,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    if (lifecycle.pause_on_timeout || lifecycle.idle_pause_secs > 0)
        && state.process.is_none()
        && !state.templates.read().contains_key(&template_id)
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "autoPause and idleTimeout need sandboxes restored from a template, and this node \
             boots them (--no-template, or the template failed to build)",
        );
    }
    // Asked for by this request and impossible: refused. A node's own
    // default on a sandbox that cannot be checkpointed is not a request, and
    // the timer says why each time it passes that sandbox over.
    if req.auto_checkpoint.is_some_and(|secs| secs > 0) {
        let wasm = is_wasm(&state);
        if state.process.is_some() && !wasm {
            return api_error(
                StatusCode::BAD_REQUEST,
                "autoCheckpoint requires --backend vm or --backend wasm",
            );
        }
        if !wasm && !state.templates.read().contains_key(&template_id) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "autoCheckpoint needs sandboxes restored from a template, and this node boots \
                 them (--no-template, or the template failed to build)",
            );
        }
        if req.disk_mount.is_some() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "autoCheckpoint and diskMount: the node does not copy a disk on a timer; checkpoint it by name",
            );
        }
    }

    // Decided before anything boots, so a policy that does not parse costs a
    // 400 and not a VM.
    let tokens = match iam_tokens(req.iam.as_ref(), state.opts.network) {
        Ok(tokens) => tokens,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    let wants_network = req.allow_internet_access == Some(true) || req.network.is_some();
    let network = if state.opts.network {
        let policy = match policy_from(
            req.allow_internet_access,
            req.network.as_ref(),
            state.opts.egress_default,
            &state.opts.tenant_reserved,
        ) {
            Ok(policy) => policy,
            Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
        };
        let proxy = match egress_proxy_from(&state.opts, req.network.as_ref()).await {
            Ok(proxy) => proxy,
            Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
        };
        Some(NetworkSpec {
            policy,
            proxy,
            tokens: tokens.clone(),
        })
    } else if wants_network {
        return api_error(
            StatusCode::BAD_REQUEST,
            "this server gives sandboxes no network interface (start it with --network)",
        );
    } else {
        None
    };

    let network_request = state.opts.network.then(|| NetworkRequest {
        allow_internet_access: req.allow_internet_access,
        network: req.network.clone(),
        iam: tokens,
    });
    let access_token = new_access_token();
    let disk = match &req.disk_mount {
        Some(mount) => match disks::claim(&state, team_id.as_ref(), &sandbox_id, mount) {
            Ok(claim) => Some(claim),
            Err((status, e)) => return api_error(status, e),
        },
        None => None,
    };
    let running = match bring_up(
        &state,
        &sandbox_id,
        &template_id,
        from_snapshot.as_ref().map(|s| s.file.as_path()),
        network,
        &mounts,
        team_id.as_ref(),
        disk.as_ref(),
        &env,
        &files,
        &access_token,
        size,
    )
    .await
    {
        Ok(running) => running,
        Err((status, e)) => return api_error(status, e),
    };
    drop(from_snapshot);

    // Built once and kept, so `POST /sandboxes/{id}/connect` answers with the
    // same description rather than a second one assembled from parts. It
    // names the snapshot asked for; the record, the template under it, which
    // a pause, resume or fork of this sandbox is layered over.
    let descriptor = SandboxResponse {
        template_id: requested,
        sandbox_id: sandbox_id.clone(),
        client_id: sandbox_id.clone(),
        envd_version: ENVD_VERSION.to_string(),
        process_port: running.process_addr.port(),
        envd_host: format!("{ENVD_PORT}-{sandbox_id}"),
        proxy_port: state.opts.proxy_port,
        envd_access_token: access_token,
    };
    let sizes = size.unwrap_or_else(|| sizes_of(&state, &template_id));
    let record = SandboxRecord {
        owner_id,
        team_id,
        sandbox_id: sandbox_id.clone(),
        node_id: state
            .node
            .as_ref()
            .map_or_else(|| "local".to_string(), |n| n.id().to_string()),
        template_id,
        started_at_ms,
        end_at_ms: started_at_ms + lifetime_secs * 1000,
        cpu_count: sizes.cpus,
        memory_mb: sizes.memory_mb,
        metadata: req.metadata,
        envd_version: ENVD_VERSION.to_string(),
        descriptor: serde_json::to_value(&descriptor).unwrap_or_default(),
        paused: false,
        portable: false,
        volume_mounts: mounts,
        wasm: is_wasm(&state),
    };
    let registration_lock = transition_lock(&state, &sandbox_id);
    let _held = registration_lock.lock().await;
    if let Err((status, error)) = register(
        &state,
        slot,
        running,
        descriptor.clone(),
        record,
        lifecycle,
        network_request,
        RegistrationContext {
            name_operation: operation.as_ref(),
            ..RegistrationContext::default()
        },
    )
    .await
    {
        return api_error(status, error);
    }
    // Its end gives the disk back now, through `ended`.
    if let Some(disk) = disk {
        disk.keep();
    }
    env_vars::keep(&sandbox_id, &env);
    env_vars::keep_files(&sandbox_id, &files);
    if req.command_history == Some(false) {
        history::turn_off(&sandbox_id);
    }

    (StatusCode::CREATED, Json(descriptor)).into_response()
}

/// What a sandbox does when its time is up, and whether traffic wakes it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Lifecycle {
    /// Pause rather than end at the timeout (E2B's `autoPause`).
    pause_on_timeout: bool,
    /// A paused sandbox resumes when a request arrives for it through the
    /// proxy (E2B's `autoResume`). Also what makes a running one eligible to
    /// be paused to make room, since nothing is lost by it.
    auto_resume: bool,
    /// The lifetime it was created with, which an automatic resume grants
    /// again.
    lifetime_secs: u64,
    /// Pause after this many seconds unused; 0 never. See idle.rs.
    #[serde(default)]
    idle_pause_secs: u64,
    /// Checkpoint this often without being asked; 0 never. See
    /// checkpoints.rs.
    #[serde(default)]
    auto_checkpoint_secs: u64,
}

impl Lifecycle {
    fn from_request(
        req: &NewSandbox,
        lifetime_secs: u64,
        node_idle: Option<Duration>,
        node_checkpoint: Option<Duration>,
    ) -> Result<Self, String> {
        // A filesystem-only pause keeps the disk and drops memory. The root
        // filesystem here *is* memory -- an initramfs -- so there is nothing
        // to keep, and the spec says to refuse rather than silently take a
        // memory snapshot instead.
        if req.auto_pause_memory == Some(false) {
            return Err(
                "autoPauseMemory=false (a filesystem-only pause) is not available here: a \
                 sandbox's filesystem lives in its memory, so a pause always keeps both"
                    .into(),
            );
        }
        let idle_pause_secs = match req.idle_timeout {
            Some(secs) => {
                idle::check_window(secs).map_err(|e| format!("idleTimeout: {e}"))?;
                secs
            }
            None => node_idle.map_or(0, |d| d.as_secs()),
        };
        let auto_checkpoint_secs = match req.auto_checkpoint {
            Some(secs) => {
                checkpoints::check_interval(secs).map_err(|e| format!("autoCheckpoint: {e}"))?;
                secs
            }
            None => node_checkpoint.map_or(0, |d| d.as_secs()),
        };
        Ok(Self {
            pause_on_timeout: req.auto_pause.unwrap_or(false),
            auto_resume: req.auto_resume.as_ref().is_some_and(|a| a.enabled),
            lifetime_secs,
            idle_pause_secs,
            auto_checkpoint_secs,
        })
    }
}

/// A sandbox's network, as decided at creation or last replaced: enough to
/// give a resumed or forked copy the same one.
#[derive(Clone)]
struct NetworkSpec {
    policy: NetworkPolicy,
    proxy: Option<Socks5Proxy>,
    /// Workload tokens its injected headers may name.
    tokens: BTreeMap<String, SandboxIamToken>,
}

/// A sandbox's network as it was asked for, E2B's fields verbatim: what a
/// paused sandbox's record keeps, so any node can build the same network
/// for it -- a [`NetworkSpec`] is decided state, and not written down.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct NetworkRequest {
    allow_internet_access: Option<bool>,
    network: Option<SandboxNetworkConfig>,
    /// `iam.tokens`, which only a network can use.
    #[serde(default)]
    iam: BTreeMap<String, SandboxIamToken>,
}

impl NetworkRequest {
    /// The network this asks for, decided now -- the egress proxy is
    /// resolved and checked again, as it would be on a create.
    async fn decide(&self, opts: &Options) -> Result<NetworkSpec, String> {
        Ok(NetworkSpec {
            policy: policy_from(
                self.allow_internet_access,
                self.network.as_ref(),
                opts.egress_default,
                &opts.tenant_reserved,
            )?,
            proxy: egress_proxy_from(opts, self.network.as_ref()).await?,
            tokens: self.iam.clone(),
        })
    }
}

/// A sandbox suspended to disk.
struct PausedSandbox {
    snapshot: std::path::PathBuf,
    descriptor: SandboxResponse,
    record: SandboxRecord,
    lifecycle: Lifecycle,
    /// Decided already, when this node paused it; built from
    /// `network_request` when another node did.
    network: Option<NetworkSpec>,
    network_request: Option<NetworkRequest>,
}

/// What a snapshot store keeps beside a paused sandbox's snapshot: enough
/// for any node sharing the store to resume it.
#[derive(Serialize, Deserialize)]
struct PausedMeta {
    descriptor: SandboxResponse,
    record: SandboxRecord,
    lifecycle: Lifecycle,
    network: Option<NetworkRequest>,
    /// Its commands, for the node that resumes it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<history::Command>,
    /// It keeps no history, which the node that resumes it keeps to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    history_off: bool,
    /// Saved by `--backend wasm` (an `iu` `.iusnap` memory image rather than a
    /// microVM `.snap` delta). Missing on older records, which are VM snapshots.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    wasm: bool,
}

/// A directory every node of a cluster mounts at the same path, holding
/// what a paused sandbox needs to resume on any of them: the template its
/// snapshot is layered over, the egress CA its guest trusts, and the
/// snapshot and its description.
///
/// A paused sandbox is claimed by renaming its description, which is atomic
/// on a POSIX filesystem: two nodes asked to resume the same sandbox at
/// once cannot both get it. The descriptions hold what the sandbox's
/// network was configured with, egress proxy credentials and injected
/// headers included, so they are written owner-only.
struct SnapshotStore {
    dir: std::path::PathBuf,
    // Held for the node lifetime: an offline backup takes the exclusive lock.
    _backup_lock: std::fs::File,
}

impl SnapshotStore {
    fn open(dir: &std::path::Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating snapshot store: {e}"))?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options
            .open(dir.join(".backup.lock"))
            .map_err(|e| format!("opening snapshot store backup lock: {e}"))?;
        lock.try_lock_shared()
            .map_err(|_| "snapshot store is locked for offline backup or recovery".to_string())?;
        let store = Self {
            dir: dir.to_path_buf(),
            _backup_lock: lock,
        };
        std::fs::create_dir_all(store.paused_dir())
            .map_err(|e| format!("creating paused snapshot directory: {e}"))?;
        Ok(store)
    }

    fn paused_dir(&self) -> std::path::PathBuf {
        self.dir.join("paused")
    }

    fn snapshot_for(&self, sandbox_id: &str, wasm: bool) -> std::path::PathBuf {
        let ext = if wasm { "iusnap" } else { "snap" };
        self.paused_dir().join(format!("{sandbox_id}.{ext}"))
    }

    fn meta(&self, sandbox_id: &str) -> std::path::PathBuf {
        self.paused_dir().join(format!("{sandbox_id}.json"))
    }

    /// Describe a paused sandbox, unclaimed.
    fn put(&self, sandbox_id: &str, meta: &PausedMeta) -> Result<(), String> {
        let bytes = serde_json::to_vec(meta).map_err(|e| e.to_string())?;
        let tmp = self.paused_dir().join(format!(
            ".{sandbox_id}.{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        write_private(&tmp, &bytes)?;
        std::fs::rename(&tmp, self.meta(sandbox_id)).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("recording paused {sandbox_id}: {e}")
        })
    }

    /// Read a paused sandbox's description without claiming it.
    fn peek(&self, sandbox_id: &str) -> Option<PausedMeta> {
        if !valid_sandbox_id(sandbox_id) {
            return None;
        }
        let bytes = std::fs::read(self.meta(sandbox_id)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Take a paused sandbox for this node: its description moves aside,
    /// and no other node can take it until [`Self::release`] puts it back.
    fn claim(&self, sandbox_id: &str, node: &str) -> Option<(std::path::PathBuf, PausedMeta)> {
        if !valid_sandbox_id(sandbox_id) {
            return None;
        }
        let claimed = self
            .paused_dir()
            .join(format!("{sandbox_id}.json.claimed-{node}"));
        std::fs::rename(self.meta(sandbox_id), &claimed).ok()?;
        let meta = std::fs::read(&claimed)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        match meta {
            Some(meta) => Some((claimed, meta)),
            None => {
                let _ = std::fs::rename(&claimed, self.meta(sandbox_id));
                None
            }
        }
    }

    /// Give a claim back, for a resume that failed.
    fn release(&self, sandbox_id: &str, claimed: &std::path::Path) {
        if let Err(e) = std::fs::rename(claimed, self.meta(sandbox_id)) {
            tracing::warn!("giving back the claim on paused {sandbox_id}: {e}");
        }
    }

    /// Forget a claimed sandbox: resumed, or deleted.
    fn finish_for(&self, sandbox_id: &str, claimed: &std::path::Path, wasm: bool) {
        let _ = std::fs::remove_file(claimed);
        let _ = std::fs::remove_file(self.snapshot_for(sandbox_id, wasm));
    }
}

/// Whether `id` could be one this daemon minted -- checked before it goes
/// into a path, since a request names it.
fn valid_sandbox_id(id: &str) -> bool {
    id.starts_with("sbx-") && id.len() <= 64 && id[4..].chars().all(|c| c.is_ascii_alphanumeric())
}

/// Write a file only its owner can read.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The lock a sandbox's pause, resume and fork take, so two of them never
/// act on one sandbox at once.
fn transition_lock(state: &AppState, sandbox_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    Arc::clone(
        state
            .transitions
            .lock()
            .entry(sandbox_id.to_string())
            .or_default(),
    )
}

/// Whether this node runs `--backend wasm`.
fn is_wasm(state: &AppState) -> bool {
    state.process.as_ref().is_some_and(|p| p.wasm.is_some())
}

/// Suspend a running sandbox to disk: its memory goes back to the host, its
/// slot to the node, and its ID, token and metadata stay.
async fn pause_sandbox(
    state: &AppState,
    sandbox_id: &str,
    evicting: bool,
) -> Result<(), (StatusCode, String)> {
    let lock = transition_lock(state, sandbox_id);
    let _held = lock.lock().await;
    if state.paused.lock().contains_key(sandbox_id) {
        return Err((
            StatusCode::CONFLICT,
            format!("sandbox {sandbox_id} is already paused"),
        ));
    }
    if state.process.is_none() && state.templates.read().is_empty() {
        return Err((
            StatusCode::CONFLICT,
            "pausing needs sandboxes restored from a template, and this node boots them".into(),
        ));
    }
    let live = {
        let mut sandboxes = state.sandboxes.lock();
        match sandboxes.get(sandbox_id) {
            None => return Err((StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}"))),
            Some(live) if live.pending_registration.is_some() => {
                return Err((
                    StatusCode::CONFLICT,
                    "reconcile registration before pausing".into(),
                ));
            }
            // Chosen as idle, and a request arrived since: it is not idle,
            // and making room is not worth cutting that request off. Asked
            // for by name, a pause goes ahead regardless, as E2B's does.
            Some(live) if evicting && live.activity.busy() => {
                return Err((
                    StatusCode::CONFLICT,
                    format!("sandbox {sandbox_id} has a request in flight"),
                ));
            }
            Some(_) => {}
        }
        sandboxes
            .remove(sandbox_id)
            .expect("present under this lock")
    };
    let started = std::time::Instant::now();
    // Unroutable first: a request arriving now should resume it, not reach a
    // VM that is stopping.
    forwards::stop(state, sandbox_id);
    state.routes.remove_sandbox(sandbox_id);
    let snapshot = if let Some(proc_cfg) = state.process.as_ref().filter(|_| is_wasm(state)) {
        // Flush any mounted block disk before saving so a later resized resume
        // (which cold-boots against the disk) sees writes made right before pause.
        if disks::holds_one(sandbox_id) {
            let _ = live
                .vm
                .exec_in_guest(
                    "/bin/sh",
                    &["-c".to_string(), "sync".to_string()],
                    Duration::from_secs(10),
                )
                .await;
        }
        // A wasm machine's files are in its memory: saved, or it is not
        // paused. With a shared snapshot store (and no node-local disk), write
        // directly to `<store>/paused/<id>.iusnap` so any `--backend wasm`
        // node sharing the store can resume it.
        let portable_target = state
            .store
            .as_ref()
            .filter(|_| !disks::holds_one(sandbox_id))
            .map(|store| store.snapshot_for(sandbox_id, true));
        let saved = match portable_target {
            Some(target) => process_backend::save_wasm_and_stop(&live.vm, &target)
                .await
                .map(|written| (target, written)),
            None => process_backend::save_wasm_machine(proc_cfg, sandbox_id, &live.vm).await,
        };
        match saved {
            Ok((image, written)) => {
                tracing::info!("paused wasm machine {sandbox_id}: {written}");
                image
            }
            Err(e) => {
                // Still running, so put it back as it was.
                state
                    .routes
                    .insert(sandbox_id, ENVD_PORT, live.process_addr);
                let mut sandboxes = state.sandboxes.lock();
                if let (Some(scopes), Some(network)) = (&state.secret_scopes, &live.network) {
                    if network
                        .gateway
                        .set_secret_store(scopes.get(sandbox_id))
                        .is_err()
                    {
                        tracing::warn!(
                            "secret policy gateway attachment failed after wasm pause refusal"
                        );
                    }
                }
                sandboxes.insert(sandbox_id.to_string(), live);
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("pausing {sandbox_id}: {e}"),
                ));
            }
        }
    } else if let Some(proc_cfg) = &state.process {
        let dir = process_backend::sandbox_dir(proc_cfg, sandbox_id);
        if let Err(e) = live.vm.stop().await {
            tracing::warn!("stopping process sandbox {sandbox_id} for pause: {e}");
        }
        dir
    } else {
        let snapshot = state.suspend_dir.join(format!("{sandbox_id}.snap"));
        let _ = std::fs::remove_file(&snapshot);
        // A sandbox with a disk, or of a size of its own, booted, where the
        // others were restored from a template: its memory is a change against
        // no image, and is written whole.
        let suspended = if disks::cold_booted(state, sandbox_id) || resized(state, &live.record) {
            live.vm.suspend_whole_to(&snapshot).await
        } else {
            live.vm.suspend_to(&snapshot).await
        };
        if let Err(e) = suspended {
            // Still running -- `suspend_to` resumes it on failure -- so put it
            // back as it was.
            let _ = std::fs::remove_file(&snapshot);
            state
                .routes
                .insert(sandbox_id, ENVD_PORT, live.process_addr);
            let mut sandboxes = state.sandboxes.lock();
            if let (Some(scopes), Some(network)) = (&state.secret_scopes, &live.network) {
                if network
                    .gateway
                    .set_secret_store(scopes.get(sandbox_id))
                    .is_err()
                {
                    tracing::warn!("secret policy gateway attachment failed after pause refusal");
                }
            }
            sandboxes.insert(sandbox_id.to_string(), live);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("pausing {sandbox_id}: {e}"),
            ));
        }
        snapshot
    };
    let _ = live.process_shutdown.send(());
    // What was running is ended here, before the history is copied anywhere.
    history::pausing(sandbox_id);
    let tokens = live
        .network_request
        .as_ref()
        .map(|r| r.iam.clone())
        .unwrap_or_default();
    let network = live.network.map(|network| {
        network.bridge.abort();
        NetworkSpec {
            policy: network.gateway.policy(),
            proxy: network.gateway.egress_proxy(),
            tokens,
        }
    });
    let mut record = live.record;
    record.paused = true;
    record.wasm = is_wasm(state);
    // In a shared store, described there too -- after the snapshot, so a
    // node that finds the description finds a whole snapshot beside it.
    // Not with a disk, and not for a process sandbox (whose overlayfs upperdir
    // lives on this node). Wasm `.iusnap` images are self-contained and
    // portable across `--backend wasm` nodes sharing the store.
    if let Some(store) = state
        .store
        .as_ref()
        .filter(|_| (state.process.is_none() || is_wasm(state)) && !disks::holds_one(sandbox_id))
    {
        record.portable = true;
        let meta = PausedMeta {
            descriptor: live.descriptor.clone(),
            record: record.clone(),
            lifecycle: live.lifecycle,
            network: live.network_request.clone(),
            history: history::export(sandbox_id),
            history_off: history::is_off(sandbox_id),
            wasm: is_wasm(state),
        };
        if let Err(e) = store.put(sandbox_id, &meta) {
            tracing::warn!("{e}; {sandbox_id} can resume only on this node");
            record.portable = false;
        }
    }
    state.paused.lock().insert(
        sandbox_id.to_string(),
        PausedSandbox {
            snapshot,
            descriptor: live.descriptor,
            record: record.clone(),
            lifecycle: live.lifecycle,
            network,
            network_request: live.network_request,
        },
    );
    state.metrics.pauses.inc();
    telemetry::log(state, sandbox_id, "info", "sandbox paused");
    state.metrics.pause_latency.observe(started.elapsed());
    // Release capacity & CPU-budget permits before publishing the paused load.
    drop(live._slot);
    record_event(state, &record, "sandbox-paused", state.running()).await;
    Ok(())
}

/// Bring a paused sandbox back, under the same ID and token, to live
/// `lifetime_secs` from now. `Ok(None)` when it was running already.
///
/// With `resize`, a `cpuCount` and `memoryMB` either of which is not its own,
/// it comes back at that size: booted fresh, as a reboot is, since its
/// memory cannot be carried to another size. Its disk, volumes, network and
/// variables come back with it; what was in its memory does not.
async fn resume_sandbox(
    state: &Arc<AppState>,
    sandbox_id: &str,
    lifetime_secs: Option<u64>,
    park: Option<Duration>,
    resize: (Option<u32>, Option<u64>),
) -> Result<Option<SandboxResponse>, (StatusCode, String)> {
    let lock = transition_lock(state, sandbox_id);
    let _held = lock.lock().await;
    if state.sandboxes.lock().contains_key(sandbox_id) {
        return Ok(None);
    }
    let known_here = state.paused.lock().contains_key(sandbox_id);
    let in_store = state
        .store
        .as_ref()
        .is_some_and(|store| store.meta(sandbox_id).exists());
    if !known_here && !in_store {
        return Err((StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}")));
    }
    let started = std::time::Instant::now();
    // Validate requested resize bounds before reserving core_slots so invalid
    // cpuCount values return 400 BAD_REQUEST instead of 503 SERVICE_UNAVAILABLE.
    if resize != (None, None) {
        let fallback = state
            .paused
            .lock()
            .get(sandbox_id)
            .map(|p| Sizes {
                cpus: p.record.cpu_count,
                memory_mb: p.record.memory_mb,
            })
            .unwrap_or(Sizes {
                cpus: state.opts.cpu_cores,
                memory_mb: state.opts.memory_mb,
            });
        Sizes::requested(resize.0, resize.1, fallback)
            .map_err(|why| (StatusCode::BAD_REQUEST, why))?;
    }
    tracing::debug!("resume {sandbox_id}: waiting for a slot");
    let cpus = if state.core_slots.is_some() {
        // CPU budgets are supported on process nodes, whose paused records
        // remain local. The transition lock keeps this size stable.
        resize
            .0
            .or_else(|| {
                state
                    .paused
                    .lock()
                    .get(sandbox_id)
                    .map(|p| p.record.cpu_count)
            })
            .unwrap_or(state.opts.cpu_cores)
    } else {
        1
    };
    let slot = reserve(state, park, cpus)
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e))?;

    // With a store, the store decides who resumes it: this node's own note
    // of a sandbox it paused may be stale, if another node has resumed it
    // since. Claimed first, then taken from the note or the description.
    let mut claim = None;
    let mut claim_wasm = false;
    // Paused here and kept here -- a process sandbox, a sandbox with a
    // disk, or one whose description could not be written -- has no
    // description in the store to claim: it resumes from this node's note.
    let kept_here = state
        .paused
        .lock()
        .get(sandbox_id)
        .is_some_and(|paused| !paused.record.portable);
    let mut paused = match state.store.as_ref().filter(|_| !kept_here) {
        Some(store) => {
            let Some((claimed, meta)) = store.claim(sandbox_id, &state.node_id) else {
                state.paused.lock().remove(sandbox_id);
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("paused {sandbox_id} was resumed or deleted elsewhere"),
                ));
            };
            if meta.wasm != is_wasm(state) {
                store.release(sandbox_id, &claimed);
                let saved_by = if meta.wasm { "wasm" } else { "vm" };
                let this_node = if is_wasm(state) { "wasm" } else { "vm" };
                return Err((
                    StatusCode::CONFLICT,
                    format!(
                        "paused {sandbox_id} was saved by --backend {saved_by} and cannot resume \
                         on --backend {this_node}"
                    ),
                ));
            }
            claim = Some(claimed);
            claim_wasm = meta.wasm;
            match state.paused.lock().remove(sandbox_id) {
                Some(paused) => paused,
                None => {
                    // Paused by another node: its commands come from the
                    // store.
                    if meta.history_off {
                        history::turn_off(sandbox_id);
                    }
                    history::import(sandbox_id, meta.history);
                    PausedSandbox {
                        snapshot: store.snapshot_for(sandbox_id, meta.wasm),
                        descriptor: meta.descriptor,
                        record: meta.record,
                        lifecycle: meta.lifecycle,
                        network: None,
                        network_request: meta.network,
                    }
                }
            }
        }
        None => match state.paused.lock().remove(sandbox_id) {
            Some(paused) => paused,
            None => return Err((StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}"))),
        },
    };
    let give_back = |paused: PausedSandbox| match (&state.store, &claim) {
        (Some(store), Some(claimed)) => store.release(sandbox_id, claimed),
        _ => {
            state.paused.lock().insert(sandbox_id.to_string(), paused);
        }
    };
    if let Some(node) = &state.node {
        let lookup_claim = match (&state.store, &claim) {
            (Some(store), Some(path)) => Some(SnapshotClaim {
                store,
                id: sandbox_id,
                path: path.clone(),
                released: false,
            }),
            _ => None,
        };
        let (returned_paused, ownership) = protected_paused_lookup(
            paused,
            |paused| {
                if state.store.is_none() {
                    state.paused.lock().insert(sandbox_id.to_string(), paused);
                }
            },
            protected_snapshot_lookup(lookup_claim, node.store().sandbox(sandbox_id)),
        )
        .await;
        paused = returned_paused;
        match ownership {
            Ok(Some(record)) => {
                paused.record.owner_id = record.owner_id;
                paused.record.team_id = record.team_id;
            }
            Ok(None) => {
                give_back(paused);
                return Err((
                    StatusCode::NOT_FOUND,
                    "resume ownership record missing".into(),
                ));
            }
            Err(_) => {
                give_back(paused);
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "resume ownership unavailable".into(),
                ));
            }
        }
    }
    // Decided here when this node did not pause it: the description holds
    // the request, and this node decides it as it would a create's.
    let network = match (&paused.network, &paused.network_request) {
        (Some(spec), _) => Some(spec.clone()),
        (None, Some(request)) if state.opts.network => {
            let request = request.clone();
            let lookup_claim = match (&state.store, &claim) {
                (Some(store), Some(path)) => Some(SnapshotClaim {
                    store,
                    id: sandbox_id,
                    path: path.clone(),
                    released: false,
                }),
                _ => None,
            };
            let (returned_paused, decision) = protected_paused_lookup(
                paused,
                |paused| {
                    if state.store.is_none() {
                        state.paused.lock().insert(sandbox_id.to_string(), paused);
                    }
                },
                protected_snapshot_lookup(lookup_claim, request.decide(&state.opts)),
            )
            .await;
            paused = returned_paused;
            match decision {
                Ok(spec) => Some(spec),
                Err(e) => {
                    give_back(paused);
                    return Err((StatusCode::INTERNAL_SERVER_ERROR, e));
                }
            }
        }
        (None, Some(_)) => {
            give_back(paused);
            return Err((
                StatusCode::CONFLICT,
                format!("{sandbox_id} has a network and this node gives sandboxes none"),
            ));
        }
        (None, None) => None,
    };
    let template_id = paused.record.template_id.clone();
    if !state.initrds.read().contains_key(&template_id) {
        adopt_built_one(state, &template_id).await;
    }
    let own = Sizes {
        cpus: paused.record.cpu_count,
        memory_mb: paused.record.memory_mb,
    };
    // Only a size asked for is weighed against this host: one it already
    // had is what it was paused at.
    let size = match resize {
        (None, None) => own,
        (cpus, memory_mb) => match Sizes::requested(cpus, memory_mb, own) {
            Ok(size) => size,
            Err(why) => {
                give_back(paused);
                return Err((StatusCode::BAD_REQUEST, why));
            }
        },
    };
    // At another size it boots, with what a reboot gives a guest; at its own,
    // its memory is restored and has all of that already.
    let fresh = size != own;
    if is_wasm(state) {
        if size.cpus != 1 {
            give_back(paused);
            return Err((
                StatusCode::BAD_REQUEST,
                "a wasm machine has one vCPU; omit cpuCount or set it to 1".into(),
            ));
        }
        if fresh
            && !state
                .initrds
                .read()
                .contains_key(&paused.descriptor.template_id)
        {
            give_back(paused);
            return Err((
                StatusCode::BAD_REQUEST,
                "a sandbox created from a wasm snapshot can only resume at its saved memoryMB"
                    .into(),
            ));
        }
    }
    let (env, files) = if fresh {
        (env_vars::kept(sandbox_id), env_vars::kept_files(sandbox_id))
    } else {
        (BTreeMap::new(), Vec::new())
    };
    let running = match bring_up(
        state,
        sandbox_id,
        &template_id,
        // A process sandbox's snapshot is its directory, which it starts
        // over; a wasm machine's is its memory image.
        ((state.process.is_none() || is_wasm(state)) && !fresh).then_some(&paused.snapshot),
        network,
        &paused.record.volume_mounts,
        paused.record.team_id.as_ref(),
        // The disk it held when it was paused, still claimed for it.
        disks::reattach(state, sandbox_id).as_ref(),
        &env,
        &files,
        &paused.descriptor.envd_access_token,
        Some(size),
    )
    .await
    {
        Ok(running) => running,
        Err(e) => {
            give_back(paused);
            return Err(e);
        }
    };
    match (&state.store, &claim) {
        (Some(store), Some(claimed)) => store.finish_for(sandbox_id, claimed, claim_wasm),
        // A restored wasm machine maps its image; the mapping outlives the
        // name.
        _ if state.process.is_none() || is_wasm(state) => {
            let _ = std::fs::remove_file(&paused.snapshot);
        }
        _ => {}
    }

    let mut descriptor = paused.descriptor;
    descriptor.process_port = running.process_addr.port();
    let mut record = paused.record;
    record.paused = false;
    record.portable = false;
    record.cpu_count = size.cpus;
    record.memory_mb = size.memory_mb;
    record.node_id.clone_from(&state.node_id);
    let lifetime = lifetime_secs
        .unwrap_or(paused.lifecycle.lifetime_secs)
        .min(MAX_TIMEOUT_SECS);
    record.end_at_ms = now_ms() + lifetime * 1000;
    record.descriptor = serde_json::to_value(&descriptor).unwrap_or_default();
    register(
        state,
        slot,
        running,
        descriptor.clone(),
        record,
        paused.lifecycle,
        paused.network_request,
        RegistrationContext {
            event: Some("sandbox-resumed"),
            ..RegistrationContext::default()
        },
    )
    .await?;
    state.metrics.resumes.inc();
    state.metrics.resume_latency.observe(started.elapsed());
    Ok(Some(descriptor))
}

#[derive(Debug, Default, Deserialize)]
struct PauseRequest {
    memory: Option<bool>,
}

/// `POST /sandboxes/{id}/pause`.
/// Return shared paused metadata when a protected store operation is cancelled.
struct SnapshotClaim<'a> {
    store: &'a SnapshotStore,
    id: &'a str,
    path: std::path::PathBuf,
    released: bool,
}
impl SnapshotClaim<'_> {
    fn release(&mut self) -> std::io::Result<()> {
        std::fs::rename(&self.path, self.store.meta(self.id))?;
        self.released = true;
        Ok(())
    }
}
impl Drop for SnapshotClaim<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.store.release(self.id, &self.path);
        }
    }
}

struct LookupRollback<P, F: FnMut(P)> {
    value: Option<P>,
    restore: F,
}
impl<P, F: FnMut(P)> Drop for LookupRollback<P, F> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            (self.restore)(value);
        }
    }
}
async fn protected_paused_lookup<P, T>(
    paused: P,
    restore: impl FnMut(P),
    lookup: impl std::future::Future<Output = T>,
) -> (P, T) {
    let mut rollback = LookupRollback {
        value: Some(paused),
        restore,
    };
    let result = lookup.await;
    (
        rollback
            .value
            .take()
            .expect("paused state retained during lookup"),
        result,
    )
}

// Protect pre-startup ownership/network decisions, before VM startup side effects.
// Completed lookups leave the claim with the caller's existing success/error path.
async fn protected_snapshot_lookup<T>(
    mut claim: Option<SnapshotClaim<'_>>,
    lookup: impl std::future::Future<Output = T>,
) -> T {
    let result = lookup.await;
    if let Some(claim) = claim.as_mut() {
        claim.released = true;
    }
    result
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AdoptOwnerRequest {
    principal_id: ih2_cluster::ownership::OwnerId,
}

async fn adopt_owner_route(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<AdoptOwnerRequest>,
) -> Response {
    use ih2_cluster::ownership::OwnerAdoption;
    if !valid_sandbox_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, "invalid sandbox ID");
    }
    let Some(node) = &state.node else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "clustered owner adoption required",
        );
    };
    if state
        .opts
        .cluster_token
        .as_ref()
        .is_none_or(|token| token.is_empty())
    {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authenticated cluster required",
        );
    }
    let lock = transition_lock(&state, &id);
    let _held = lock.lock().await;
    let running = {
        let live = state.sandboxes.lock();
        if live
            .get(&id)
            .is_some_and(|live| live.pending_registration.is_some())
        {
            return api_error(
                StatusCode::CONFLICT,
                "reconcile registration before adoption",
            );
        }
        live.contains_key(&id)
    };
    let mut claim = if !running {
        match &state.store {
            Some(store) => match store.claim(&id, &state.node_id) {
                Some((path, meta)) => Some((
                    SnapshotClaim {
                        store,
                        id: &id,
                        path,
                        released: false,
                    },
                    meta,
                )),
                None => {
                    return api_error(
                        StatusCode::CONFLICT,
                        "paused sandbox must be available for adoption",
                    )
                }
            },
            None => {
                if !state.paused.lock().contains_key(&id) {
                    return api_error(StatusCode::NOT_FOUND, "sandbox not present on node");
                }
                None
            }
        }
    } else {
        None
    };
    let outcome = node
        .store()
        .adopt_sandbox_owner(&id, &body.principal_id)
        .await;
    let success = matches!(
        outcome,
        Ok(OwnerAdoption::Adopted | OwnerAdoption::AlreadyOwned)
    );
    let mut metadata_error = false;
    if success {
        if let Some(live) = state.sandboxes.lock().get_mut(&id) {
            live.record.owner_id = Some(body.principal_id.clone());
        }
        if let Some(paused) = state.paused.lock().get_mut(&id) {
            paused.record.owner_id = Some(body.principal_id.clone());
        }
        if let Some((claim, meta)) = &mut claim {
            let claimed = &claim.path;
            meta.record.owner_id = Some(body.principal_id.clone());
            let temporary =
                claimed.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
            let written = serde_json::to_vec(meta)
                .map_err(|_| ())
                .and_then(|bytes| write_private(&temporary, &bytes).map_err(|_| ()))
                .and_then(|()| std::fs::rename(&temporary, claimed).map_err(|_| ()));
            if written.is_err() {
                metadata_error = true;
                let _ = std::fs::remove_file(&temporary);
            }
        }
    }
    if let Some((claim, _)) = &mut claim {
        if claim.release().is_err() {
            metadata_error = true;
        }
    }
    if metadata_error {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "ownership committed; paused metadata update failed; retry same adoption",
        );
    }
    match outcome {
        Ok(OwnerAdoption::Adopted | OwnerAdoption::AlreadyOwned) => {
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(OwnerAdoption::OwnerConflict) => {
            api_error(StatusCode::CONFLICT, "existing owner cannot be transferred")
        }
        Ok(OwnerAdoption::PortsPresent) => api_error(
            StatusCode::CONFLICT,
            "remove legacy public-port reservations before adoption",
        ),
        Ok(OwnerAdoption::SandboxMissing) => {
            api_error(StatusCode::NOT_FOUND, "sandbox record missing")
        }
        Err(_) => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "owner adoption store unavailable; outcome may be committed; retry same adoption",
        ),
    }
}

/// `GET /pool`: the warm pool's size and how it has served creates.
async fn pool_route(State(state): State<Arc<AppState>>) -> Response {
    let (ready, handed_out, missed) = state.pool.counts();
    Json(json!({
        "target": state.opts.warm_pool,
        "ready": ready,
        // Creates that took a spare, and creates one would have served had
        // one been ready.
        "handedOut": handed_out,
        "missed": missed,
    }))
    .into_response()
}

/// `POST /sandboxes/{id}/standby`: stop its vCPUs and keep its memory. The
/// next request to it -- a command, a file, a connection to one of its ports
/// -- resumes it, so no route resumes a standby by name.
async fn standby_route(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
) -> Response {
    if state.process.is_some() && !is_wasm(&state) {
        return api_error(
            StatusCode::NOT_IMPLEMENTED,
            "standby requires --backend vm or --backend wasm",
        );
    }
    // Under the sandbox's lock, as a pause is: not halfway through a
    // snapshot or a fork.
    let lock = transition_lock(&state, &sandbox_id);
    let _held = lock.lock().await;
    let vm = state
        .sandboxes
        .lock()
        .get(&sandbox_id)
        .map(|live| Arc::clone(&live.vm));
    let Some(vm) = vm else {
        return api_error(
            StatusCode::NOT_FOUND,
            format!("no running sandbox {sandbox_id}"),
        );
    };
    if vm.in_standby() {
        return Json(standby_status(&vm)).into_response();
    }
    match vm.standby().await {
        Ok(()) => Json(standby_status(&vm)).into_response(),
        Err(e) => api_error(StatusCode::CONFLICT, format!("standby: {e}")),
    }
}

/// `GET /sandboxes/{id}/standby`: whether it is in standby, how often traffic
/// has woken it, and how long the last wake took.
async fn standby_status_route(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
) -> Response {
    let vm = state
        .sandboxes
        .lock()
        .get(&sandbox_id)
        .map(|live| Arc::clone(&live.vm));
    match vm {
        Some(vm) => Json(standby_status(&vm)).into_response(),
        None => api_error(
            StatusCode::NOT_FOUND,
            format!("no running sandbox {sandbox_id}"),
        ),
    }
}

fn standby_status(vm: &AgentVM) -> serde_json::Value {
    let (wakes, last) = vm.standby_wakes();
    let exits: u64 = vm.try_vm().map_or(0, |machine| {
        machine.all_vcpu_stats().iter().map(|s| s.exits()).sum()
    });
    json!({
        "standby": vm.in_standby(),
        "wakes": wakes,
        // Every exit its vCPUs have taken. A guest in standby takes none
        // (0 on --backend wasm, which has no hardware vCPUs).
        "vcpuExits": exits,
        // The vCPUs (or wasm process) being told to run again, not the guest
        // answering.
        "lastWakeMicros": last.as_secs_f64() * 1e6,
    })
}

async fn pause_route(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    body: Option<Json<PauseRequest>>,
) -> Response {
    let memory = body.and_then(|Json(b)| b.memory);
    // A wasm machine pauses as a VM does: its files are in its memory.
    if state.process.is_some() && !is_wasm(&state) {
        if memory == Some(true) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "memory=true (keeping running processes across a pause) requires --backend vm; \
                 with --backend process, pausing stops processes and keeps files",
            );
        }
    } else if memory == Some(false) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "memory=false (a filesystem-only pause) is not available here: a sandbox's \
             filesystem lives in its memory, so a pause always keeps both",
        );
    }
    match pause_sandbox(&state, &sandbox_id, false).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err((status, e)) => api_error(status, e),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ResumeRequest {
    timeout: Option<u64>,
    memory: Option<bool>,
    /// Another size to come back at, booted rather than restored.
    #[serde(rename = "cpuCount")]
    cpu_count: Option<u32>,
    #[serde(rename = "memoryMB")]
    memory_mb: Option<u64>,
}

/// `POST /sandboxes/{id}/resume`: E2B's deprecated route, 15 s by default.
async fn resume_route(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    body: Option<Json<ResumeRequest>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    if state.process.is_some() && !is_wasm(&state) {
        if body.memory == Some(true) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "memory=true (restoring live processes) requires --backend vm or --backend wasm",
            );
        }
    } else if body.memory == Some(false) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "memory=false (resume from disk only) is not available here",
        );
    }
    match resume_sandbox(
        &state,
        &sandbox_id,
        Some(body.timeout.unwrap_or(15)),
        None,
        (body.cpu_count, body.memory_mb),
    )
    .await
    {
        Ok(Some(descriptor)) => (StatusCode::CREATED, Json(descriptor)).into_response(),
        Ok(None) => api_error(
            StatusCode::CONFLICT,
            format!("sandbox {sandbox_id} is already running"),
        ),
        Err((status, e)) => api_error(status, e),
    }
}

/// The size of the placeholder a template guest boots with in its disk slot.
const DISK_SLOT_BYTES: u64 = 1 << 20;

/// The most forks of a sandbox with a disk in one request.
const MAX_DISK_FORKS: u32 = 8;

#[derive(Debug, Default, Deserialize)]
struct ForkRequest {
    timeout: Option<u64>,
    count: Option<u32>,
    /// Another size for the forks, which boot at it rather than carry the
    /// source's memory.
    #[serde(rename = "cpuCount")]
    cpu_count: Option<u32>,
    #[serde(rename = "memoryMB")]
    memory_mb: Option<u64>,
}

/// `POST /sandboxes/{id}/fork`: checkpoint a running sandbox in place and
/// start `count` new ones from that checkpoint.
///
/// The checkpoint is a layered snapshot -- only what the source changed since
/// its template -- so its cost does not grow with the guest's RAM, and every
/// fork maps the template and copies in just those pages. Each fork gets its
/// own ID, token, network gateway (with the source's policy) and a reseeded
/// RNG: a fork that drew the same random numbers as its siblings would be a
/// fork of their secrets too.
///
/// With `cpuCount` or `memoryMB` the forks are another size. A guest's
/// memory cannot be carried to another size, so they boot, with what a
/// reboot keeps: a copy of the disk, volumes, network and variables. Then
/// only a source with a disk is paused, while its disk is copied.
async fn fork_route(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    body: Option<Json<ForkRequest>>,
) -> Response {
    // A wasm machine forks from an image of its memory; a process sandbox
    // has none.
    let wasm = is_wasm(&state);
    if state.process.is_some() && !wasm {
        return api_error(
            StatusCode::NOT_IMPLEMENTED,
            "fork requires --backend vm or --backend wasm (memory snapshots are not available \
             with --backend process)",
        );
    }
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let count = body.count.unwrap_or(1);
    if !(1..=100).contains(&count) {
        return api_error(StatusCode::BAD_REQUEST, "count is between 1 and 100");
    }
    let lifetime_secs = body.timeout.unwrap_or(15).min(MAX_TIMEOUT_SECS);
    if state.templates.read().is_empty() && !wasm {
        return api_error(
            StatusCode::CONFLICT,
            "forking needs sandboxes restored from a template, and this node boots them",
        );
    }
    // With a disk, each fork gets a copy of it, made while the source is
    // paused. Few at a time: the source stays paused for every copy.
    let with_disk = disks::holds_one(&sandbox_id);
    if with_disk && count > MAX_DISK_FORKS {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("a sandbox with a disk forks into at most {MAX_DISK_FORKS} at a time"),
        );
    }
    let fork_ids: Vec<String> = (0..count).map(|_| new_sandbox_id()).collect();

    // A wasm machine's is made in its own directory; see below.
    let mut checkpoint = state.suspend_dir.join(format!(
        "{sandbox_id}-fork-{}.snap",
        uuid::Uuid::new_v4().simple()
    ));
    let (
        template_id,
        descriptor_template_id,
        metadata,
        network,
        source_request,
        volume_mounts,
        creator,
        mut claims,
        size,
        fresh,
    ) = {
        let lock = transition_lock(&state, &sandbox_id);
        let _held = lock.lock().await;
        let source = {
            let sandboxes = state.sandboxes.lock();
            if sandboxes
                .get(&sandbox_id)
                .is_some_and(|live| live.pending_registration.is_some())
            {
                return api_error(
                    StatusCode::CONFLICT,
                    "reconcile registration before forking",
                );
            }
            sandboxes.get(&sandbox_id).map(|live| {
                (
                    Arc::clone(&live.vm),
                    live.record.template_id.clone(),
                    live.descriptor.template_id.clone(),
                    live.record.metadata.clone(),
                    live.network.as_ref().map(|n| NetworkSpec {
                        policy: n.gateway.policy(),
                        proxy: n.gateway.egress_proxy(),
                        tokens: live
                            .network_request
                            .as_ref()
                            .map(|r| r.iam.clone())
                            .unwrap_or_default(),
                    }),
                    live.network_request.clone(),
                    live.record.volume_mounts.clone(),
                    (live.record.owner_id.clone(), live.record.team_id.clone()),
                    Sizes {
                        cpus: live.record.cpu_count,
                        memory_mb: live.record.memory_mb,
                    },
                )
            })
        };
        let Some((
            vm,
            template_id,
            descriptor_template_id,
            metadata,
            network,
            source_request,
            volume_mounts,
            creator,
            size,
        )) = source
        else {
            return if state.paused.lock().contains_key(&sandbox_id) {
                api_error(
                    StatusCode::CONFLICT,
                    format!("sandbox {sandbox_id} is paused; resume it to fork it"),
                )
            } else {
                api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}"))
            };
        };
        let creator = if let Some(node) = &state.node {
            match node.store().sandbox(&sandbox_id).await {
                Ok(Some(record)) => (record.owner_id, record.team_id),
                Ok(None) => return api_error(StatusCode::NOT_FOUND, "fork source record missing"),
                Err(_) => {
                    return api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "fork source ownership unavailable",
                    )
                }
            }
        } else {
            creator
        };
        // Only a size asked for is weighed against this host, as on a resume.
        let fork_size = match (body.cpu_count, body.memory_mb) {
            (None, None) => size,
            (cpus, memory_mb) => match Sizes::requested(cpus, memory_mb, size) {
                Ok(asked) => asked,
                Err(why) => return api_error(StatusCode::BAD_REQUEST, why),
            },
        };
        let fresh = fork_size != size;
        if wasm {
            if fork_size.cpus != 1 {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "a wasm machine has one vCPU; omit cpuCount or set it to 1",
                );
            }
            if fresh && !state.initrds.read().contains_key(&descriptor_template_id) {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "a sandbox created from a wasm snapshot can only fork at its saved memoryMB",
                );
            }
        }
        let started = std::time::Instant::now();
        // A sandbox with a disk booted, so its memory is written whole; and
        // its disk is copied before it runs again, so each copy is the disk
        // that memory describes.
        let booted_size = size != sizes_of(&state, &template_id);
        let copy_state = Arc::clone(&state);
        let (source, ids) = (sandbox_id.clone(), fork_ids.clone());
        let copy_disks = move || {
            let mut claims = Vec::with_capacity(ids.len());
            for id in &ids {
                match disks::fork_for(&copy_state, &source, id) {
                    Ok(claim) => claims.push(Some(claim)),
                    Err(e) => {
                        // The copies already made belong to forks that
                        // will not exist.
                        for claim in claims.drain(..).flatten() {
                            let serial = claim.serial.clone();
                            drop(claim);
                            disks::discard(&copy_state, &serial);
                        }
                        return Err(e);
                    }
                }
            }
            Ok(claims)
        };
        let checkpointed = if let Some(proc_cfg) = state.process.as_ref().filter(|_| wasm) {
            if fresh && !with_disk {
                // Forks of another memoryMB without a disk boot fresh at the
                // requested size: the live source does not need to be saved.
                Ok((0..count).map(|_| None).collect())
            } else {
                // Resized forks boot a fresh kernel against the copied disk;
                // flush dirty page-cache writes before `iu` copies `/dev/wda`.
                if fresh && with_disk {
                    let _ = vm
                        .exec_in_guest(
                            "/bin/sh",
                            &["-c".to_string(), "sync".to_string()],
                            Duration::from_secs(10),
                        )
                        .await;
                }
                // Saved while it runs on; every same-size fork maps the one
                // image. With a disk, `iu` parks the guest and copies `/dev/wda`
                // crash-consistently so each fork (same-size or resized) gets
                // its own copy while the source writes on to its own.
                match process_backend::checkpoint_wasm_machine(
                    proc_cfg,
                    &sandbox_id,
                    &vm,
                    with_disk,
                )
                .await
                {
                    Ok((image, written)) => {
                        tracing::info!("forking wasm machine {sandbox_id}: {written}");
                        // `iu` closes open vsock streams on save, including active
                        // 9P `trans=fd` volume mounts: re-attach them on the live
                        // source before returning.
                        if !volume_mounts.is_empty() {
                            if let Err(e) =
                                volumes::mount(&state, creator.1.as_ref(), &vm, &volume_mounts)
                                    .await
                            {
                                tracing::warn!(
                                    "re-mounting {sandbox_id}'s volumes after wasm fork: {e}"
                                );
                            }
                        }
                        if fresh {
                            // Resized forks boot fresh at `fork_size` and do
                            // not restore the source's memory image.
                            let _ = std::fs::remove_file(&image);
                        } else {
                            checkpoint = image.clone();
                        }
                        if with_disk {
                            let taken = process_backend::checkpoint_disk(&image);
                            let from = taken.clone();
                            let (state, source, ids) =
                                (Arc::clone(&state), sandbox_id.clone(), fork_ids.clone());
                            let claims = tokio::task::spawn_blocking(move || {
                                let mut claims = Vec::with_capacity(ids.len());
                                for id in &ids {
                                    match disks::fork_for_from(&state, &source, id, Some(&from)) {
                                        Ok(claim) => claims.push(Some(claim)),
                                        Err(e) => {
                                            for claim in claims.drain(..).flatten() {
                                                let serial = claim.serial.clone();
                                                drop(claim);
                                                disks::discard(&state, &serial);
                                            }
                                            return Err(ih2_agent::AgentError::Script(e));
                                        }
                                    }
                                }
                                Ok(claims)
                            })
                            .await
                            .unwrap_or_else(|e| {
                                Err(ih2_agent::AgentError::Script(format!(
                                    "copying the disk for the forks: {e}"
                                )))
                            });
                            let _ = std::fs::remove_file(&taken);
                            claims
                        } else {
                            Ok((0..count).map(|_| None).collect())
                        }
                    }
                    Err(e) => Err(ih2_agent::AgentError::Script(e)),
                }
            }
        } else if fresh && with_disk {
            // Forks of another size take none of its memory: the source is
            // paused only while its disk is copied.
            vm.paused_while(copy_disks).await
        } else if fresh {
            // Nor anything else: the source is not even paused.
            Ok((0..count).map(|_| None).collect())
        } else if with_disk {
            let whole = disks::cold_booted(&state, &sandbox_id) || booted_size;
            vm.checkpoint_with(&checkpoint, whole, copy_disks).await
        } else if booted_size {
            // Booted its own size: written whole, as a sandbox with a disk is.
            vm.checkpoint_with(&checkpoint, true, || Ok((0..count).map(|_| None).collect()))
                .await
        } else {
            vm.checkpoint_to(&checkpoint)
                .await
                .map(|()| (0..count).map(|_| None).collect())
        };
        let claims: Vec<Option<disks::Claim>> = match checkpointed {
            Ok(claims) => claims,
            Err(e) => {
                let _ = std::fs::remove_file(&checkpoint);
                return api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("checkpointing {sandbox_id}: {e}"),
                );
            }
        };
        if !fresh {
            state.metrics.checkpoint_latency.observe(started.elapsed());
        }
        (
            template_id,
            descriptor_template_id,
            metadata,
            network,
            source_request,
            volume_mounts,
            creator,
            claims,
            fork_size,
            fresh,
        )
    };

    // A name identifies its original sandbox. Copying it would make legacy
    // lookup ambiguous and conflict with the parent's reserved ownership.
    // Keep other caller metadata on the child, without inheriting its name.
    let mut metadata = metadata;
    metadata.remove("ih.name");

    // Concurrently: each fork is independent, and they are what a caller
    // fanning work out to N agents is waiting on.
    let forks: Vec<_> = fork_ids
        .into_iter()
        .zip(claims.drain(..))
        .map(|(fork_id, claim)| {
            let state = Arc::clone(&state);
            let checkpoint = checkpoint.clone();
            let template_id = template_id.clone();
            let descriptor_template_id = descriptor_template_id.clone();
            let metadata = metadata.clone();
            let network = network.clone();
            let network_request = source_request.clone();
            let volume_mounts = volume_mounts.clone();
            let creator = creator.clone();
            let source_id = sandbox_id.clone();
            async move {
                // A fork that does not come to be gives its copy of the disk
                // back, and the copy is removed (including if capacity is full).
                let serial = claim.as_ref().map(|c| c.serial.clone());
                let abandon = |claim: Option<disks::Claim>, state: &Arc<AppState>| {
                    drop(claim);
                    if let Some(serial) = &serial {
                        disks::discard(state, serial);
                    }
                };
                let slot = match reserve(&state, create_park(&state), size.cpus).await {
                    Ok(slot) => slot,
                    Err(e) => {
                        abandon(claim, &state);
                        return Err((StatusCode::SERVICE_UNAVAILABLE, e));
                    }
                };
                let access_token = new_access_token();
                // Of another size it boots, with what a reboot of its source
                // would be given; otherwise its memory has all of that.
                let (env, files) = if fresh {
                    (env_vars::kept(&source_id), env_vars::kept_files(&source_id))
                } else {
                    (BTreeMap::new(), Vec::new())
                };
                let running = match bring_up(
                    &state,
                    &fork_id,
                    &template_id,
                    (!fresh).then_some(checkpoint.as_path()),
                    network,
                    &volume_mounts,
                    creator.1.as_ref(),
                    claim.as_ref(),
                    &env,
                    &files,
                    &access_token,
                    Some(size),
                )
                .await
                {
                    Ok(running) => running,
                    Err(e) => {
                        abandon(claim, &state);
                        return Err(e);
                    }
                };
                let started_at_ms = now_ms();
                let descriptor = SandboxResponse {
                    template_id: descriptor_template_id,
                    sandbox_id: fork_id.clone(),
                    client_id: fork_id.clone(),
                    envd_version: ENVD_VERSION.to_string(),
                    process_port: running.process_addr.port(),
                    envd_host: format!("{ENVD_PORT}-{fork_id}"),
                    proxy_port: state.opts.proxy_port,
                    envd_access_token: access_token,
                };
                // Its source's size, or the one asked for; whatever its template's is.
                let sizes = size;
                let record = SandboxRecord {
                    owner_id: creator.0,
                    team_id: creator.1,
                    sandbox_id: fork_id,
                    node_id: state
                        .node
                        .as_ref()
                        .map_or_else(|| "local".to_string(), |n| n.id().to_string()),
                    template_id,
                    started_at_ms,
                    end_at_ms: started_at_ms + lifetime_secs * 1000,
                    cpu_count: sizes.cpus,
                    memory_mb: sizes.memory_mb,
                    metadata,
                    envd_version: ENVD_VERSION.to_string(),
                    descriptor: serde_json::to_value(&descriptor).unwrap_or_default(),
                    paused: false,
                    portable: false,
                    volume_mounts: volume_mounts.clone(),
                    wasm: is_wasm(&state),
                };
                let lifecycle = Lifecycle {
                    lifetime_secs,
                    ..Lifecycle::default()
                };
                if let Err(e) = register(
                    &state,
                    slot,
                    running,
                    descriptor.clone(),
                    record,
                    lifecycle,
                    network_request,
                    RegistrationContext::default(),
                )
                .await
                {
                    abandon(claim, &state);
                    return Err(e);
                }
                // The fork exists; its end gives the disk back.
                if let Some(claim) = claim {
                    claim.keep();
                }
                env_vars::inherit(&source_id, &descriptor.sandbox_id);
                history::inherit_off(&source_id, &descriptor.sandbox_id);
                Ok::<_, (StatusCode, String)>(descriptor)
            }
        })
        .map(tokio::spawn)
        .collect();
    let mut results = Vec::with_capacity(forks.len());
    for fork in forks {
        results.push(fork.await.unwrap_or_else(|e| {
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("the fork's task failed: {e}"),
            ))
        }));
    }
    // Every fork has copied what it needed out of the checkpoint by now.
    let _ = std::fs::remove_file(&checkpoint);

    let results: Vec<_> = results
        .into_iter()
        .map(|result| match result {
            Ok(descriptor) => {
                state.metrics.forks_ok.inc();
                json!({ "sandbox": descriptor })
            }
            Err((status, message)) => {
                state.metrics.forks_failed.inc();
                json!({ "error": { "code": status.as_u16(), "message": message } })
            }
        })
        .collect();
    (StatusCode::CREATED, Json(results)).into_response()
}

/// What the node's proxy port demands of a new connection: the cluster
/// token's authentication line when the node has a token, unless `--proxy-open`.
/// Otherwise a line is accepted and dropped, so a control plane that sends one
/// anyway (it has the token; this node was started without) still works.
fn proxy_preamble_policy(opts: &Options) -> sandbox_proxy::PreamblePolicy {
    match opts.cluster_token.as_deref() {
        Some(token) if !token.is_empty() && !opts.proxy_open => {
            sandbox_proxy::PreamblePolicy::Require(Arc::new(sandbox_proxy::PreambleVerifier::new(
                token,
            )))
        }
        _ => sandbox_proxy::PreamblePolicy::Strip,
    }
}

/// The proxy's view of this node's sandboxes: a paused one that resumes on
/// traffic is brought back by the request that wants it, and every request
/// is counted against its sandbox for as long as it is in flight.
struct ResumingRoutes {
    state: Arc<AppState>,
    /// Made once: its verifier remembers the nonces it has accepted, so a
    /// fresh one per connection would let any captured line be replayed.
    preamble: sandbox_proxy::PreamblePolicy,
}

impl ResumingRoutes {
    /// The route and an in-flight guard for a sandbox that is running now.
    ///
    /// Counted under the same lock a pause removes the sandbox under, so a
    /// pause either sees this request or this request sees no sandbox --
    /// and then waits for the pause and resumes it.
    async fn running(
        &self,
        sandbox: &str,
        port: u16,
    ) -> Option<(std::net::SocketAddr, sandbox_proxy::InFlight)> {
        use sandbox_proxy::SandboxRoutes;
        let guard = {
            let sandboxes = self.state.sandboxes.lock();
            let live = sandboxes.get(sandbox)?;
            ActivityGuard::enter(&live.activity)
        };
        let addr = match self.state.routes.resolve(sandbox, port).await {
            Some(addr) => addr,
            // Any port but envd's: the sandbox's own, carried into it.
            None if port != sandbox_proxy::ENVD_PORT => {
                forwards::listen(&self.state, sandbox, port).await?
            }
            None => return None,
        };
        Some((addr, sandbox_proxy::InFlight::new(guard)))
    }
}

#[async_trait::async_trait]
impl sandbox_proxy::SandboxRoutes for ResumingRoutes {
    fn preamble_policy(&self) -> sandbox_proxy::PreamblePolicy {
        self.preamble.clone()
    }

    async fn resolve(&self, sandbox: &str, port: u16) -> Option<std::net::SocketAddr> {
        self.open(sandbox, port).await.map(|(addr, _)| addr)
    }

    async fn open(
        &self,
        sandbox: &str,
        port: u16,
    ) -> Option<(std::net::SocketAddr, sandbox_proxy::InFlight)> {
        tracing::debug!("proxy: request for {sandbox} port {port}");
        // A machine's port, when it was published to be routed here.
        if let Some(addr) = machines::ports::proxied(&self.state, sandbox, port) {
            return Some((addr, sandbox_proxy::InFlight::none()));
        }
        if let Some(open) = self.running(sandbox, port).await {
            return Some(open);
        }
        // Neither running nor paused can also mean "between the two": a
        // pause takes the sandbox out of one map before it is in the other,
        // and a request arriving then would be refused as unknown -- which
        // is how the first command to a sandbox evicted as it was created
        // failed. The pause holds the sandbox's transition lock throughout,
        // so wait for it and look again. Only a lock that already exists:
        // creating one per unknown name would let any request grow the
        // table.
        let transition = self.state.transitions.lock().get(sandbox).cloned();
        if let Some(transition) = transition {
            drop(transition.lock().await);
            if let Some(open) = self.running(sandbox, port).await {
                return Some(open);
            }
        }
        let known = self
            .state
            .paused
            .lock()
            .get(sandbox)
            .map(|p| p.lifecycle.auto_resume);
        let wakes = known.unwrap_or_else(|| {
            self.state
                .store
                .as_ref()
                .and_then(|store| store.peek(sandbox))
                .is_some_and(|meta| meta.lifecycle.auto_resume && meta.wasm == is_wasm(&self.state))
        });
        if !wakes {
            tracing::debug!("proxy: {sandbox} is neither running nor paused to wake");
            return None;
        }
        tracing::debug!("proxy: a request for paused {sandbox}; resuming it");
        // Parked, not refused, while the node is full: the request waits for
        // a slot as long as a sandbox may take to become ready.
        match resume_sandbox(
            &self.state,
            sandbox,
            None,
            Some(self.state.opts.ready_timeout),
            (None, None),
        )
        .await
        {
            Ok(_) => {
                self.state.metrics.auto_resumes.inc();
                self.running(sandbox, port).await
            }
            Err((_, e)) => {
                tracing::warn!("auto-resuming {sandbox} for a request: {e}");
                None
            }
        }
    }
}

/// How a running sandbox is being used, as the proxy sees it.
struct Activity {
    /// Requests to it in flight now, streamed responses included.
    in_flight: std::sync::atomic::AtomicUsize,
    /// When a request to it last began or ended.
    last_active_ms: std::sync::atomic::AtomicU64,
}

impl Activity {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            last_active_ms: std::sync::atomic::AtomicU64::new(now_ms()),
        })
    }

    fn busy(&self) -> bool {
        self.in_flight.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    fn last_active_ms(&self) -> u64 {
        self.last_active_ms
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// One request in flight; its drop is the request's end.
struct ActivityGuard(Arc<Activity>);

impl ActivityGuard {
    fn enter(activity: &Arc<Activity>) -> Self {
        use std::sync::atomic::Ordering;
        activity.in_flight.fetch_add(1, Ordering::SeqCst);
        activity.last_active_ms.store(now_ms(), Ordering::SeqCst);
        Self(Arc::clone(activity))
    }
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.0.last_active_ms.store(now_ms(), Ordering::SeqCst);
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The credentials a sandbox's gateway presents for its own `git`: the
/// node's, with `--git-credential-in-sandbox`, and a team's, with
/// `--team-git-credential`, which a team's sandboxes try first.
#[derive(Default)]
struct HostGit {
    node: Option<Arc<ih2_net::host_credentials::HostCredentials>>,
    teams:
        BTreeMap<ih2_cluster::ownership::TeamId, Arc<ih2_net::host_credentials::HostCredentials>>,
}

impl HostGit {
    fn build(
        share_node: bool,
        node_credentials: &[git_repos::Credential],
        team_credentials: &[(ih2_cluster::ownership::TeamId, git_repos::Credential)],
    ) -> Result<Self, String> {
        use ih2_net::host_credentials::HostCredentials;
        let node = if share_node {
            let mut all = HostCredentials::default();
            for credential in node_credentials {
                credential.add_to(&mut all)?;
            }
            if all.is_empty() {
                return Err("--git-credential-in-sandbox needs a --git-credential".into());
            }
            Some(Arc::new(all))
        } else {
            None
        };
        let mut teams = BTreeMap::new();
        for (team, _) in team_credentials {
            if teams.contains_key(team) {
                continue;
            }
            let mut all = HostCredentials::default();
            for (owner, credential) in team_credentials {
                if owner == team {
                    credential.add_to(&mut all)?;
                }
            }
            // Then the node's, for what the team has none of its own.
            if share_node {
                for credential in node_credentials {
                    credential.add_to(&mut all)?;
                }
            }
            teams.insert(team.clone(), Arc::new(all));
        }
        Ok(Self { node, teams })
    }

    /// What a sandbox of `team` is given, if anything.
    fn for_team(
        &self,
        team: Option<&ih2_cluster::ownership::TeamId>,
    ) -> Option<Arc<ih2_net::host_credentials::HostCredentials>> {
        team.and_then(|t| self.teams.get(t))
            .or(self.node.as_ref())
            .cloned()
    }
}

/// Which private sandbox networks a gateway routes to.
#[derive(Clone, Copy)]
enum PrivateNetworks<'a> {
    /// None: a machine is not a sandbox the networks know.
    Neither,
    /// This node's, then the cluster's, which reach back into this VM.
    LocalAndCluster(&'a Arc<AgentVM>),
    /// Same as [`Self::LocalAndCluster`] when the gateway starts before its
    /// [`AgentVM`] exists (`--backend wasm` binding `net.sock` before launch).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    LocalAndClusterDeferred(&'a WasmVmSlot),
}

/// A sandbox's gateway, configured from its network spec and this node:
/// policy, shields, secrets, Git credentials, egress proxy and workload
/// tokens, and the private networks it may reach.
fn build_gateway(
    state: &Arc<AppState>,
    sandbox_id: &str,
    private: PrivateNetworks<'_>,
    spec: NetworkSpec,
    team: Option<&ih2_cluster::ownership::TeamId>,
) -> Result<Gateway, String> {
    let mut builder = Gateway::builder(spec.policy).config(GatewayConfig::default());
    if !matches!(private, PrivateNetworks::Neither) {
        // This node's own networks (no cluster or mTLS needed) are always
        // installed when the sandbox has a network at all: membership can
        // be granted or revoked after boot through `/networks`, and the
        // gateway must already hold a handle to look it up live, not just
        // for sandboxes that happen to have joined one at this moment.
        let local: Arc<dyn ih2_net::gateway::PrivateNetwork> =
            Arc::new(local_network::LocalNetwork::new(
                Arc::clone(&state.local_networks),
                state,
                sandbox_id.to_string(),
            ));
        let cluster = match private {
            PrivateNetworks::LocalAndCluster(vm) => {
                private_source::for_gateway(state, sandbox_id, vm)
                    .map_err(|_| "configuring private gateway failed".to_string())?
            }
            PrivateNetworks::LocalAndClusterDeferred(slot) => {
                private_source::for_gateway_deferred(state, sandbox_id, Arc::clone(slot))
                    .map_err(|_| "configuring private gateway failed".to_string())?
            }
            PrivateNetworks::Neither => None,
        };
        builder = builder.private_network(match cluster {
            // Cross-node (cluster) membership layers on top of same-node
            // membership; neither path's `owns_*` claims the other's names
            // or addresses, so trying local first and falling back is safe.
            Some(cluster) => Arc::new(LocalThenCluster { local, cluster }),
            None => local,
        });
    }

    if let Some(authority) = &state.authority {
        builder = builder.intercept_with(Arc::clone(authority));
    }
    for root in &state.upstream_roots {
        builder = builder.upstream_root(root.clone());
    }
    #[cfg(test)]
    if let Some(resolver) = &state.resolver {
        builder = builder.resolver(Arc::clone(resolver));
    }
    let gateway = builder
        .build()
        .map_err(|e| format!("starting the gateway: {e}"))?;
    let handle = gateway.handle();
    // Asked on every question and connection, so a shield loaded later
    // covers this sandbox without anything being rebuilt.
    handle.set_shield(Some(Arc::new(shields::GatewayShield {
        live: Arc::clone(&state.shields.live),
        sandbox: sandbox_id.to_string(),
    })));
    if let Some(scopes) = &state.secret_scopes {
        handle
            .set_secret_store(scopes.get(sandbox_id))
            .map_err(|_| "configuring sandbox secret scope failed".to_string())?;
    }
    if let Some(credentials) = state.host_git.for_team(team) {
        handle
            .set_host_credentials(Some(credentials))
            .map_err(|e| format!("giving the gateway its Git credentials: {e}"))?;
    }
    handle.set_egress_proxy(spec.proxy);
    // Workload tokens, minted here per request for the names this sandbox
    // registered: the guest's request carries a placeholder, and the token
    // exists only on the way out.
    if let (Some(identity), false) = (&state.identity, spec.tokens.is_empty()) {
        let identity = Arc::clone(identity);
        let tokens = spec.tokens;
        let sandbox = sandbox_id.to_string();
        handle.set_token_source(Some(Arc::new(move |name: &str| {
            let token = tokens.get(name)?;
            match identity.mint(&sandbox, &token.audience) {
                Ok(jwt) => Some(jwt),
                Err(e) => {
                    tracing::warn!("minting {name} for {sandbox}: {e}");
                    None
                }
            }
        })));
    }

    Ok(gateway)
}

/// Put a gateway behind a sandbox's NIC, and point the guest at it.
async fn start_network(
    state: &Arc<AppState>,
    sandbox_id: &str,
    vm: &Arc<AgentVM>,
    device: Arc<parking_lot::Mutex<ih2_core::devices::virtio_net_mmio::VirtioNetMmio>>,
    spec: NetworkSpec,
    configure_guest: bool,
    // Whether it may join private sandbox networks. A machine is not a
    // sandbox the cluster knows, so it does not.
    private: bool,
    // Whose sandbox it is, for the Git credentials its own `git` is given.
    team: Option<&ih2_cluster::ownership::TeamId>,
) -> Result<LiveNetwork, String> {
    let private = if private {
        PrivateNetworks::LocalAndCluster(vm)
    } else {
        PrivateNetworks::Neither
    };
    let gateway = build_gateway(state, sandbox_id, private, spec, team)?;
    let handle = gateway.handle();

    // `allow_all` on the bridge because the gateway is the enforcement point:
    // it sees the guest's ARP, which a frame-level policy refuses by design,
    // and it decides every connection with more than a frame to go on.
    let bridge = ih2_net::bridge::Bridge::new(
        device,
        gateway,
        None,
        ih2_net::egress::EgressPolicy::allow_all(),
    );
    let bridge = tokio::spawn(async move {
        if let Err(e) = bridge.run(Duration::from_millis(1)).await {
            tracing::warn!("sandbox network bridge stopped: {e}");
        }
    });

    // A restored guest was configured once, in its template.
    if configure_guest {
        if let Err(e) = configure_guest_network(vm, handle.ca_pem().as_deref()).await {
            bridge.abort();
            return Err(e);
        }
    }

    Ok(LiveNetwork {
        gateway: handle,
        bridge,
    })
}

/// Put a gateway at the far end of a wasm machine's network link: a Unix
/// socket in the launch's `run_dir`, bound now so that `iu --net` (started
/// next) connects at once, and the guest's DHCP at boot is answered. Returns
/// the socket to give `iu`, its gateway handle, its wake slot, and (when
/// `private` is `true`, for sandboxes) the deferred VM slot that `bring_up`
/// populates once `WasmGuest::start` returns the [`AgentVM`] so both
/// node-local `/networks` and mTLS cluster private networks work.
type WasmWakeSlot = Arc<std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>>;
type WasmVmSlot = Arc<std::sync::OnceLock<std::sync::Weak<AgentVM>>>;

#[cfg(target_os = "linux")]
struct WasmNetSocketCleanup {
    socket: std::path::PathBuf,
    run_dir: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for WasmNetSocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_dir(&self.run_dir);
    }
}

#[cfg(target_os = "linux")]
fn start_wasm_network(
    state: &Arc<AppState>,
    run_dir: &std::path::Path,
    sandbox_id: &str,
    spec: NetworkSpec,
    private: bool,
    team: Option<&ih2_cluster::ownership::TeamId>,
) -> Result<
    (
        std::path::PathBuf,
        LiveNetwork,
        WasmWakeSlot,
        Option<WasmVmSlot>,
    ),
    String,
> {
    process_backend::make_owner_only_dir(run_dir)?;
    let socket = run_dir.join("net.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).map_err(|e| {
        let _ = std::fs::remove_dir(run_dir);
        format!(
            "binding the sandbox's network socket {}: {e}",
            socket.display()
        )
    })?;
    let vm_slot = private.then(|| Arc::new(std::sync::OnceLock::new()));
    let private_nets = match &vm_slot {
        Some(slot) => PrivateNetworks::LocalAndClusterDeferred(slot),
        None => PrivateNetworks::Neither,
    };
    let gateway = match build_gateway(state, sandbox_id, private_nets, spec, team) {
        Ok(gateway) => gateway,
        Err(e) => {
            drop(listener);
            let _ = std::fs::remove_file(&socket);
            let _ = std::fs::remove_dir(run_dir);
            return Err(e);
        }
    };
    let handle = gateway.handle();
    let id = sandbox_id.to_string();
    let cleanup = WasmNetSocketCleanup {
        socket: socket.clone(),
        run_dir: run_dir.to_path_buf(),
    };
    let wake_slot: WasmWakeSlot = Arc::new(std::sync::OnceLock::new());
    let wake_for_carrier = Arc::clone(&wake_slot);
    let carrier = tokio::spawn(async move {
        let _cleanup = cleanup;
        // One link: the machine's. Nothing else is accepted on it.
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                tracing::warn!("{id}: accepting the wasm machine's network link: {e}");
                return;
            }
        };
        drop(listener);
        match ih2_net::stream_link::carry_with_wake(stream, &gateway, move || {
            if let Some(wake) = wake_for_carrier.get() {
                wake();
            }
        })
        .await
        {
            Ok(stats) => tracing::debug!("{id}: network link closed: {stats:?}"),
            Err(e) => tracing::warn!("{id}: network link stopped: {e}"),
        }
    });
    Ok((
        socket,
        LiveNetwork {
            gateway: handle,
            bridge: carrier,
        },
        wake_slot,
        vm_slot,
    ))
}

#[cfg(not(target_os = "linux"))]
fn start_wasm_network(
    _state: &Arc<AppState>,
    _run_dir: &std::path::Path,
    _sandbox_id: &str,
    _spec: NetworkSpec,
    _private: bool,
    _team: Option<&ih2_cluster::ownership::TeamId>,
) -> Result<
    (
        std::path::PathBuf,
        LiveNetwork,
        WasmWakeSlot,
        Option<WasmVmSlot>,
    ),
    String,
> {
    Err("--backend wasm requires Linux".to_string())
}

/// Attach a sandbox's real [`Gateway`] to a warm wasm spare's pre-accepted
/// `net.sock` stream.
#[cfg(target_os = "linux")]
fn attach_wasm_spare_network(
    state: &Arc<AppState>,
    spare_net: pool::WasmSpareNet,
    sandbox_id: &str,
    vm: &Arc<AgentVM>,
    spec: NetworkSpec,
    team: Option<&ih2_cluster::ownership::TeamId>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<LiveNetwork, String> {
    let gateway = build_gateway(
        state,
        sandbox_id,
        PrivateNetworks::LocalAndCluster(vm),
        spec,
        team,
    )?;
    let (stream, socket, run_dir) = spare_net
        .into_parts()
        .ok_or_else(|| "wasm spare network stream already taken".to_string())?;
    let handle = gateway.handle();
    let id = sandbox_id.to_string();
    let cleanup = WasmNetSocketCleanup { socket, run_dir };
    let carrier = tokio::spawn(async move {
        let _cleanup = cleanup;
        match ih2_net::stream_link::carry_with_wake(stream, &gateway, move || {
            if let Some(wake) = &waker {
                wake();
            }
        })
        .await
        {
            Ok(stats) => tracing::debug!("{id}: network link closed: {stats:?}"),
            Err(e) => tracing::warn!("{id}: network link stopped: {e}"),
        }
    });
    Ok(LiveNetwork {
        gateway: handle,
        bridge: carrier,
    })
}

#[cfg(not(target_os = "linux"))]
fn attach_wasm_spare_network(
    _state: &Arc<AppState>,
    _spare_net: pool::WasmSpareNet,
    _sandbox_id: &str,
    _vm: &Arc<AgentVM>,
    _spec: NetworkSpec,
    _team: Option<&ih2_cluster::ownership::TeamId>,
    _waker: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<LiveNetwork, String> {
    Err("--backend wasm requires Linux".to_string())
}

/// Temporary deny-all gateway used once while pre-warming a wasm base template
/// on a `--network` node: answers the guest's DHCP at boot so `eth0` is
/// configured inside the saved template image while allowing zero egress.
#[cfg(target_os = "linux")]
fn start_wasm_template_network(
    run_dir: &std::path::Path,
) -> Result<(std::path::PathBuf, tokio::task::JoinHandle<()>), String> {
    struct NetSocketCleanup {
        socket: std::path::PathBuf,
        run_dir: std::path::PathBuf,
    }
    impl Drop for NetSocketCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
            let _ = std::fs::remove_dir(&self.run_dir);
        }
    }

    process_backend::make_owner_only_dir(run_dir)?;
    let socket = run_dir.join("net.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).map_err(|e| {
        let _ = std::fs::remove_dir(run_dir);
        format!(
            "binding the template's network socket {}: {e}",
            socket.display()
        )
    })?;
    let policy = NetworkPolicy::from_e2b(Some(false), &[], &[], &[], Verdict::Deny)
        .map_err(|e| e.to_string())?;
    let gateway = match Gateway::builder(policy)
        .config(GatewayConfig::default())
        .build()
    {
        Ok(gateway) => gateway,
        Err(e) => {
            drop(listener);
            let _ = std::fs::remove_file(&socket);
            let _ = std::fs::remove_dir(run_dir);
            return Err(format!("starting template gateway: {e}"));
        }
    };
    let cleanup = NetSocketCleanup {
        socket: socket.clone(),
        run_dir: run_dir.to_path_buf(),
    };
    let carrier = tokio::spawn(async move {
        let _cleanup = cleanup;
        if let Ok((stream, _)) = listener.accept().await {
            drop(listener);
            let _ = ih2_net::stream_link::carry(stream, &gateway).await;
        }
    });
    Ok((socket, carrier))
}

#[cfg(not(target_os = "linux"))]
fn start_wasm_template_network(
    _run_dir: &std::path::Path,
) -> Result<(std::path::PathBuf, tokio::task::JoinHandle<()>), String> {
    Err("--backend wasm requires Linux".to_string())
}

/// Wait for a wasm machine's own DHCP client to configure `eth0` from its
/// gateway, and give the guest the gateway's CA when it intercepts. Uses
/// `/proc/net/route` and guest-agent file operations rather than `/bin/sh` so
/// shell-free / distroless OCI images work on `--network` nodes too.
async fn configure_wasm_guest_network(vm: &AgentVM, ca: Option<&str>) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(bytes) = vm
            .read_file_in_guest("/proc/net/route", 64 * 1024, Duration::from_secs(5))
            .await
        {
            let text = String::from_utf8_lossy(&bytes);
            if text
                .lines()
                .skip(1)
                .any(|line| line.starts_with("eth0\t") || line.starts_with("eth0 "))
            {
                break;
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(
                "the guest's eth0 had no address from its gateway's DHCP within 10 s".to_string(),
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if let Some(ca) = ca {
        let _ = vm
            .make_dir_in_guest(
                "/etc/ssl/certs",
                true,
                None,
                Some(0o755),
                Duration::from_secs(10),
            )
            .await;
        let mut bundle = vm
            .read_file_in_guest(
                "/etc/ssl/certs/ca-certificates.crt",
                8 << 20,
                Duration::from_secs(10),
            )
            .await
            .unwrap_or_default();
        // Idempotent for persistent machines that boot repeatedly against the
        // same root disk: skip if this CA is already present in the bundle.
        let already = crate::guest_setup::ca_marker(ca)
            .is_some_and(|marker| String::from_utf8_lossy(&bundle).contains(marker));
        if !already {
            if !bundle.is_empty() && !bundle.ends_with(b"\n") {
                bundle.push(b'\n');
            }
            bundle.extend_from_slice(ca.as_bytes());
            vm.write_file_in_guest(
                "/etc/ssl/certs/ca-certificates.crt",
                bundle,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| format!("installing gateway CA in wasm guest: {e}"))?;
        }
    }
    Ok(())
}

/// Tries this node's own [`local_network::LocalNetwork`] first and falls
/// back to the cluster's cross-node private networking: the two claim
/// disjoint names and addresses (this node's own `/16` versus the
/// cluster's), so there is nothing for them to disagree about.
struct LocalThenCluster {
    local: Arc<dyn ih2_net::gateway::PrivateNetwork>,
    cluster: Arc<dyn ih2_net::gateway::PrivateNetwork>,
}

#[async_trait::async_trait]
impl ih2_net::gateway::PrivateNetwork for LocalThenCluster {
    fn owns_name(&self, name: &str) -> bool {
        self.local.owns_name(name) || self.cluster.owns_name(name)
    }

    fn owns_address(&self, address: std::net::IpAddr) -> bool {
        self.local.owns_address(address) || self.cluster.owns_address(address)
    }

    async fn resolve(&self, name: &str) -> std::io::Result<Vec<std::net::IpAddr>> {
        if self.local.owns_name(name) {
            self.local.resolve(name).await
        } else {
            self.cluster.resolve(name).await
        }
    }

    async fn dial(
        &self,
        destination: std::net::SocketAddr,
    ) -> std::io::Result<Box<dyn ih2_net::gateway::Upstream>> {
        if self.local.owns_address(destination.ip()) {
            self.local.dial(destination).await
        } else {
            self.cluster.dial(destination).await
        }
    }

    async fn dial_udp(
        &self,
        destination: std::net::SocketAddr,
    ) -> std::io::Result<Box<dyn ih2_net::gateway::Upstream>> {
        if self.local.owns_address(destination.ip()) {
            self.local.dial_udp(destination).await
        } else {
            self.cluster.dial_udp(destination).await
        }
    }
}

/// Point a guest at its gateway's resolver and make it trust the egress CA.
///
/// The kernel wrote the nameserver to /proc/net/pnp, in resolv.conf's own
/// format. The CA goes where OpenSSL, curl and Python's ssl look by default,
/// so injection works for a client that was not told about it. `mkdir -p
/// /etc` because a minimal initramfs need not have one -- the reference
/// image here did not, which is how this was found.
async fn configure_guest_network(vm: &AgentVM, ca: Option<&str>) -> Result<(), String> {
    let mut script = String::from("mkdir -p /etc && ln -sf /proc/net/pnp /etc/resolv.conf");
    if let Some(ca) = ca {
        script.push_str(&format!(
            " && mkdir -p /etc/ssl/certs && printf '%s' '{ca}' >> /etc/ssl/certs/ca-certificates.crt"
        ));
    }
    let setup = match vm
        .exec_in_guest(
            "/bin/sh",
            &["-c".to_string(), script],
            Duration::from_secs(10),
        )
        .await
    {
        Ok(setup) => setup,
        // A guest whose agent is its init links resolv.conf itself, which
        // leaves the CA, and that goes in through the agent's file writes.
        Err(e) if guest_has_no_shell(&e.to_string()) => {
            return match ca {
                Some(ca) => append_ca_without_shell(vm, ca).await,
                None => Ok(()),
            };
        }
        Err(e) => return Err(format!("configuring the guest's network: {e}")),
    };
    if setup.exit_code != Some(0) {
        return Err(format!(
            "configuring the guest's network exited {:?}: {}",
            setup.exit_code, setup.stderr
        ));
    }
    Ok(())
}

/// The vsock CID and NIC MAC every template-restored sandbox has: the
/// template's. Only this VM's own devices ever see them.
const TEMPLATE_CID: u64 = GUEST_CID_BASE;
const TEMPLATE_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x00, 0x00, 0x01];

/// How long a template's guest may take to boot and answer.
const TEMPLATE_BOOT_TIMEOUT: Duration = Duration::from_secs(120);

/// A booted, configured guest written to disk, that sandboxes are restored
/// from instead of booting.
struct Template {
    dir: std::path::PathBuf,
    snapshot: std::path::PathBuf,
    /// Deleted with this process. Not when it lives in a snapshot store,
    /// where other nodes -- and paused sandboxes -- depend on it.
    owned: bool,
    /// The guest pages a sandbox restored from this touches before it first
    /// answers, as guest-physical (address, length) ranges: prefaulted into
    /// every restore, so the guest does not take an exit for each. Empty
    /// unless `--prefault`, or when it could not be measured.
    working_set: Vec<(u64, u64)>,
}

impl Drop for Template {
    fn drop(&mut self) {
        if self.owned {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// What a template is a function of, as a name: every input that changes
/// the guest it holds. Nodes that agree on it can share one template, and
/// only then can a snapshot layered over it resume on either.
// Preserve historical MMIO keys; PCI must stay distinct even when both
// transports use the same guest command line.
fn append_template_transport(config: &mut String, transport: GuestTransport) {
    if transport == GuestTransport::Pci {
        config.push_str("\0guest-transport=pci");
    }
}

fn template_key(opts: &Options, authority: Option<&Authority>) -> Result<String, String> {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    for path in [&opts.kernel, &opts.initrd] {
        let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    let mut config = format!(
        "{}\0{}\0{}\0{}\0{}",
        guest_cmdline(opts.network, opts.guest_transport),
        opts.memory_mb,
        opts.cpu_cores,
        opts.network,
        authority.map_or("", Authority::ca_pem)
    );
    append_template_transport(&mut config, opts.guest_transport);
    // A guest that booted with a disk slot is not one that booted without.
    if opts.disk_slot {
        config.push_str("\0disk-slot");
    }
    hash.update(config.as_bytes());
    Ok(hash
        .finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// The template in `store` for this configuration: found if some node made
/// it already, else made here and published -- into a scratch directory,
/// then renamed into place, so another node never sees half of one. If two
/// nodes race, the first rename wins and the other uses its template.
async fn shared_template(
    opts: &Options,
    authority: Option<&Authority>,
    store: &SnapshotStore,
) -> Result<Template, String> {
    let key = template_key(opts, authority)?;
    let templates = store.dir.join("templates");
    std::fs::create_dir_all(&templates).map_err(|e| format!("{}: {e}", templates.display()))?;
    let dir = templates.join(&key);
    let found = |dir: std::path::PathBuf| Template {
        snapshot: dir.join("template.snap"),
        dir,
        owned: false,
        working_set: Vec::new(),
    };
    if dir.join("template.snap").exists() {
        tracing::info!("using the shared template {key}");
        return Ok(found(dir));
    }
    let scratch = templates.join(format!(".{key}.{}", uuid::Uuid::new_v4().simple()));
    // A few attempts, looking between them for one another node published:
    // two nodes booting templates at once on one busy host have been seen
    // to leave one guest unanswering past the ready timeout.
    let mut attempt = 1;
    let mut built = loop {
        match build_template(opts, authority, scratch.clone()).await {
            Ok(built) => break built,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&scratch);
                if dir.join("template.snap").exists() {
                    tracing::info!("building template {key} failed ({e}); another node's is there");
                    return Ok(found(dir));
                }
                if attempt == 3 {
                    return Err(e);
                }
                tracing::warn!("building template {key}, attempt {attempt}: {e}; again");
                attempt += 1;
            }
        }
    };
    built.owned = false;
    match std::fs::rename(&scratch, &dir) {
        Ok(()) => {
            tracing::info!("published the shared template {key}");
            Ok(Template {
                snapshot: dir.join("template.snap"),
                dir,
                owned: false,
                working_set: std::mem::take(&mut built.working_set),
            })
        }
        Err(_) if dir.join("template.snap").exists() => {
            let _ = std::fs::remove_dir_all(&scratch);
            tracing::info!("another node published template {key} first; using theirs");
            Ok(found(dir))
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&scratch);
            Err(format!("publishing template {key}: {e}"))
        }
    }
}

/// `GET /templates`: the templates this node offers, in E2B's `Template`
/// shape as far as it applies -- what each is, and whether its sandboxes are
/// restored from a snapshot or booted.
async fn list_templates(State(state): State<Arc<AppState>>) -> Response {
    let snapshots = state.templates.read();
    let mut listed: Vec<serde_json::Value> = state
        .initrds
        .read()
        .keys()
        .map(|name| {
            json!({
                "templateID": name,
                "buildID": name,
                "aliases": [name],
                "public": false,
                "cpuCount": sizes_of(&state, name).cpus,
                "memoryMB": sizes_of(&state, name).memory_mb,
                "envdVersion": ENVD_VERSION,
                "buildStatus": "ready",
                "snapshot": snapshots.contains_key(name),
            })
        })
        .collect();
    for (name, build) in state.builds.lock().iter() {
        let (status, detail) = match build {
            TemplateBuild::Building { image } => ("building", image.clone()),
            TemplateBuild::Failed { image, error } => ("error", format!("{image}: {error}")),
        };
        listed.push(json!({
            "templateID": name,
            "buildID": name,
            "aliases": [name],
            "public": false,
            "buildStatus": status,
            "detail": detail,
        }));
    }
    Json(listed).into_response()
}

/// A template build in progress, or one that failed.
enum TemplateBuild {
    Building { image: String },
    Failed { image: String, error: String },
}

#[derive(Debug, Deserialize)]
struct BuildTemplateRequest {
    #[serde(rename = "templateID")]
    template_id: String,
    /// An OCI image reference: `python:3.12-slim`, `ghcr.io/org/tool@sha256:...`.
    image: String,
    /// A private registry's login, used for this pull and not kept.
    username: Option<String>,
    password: Option<String>,
    /// Its sandboxes' size, E2B's fields; the node's when absent.
    #[serde(rename = "cpuCount")]
    cpu_count: Option<u32>,
    #[serde(rename = "memoryMB")]
    memory_mb: Option<u64>,
}

/// What a snapshot store keeps about a template a node built, so every node
/// sharing the store offers it too.
#[derive(Serialize, Deserialize)]
struct BuiltTemplate {
    image: String,
    digest: String,
    initramfs: String,
    /// Absent in records from before sizes: the node's own.
    #[serde(default)]
    sizes: Option<Sizes>,
}

/// `POST /templates`: build a template from an OCI image, pulled from its
/// registry by this node -- no Docker daemon. Answers 202 at once; the
/// build's progress is in `GET /templates`, and a create for the template
/// works from the moment it is `ready`.
async fn build_template_route(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BuildTemplateRequest>,
) -> Response {
    let name = req.template_id;
    if !valid_template_name(&name) {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("template name {name:?}: letters, digits, - _ . only"),
        );
    }
    if state.process.is_none() && state.opts.guest_kit.is_none() {
        return api_error(
            StatusCode::NOT_IMPLEMENTED,
            "this node builds no templates: start it with --guest-kit DIR",
        );
    }
    if state.initrds.read().contains_key(&name) {
        return api_error(StatusCode::CONFLICT, format!("template {name} exists"));
    }
    let sizes = match Sizes::requested(req.cpu_count, req.memory_mb, Sizes::of(&state.opts)) {
        Ok(sizes) if is_wasm(&state) && sizes.cpus != 1 => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "a wasm machine has one vCPU; omit cpuCount or set it to 1",
            );
        }
        Ok(sizes) => sizes,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    {
        let mut builds = state.builds.lock();
        if matches!(builds.get(&name), Some(TemplateBuild::Building { .. })) {
            return api_error(StatusCode::CONFLICT, format!("template {name} is building"));
        }
        builds.insert(
            name.clone(),
            TemplateBuild::Building {
                image: req.image.clone(),
            },
        );
    }
    let building = Arc::clone(&state);
    let (task_name, image) = (name.clone(), req.image.clone());
    let credentials = match (req.username, req.password) {
        (Some(username), Some(password)) => Some(oci::Credentials { username, password }),
        _ => None,
    };
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let outcome = build_from_image(&building, &task_name, &image, credentials, sizes).await;
        let mut builds = building.builds.lock();
        match outcome {
            Ok(()) => {
                builds.remove(&task_name);
                tracing::info!(
                    "template {task_name} from {image} built in {:?}",
                    started.elapsed()
                );
            }
            Err(error) => {
                tracing::warn!("building template {task_name} from {image}: {error}");
                builds.insert(task_name, TemplateBuild::Failed { image, error });
            }
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({ "templateID": name, "buildStatus": "building" })),
    )
        .into_response()
}

/// A template's sandboxes' size: E2B's `cpuCount` and `memoryMB`. Fixed when
/// its image is made a template -- the template's snapshot is of a guest
/// that size, and every sandbox restored from it is that guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Sizes {
    #[serde(rename = "cpuCount")]
    cpus: u32,
    #[serde(rename = "memoryMB")]
    memory_mb: u64,
}

impl Sizes {
    /// The node's, from `--cpu-cores` and `--memory-mb`.
    fn of(opts: &Options) -> Self {
        Self {
            cpus: opts.cpu_cores,
            memory_mb: opts.memory_mb,
        }
    }

    /// What a request asks for, `default` where it asks for nothing; refused
    /// if it is no size a guest here can be.
    fn requested(cpus: Option<u32>, memory_mb: Option<u64>, default: Self) -> Result<Self, String> {
        let sizes = Self {
            cpus: cpus.unwrap_or(default.cpus),
            memory_mb: memory_mb.unwrap_or(default.memory_mb),
        };
        let host_cpus = std::thread::available_parallelism()
            .map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX));
        if sizes.cpus == 0 || sizes.cpus > host_cpus.min(ih2_core::boot::mptable::MAX_CPUS) {
            return Err(format!(
                "cpuCount {}: between 1 and {}, this host's CPUs",
                sizes.cpus,
                host_cpus.min(ih2_core::boot::mptable::MAX_CPUS)
            ));
        }
        if !(256..=MAX_MEMORY_MB).contains(&sizes.memory_mb) || !sizes.memory_mb.is_multiple_of(2) {
            return Err(format!(
                "memoryMB {}: an even number from 256 to {MAX_MEMORY_MB}",
                sizes.memory_mb
            ));
        }
        Ok(sizes)
    }

    /// `opts`, as for a guest this size.
    fn applied(self, opts: &Options) -> Options {
        let mut sized = opts.clone();
        sized.cpu_cores = self.cpus;
        sized.memory_mb = self.memory_mb;
        sized
    }
}

/// The most memory one sandbox may have.
const MAX_MEMORY_MB: u64 = 64 * 1024;

/// Whether a sandbox of this record is a size its template is not: it was
/// booted that size rather than restored, so its memory is a change against
/// no image, and is written whole when it is paused or forked.
fn resized(state: &AppState, record: &SandboxRecord) -> bool {
    Sizes {
        cpus: record.cpu_count,
        memory_mb: record.memory_mb,
    } != sizes_of(state, &record.template_id)
}

/// The size of `template`'s sandboxes: its own, or the node's.
fn sizes_of(state: &AppState, template: &str) -> Sizes {
    state
        .sizes
        .read()
        .get(template)
        .copied()
        .unwrap_or_else(|| Sizes::of(&state.opts))
}

fn valid_template_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The part of a built image's file name that tells one pull from another: the
/// first 16 hex digits of its digest. The "digest" is the client's own text when
/// the registry's manifest is not an index (a tag, or whatever followed the
/// `@`), so it is only used when it is a sha256 digest; anything else -- a
/// multibyte string, a path -- is hashed to something safe in a file name.
fn image_file_tag(digest: &str) -> String {
    use sha2::Digest;
    match digest.strip_prefix("sha256:") {
        Some(hex) if hex.len() >= 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
            hex[..16].to_ascii_lowercase()
        }
        _ => sha2::Sha256::digest(digest.as_bytes())
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect(),
    }
}

/// Pull `image`, write its initramfs, snapshot it, and offer it.
async fn build_from_image(
    state: &Arc<AppState>,
    name: &str,
    image: &str,
    credentials: Option<oci::Credentials>,
    sizes: Sizes,
) -> Result<(), String> {
    if let Some(proc_cfg) = state.process.as_ref().filter(|_| is_wasm(state)) {
        if sizes.cpus != 1 {
            return Err("a wasm machine has one vCPU".into());
        }
        let pulled = oci::pull_for(
            &oci::Policy::new(
                state.opts.allow_private_registries,
                state.opts.registry_allow.clone(),
            ),
            image,
            credentials,
            "arm64",
        )
        .await?;
        let digest = pulled.digest.clone();
        let tag = image_file_tag(&digest);
        let agent_path = proc_cfg.agent.clone();
        let cpio = tokio::task::spawn_blocking(move || {
            let agent = std::fs::read(&agent_path)
                .map_err(|e| format!("reading guest agent {}: {e}", agent_path.display()))?;
            initramfs::build_wasm_rootfs(&pulled, &agent)
        })
        .await
        .map_err(|e| e.to_string())??;

        let images = match &state.store {
            Some(store) => store.dir.join("wasm-images"),
            None => proc_cfg.root_dir.join("images"),
        };
        process_backend::make_owner_only_dir(&images)?;
        let file = images.join(format!("{name}-{tag}.cpio"));
        let scratch = images.join(format!(".{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&scratch, &cpio).map_err(|e| format!("{}: {e}", scratch.display()))?;
        std::fs::rename(&scratch, &file).map_err(|e| format!("{}: {e}", file.display()))?;

        offer_wasm(state, name, &file, sizes).await?;
        if let Some(store) = &state.store {
            // Recorded in `wasm-built/` (separate from VM `built/`) so sibling
            // `--backend wasm` nodes sharing `--snapshot-store` can adopt this
            // OCI template immediately or via background scan.
            let built = BuiltTemplate {
                image: image.to_string(),
                digest,
                initramfs: file.to_string_lossy().into_owned(),
                sizes: Some(sizes),
            };
            let dir = store.dir.join("wasm-built");
            process_backend::make_owner_only_dir(&dir)?;
            let record = serde_json::to_vec(&built).map_err(|e| e.to_string())?;
            let tmp = dir.join(format!(".{name}.{}", uuid::Uuid::new_v4().simple()));
            std::fs::write(&tmp, record).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, dir.join(format!("{name}.json"))).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    if let Some(proc_cfg) = &state.process {
        let oci_policy = oci::Policy::new(
            state.opts.allow_private_registries,
            state.opts.registry_allow.clone(),
        );
        // Validate the image reference and --registry-allow before consulting
        // the shared cache so disallowed registries can never hit cached entries.
        oci_policy.check_reference(image)?;
        // Authenticated pulls and local builds keep their own files so private
        // credentials and writable layers never touch the shared cache.
        let shared = credentials
            .is_none()
            .then(|| std::env::var_os("IH2_PROCESS_IMAGE_CACHE"))
            .flatten()
            .filter(|dir| !dir.is_empty())
            .map(std::path::PathBuf::from);
        if let (Some(cache_dir), Some(cache_key)) = (
            shared.as_ref(),
            process_backend::pinned_image_cache_key(image),
        ) {
            if let Some(cached) = process_backend::cached_image(cache_dir, &cache_key) {
                offer(state, name, &cached.to_string_lossy(), sizes).await?;
                return Ok(());
            }
        }
        let pulled = oci::pull(&oci_policy, image, credentials).await?;
        let digest = pulled.digest.clone();
        let tag = image_file_tag(&digest);
        let cfg = proc_cfg.clone();
        let template_name = name.to_string();
        let unpacked = tokio::task::spawn_blocking(move || {
            match (shared, process_backend::shared_cache_key(&digest)) {
                (Some(dir), Some(cache_key)) => {
                    process_backend::install_image(&dir, &cache_key, &pulled)
                }
                _ => process_backend::unpack_oci_image(&cfg, &template_name, &tag, &pulled),
            }
        })
        .await
        .map_err(|e| e.to_string())??;
        let root_path = unpacked.to_string_lossy().into_owned();
        offer(state, name, &root_path, sizes).await?;
        return Ok(());
    }
    let kit_dir = state.opts.guest_kit.clone().ok_or("no --guest-kit")?;
    let kit = initramfs::GuestKit::check(&kit_dir)?;
    let pulled = oci::pull(
        &oci::Policy::new(
            state.opts.allow_private_registries,
            state.opts.registry_allow.clone(),
        ),
        image,
        credentials,
    )
    .await?;
    let digest = pulled.digest.clone();
    let bytes = tokio::task::spawn_blocking(move || initramfs::build(&pulled, &kit))
        .await
        .map_err(|e| e.to_string())??;

    let images = match &state.store {
        Some(store) => store.dir.join("images"),
        None => std::env::temp_dir().join(format!("ih2-sandboxd-{}-images", std::process::id())),
    };
    std::fs::create_dir_all(&images).map_err(|e| format!("{}: {e}", images.display()))?;
    let file = images.join(format!("{name}-{}.cpio.gz", image_file_tag(&digest)));
    let scratch = images.join(format!(".{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&scratch, &bytes).map_err(|e| format!("{}: {e}", scratch.display()))?;
    std::fs::rename(&scratch, &file).map_err(|e| format!("{}: {e}", file.display()))?;
    let initramfs = file.to_string_lossy().into_owned();

    offer(state, name, &initramfs, sizes).await?;
    if let Some(store) = &state.store {
        // Recorded for the other nodes, which adopt it from here.
        let built = BuiltTemplate {
            image: image.to_string(),
            digest,
            initramfs,
            sizes: Some(sizes),
        };
        let dir = store.dir.join("built");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let record = serde_json::to_vec(&built).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(".{name}.{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&tmp, record).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, dir.join(format!("{name}.json"))).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Pre-warm (unless `--no-template`) and register an OCI-built `--backend wasm`
/// rootfs archive `cpio_path` under `name`.
async fn offer_wasm(
    state: &AppState,
    name: &str,
    cpio_path: &std::path::Path,
    sizes: Sizes,
) -> Result<(), String> {
    let proc_cfg = state
        .process
        .as_ref()
        .filter(|_| is_wasm(state))
        .ok_or_else(|| "offering a wasm template requires --backend wasm".to_string())?;
    if sizes.cpus != 1 {
        return Err("a wasm machine has one vCPU".into());
    }
    let kernel = state
        .initrds
        .read()
        .get("base")
        .cloned()
        .ok_or_else(|| "base wasm kernel is not configured".to_string())?;
    if !state.opts.no_template {
        let for_this = sizes.applied(&state.opts);
        let wasm_name = format!(
            "{}-{}",
            name.replace(['@', '/', ':'], "-"),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let built =
            build_wasm_template(proc_cfg, &for_this, &wasm_name, &kernel, Some(cpio_path)).await?;
        state
            .templates
            .write()
            .insert(name.to_string(), Arc::new(built));
    }
    sized::forget(state, name);
    state.sizes.write().insert(name.to_string(), sizes);
    state
        .wasm_initrds
        .write()
        .insert(name.to_string(), cpio_path.to_path_buf());
    state.initrds.write().insert(name.to_string(), kernel);
    advertise_templates(state);
    Ok(())
}

/// Snapshot the template in `initramfs`, its sandboxes `sizes`, and offer it
/// as `name`.
async fn offer(state: &AppState, name: &str, initramfs: &str, sizes: Sizes) -> Result<(), String> {
    let mut for_this = sizes.applied(&state.opts);
    for_this.initrd = initramfs.to_string();
    if state.process.is_none() && !state.opts.no_template {
        let built = match &state.store {
            Some(store) => shared_template(&for_this, state.authority.as_deref(), store).await,
            None => {
                // A directory of its own: a rebuild replaces the template
                // under this name, and the one replaced deletes its own
                // directory when dropped -- which, shared, took the new
                // snapshot with it.
                let dir = std::env::temp_dir().join(format!(
                    "ih2-sandboxd-{}-{name}-{}",
                    std::process::id(),
                    &uuid::Uuid::new_v4().simple().to_string()[..8]
                ));
                build_template(&for_this, state.authority.as_deref(), dir).await
            }
        }?;
        state
            .templates
            .write()
            .insert(name.to_string(), Arc::new(built));
    }
    // Its sizes were of the guest it replaces.
    sized::forget(state, name);
    state.sizes.write().insert(name.to_string(), sizes);
    state
        .initrds
        .write()
        .insert(name.to_string(), initramfs.to_string());
    advertise_templates(state);
    Ok(())
}

/// Tell the cluster every template this node offers: those built, and the
/// snapshots, which a create names the same way.
fn advertise_templates(state: &AppState) {
    if let Some(node) = &state.node {
        let names: Vec<String> = state.initrds.read().keys().cloned().collect();
        let built_owners = state.built_process_templates.read();
        let mut metadata: BTreeMap<_, _> = names
            .into_iter()
            .map(|name| {
                let sizes = sizes_of(state, &name);
                let team = built_owners.get(&name).cloned().flatten();
                let info = ih2_cluster::model::TemplateInfo {
                    snapshot: state.templates.read().contains_key(&name),
                    cpu_count: sizes.cpus,
                    memory_mb: sizes.memory_mb,
                    team,
                    shared_with: Vec::new(),
                };
                (name, info)
            })
            .collect();
        drop(built_owners);
        let snapshots: Vec<_> = state
            .snapshots
            .read()
            .iter()
            .map(|(name, snapshot)| {
                (
                    name.clone(),
                    snapshot.base.clone(),
                    snapshot.team.clone(),
                    snapshot.shared_with.read().clone(),
                    snapshot.sizes,
                )
            })
            .collect();
        for (name, base, team, shared_with, own) in snapshots {
            let sizes = own.unwrap_or_else(|| sizes_of(state, &base));
            metadata.insert(
                name,
                ih2_cluster::model::TemplateInfo {
                    snapshot: state.templates.read().contains_key(&base),
                    cpu_count: sizes.cpus,
                    memory_mb: sizes.memory_mb,
                    team,
                    shared_with,
                },
            );
        }
        node.set_template_metadata(metadata);
    }
}

/// Per-template adoption locks so concurrent creates/resumes do not pre-warm
/// the same shared OCI template twice on one node.
static ADOPT_LOCKS: std::sync::LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn built_templates_dir(state: &AppState, store: &SnapshotStore) -> std::path::PathBuf {
    store.dir.join(if is_wasm(state) {
        "wasm-built"
    } else {
        "built"
    })
}

/// Adopt a single shared OCI-built template `name` from `--snapshot-store` if
/// another node built it and this node does not yet offer it.
async fn adopt_built_one(state: &AppState, name: &str) {
    let Some(store) = &state.store else {
        return;
    };
    if !valid_template_name(name)
        || (state.process.is_some() && !is_wasm(state))
        || state.initrds.read().contains_key(name)
    {
        return;
    }
    let path = built_templates_dir(state, store).join(format!("{name}.json"));
    if !path.is_file() {
        return;
    }
    let lock = Arc::clone(ADOPT_LOCKS.lock().entry(name.to_string()).or_default());
    let _held = lock.lock().await;
    if state.initrds.read().contains_key(name) {
        return;
    }
    let Some(built) = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<BuiltTemplate>(&b).ok())
    else {
        return;
    };
    let sizes = built.sizes.unwrap_or_else(|| Sizes::of(&state.opts));
    let outcome = if is_wasm(state) {
        offer_wasm(state, name, std::path::Path::new(&built.initramfs), sizes).await
    } else {
        offer(state, name, &built.initramfs, sizes).await
    };
    match outcome {
        Ok(()) => tracing::info!(
            "offering template {name} ({}), built by another node",
            built.image
        ),
        Err(e) => tracing::warn!("adopting template {name}: {e}"),
    }
}

/// Offer every template another node built into the shared store that this
/// one does not have yet -- at start, and every few seconds after.
async fn adopt_built(state: Arc<AppState>) {
    let Some(store) = &state.store else {
        return;
    };
    let dir = built_templates_dir(&state, store);
    loop {
        if let Ok(listing) = std::fs::read_dir(&dir) {
            for entry in listing.flatten() {
                let file = entry.file_name().to_string_lossy().into_owned();
                let Some(name) = file.strip_suffix(".json") else {
                    continue;
                };
                if name.starts_with('.') || state.initrds.read().contains_key(name) {
                    continue;
                }
                adopt_built_one(&state, name).await;
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// `GET /.well-known/jwks.json`: this node's workload-token key.
async fn node_jwks(State(state): State<Arc<AppState>>) -> Response {
    let keys: Vec<serde_json::Value> = state.identity.iter().map(|i| i.jwk()).collect();
    Json(json!({ "keys": keys })).into_response()
}

/// `GET /.well-known/openid-configuration`, when an issuer is configured.
async fn node_openid_configuration(State(state): State<Arc<AppState>>) -> Response {
    match &state.opts.identity_issuer {
        Some(issuer) => Json(identity::Identity::discovery(issuer)).into_response(),
        None => api_error(
            StatusCode::NOT_FOUND,
            "no --identity-issuer: this node is not an OIDC issuer",
        ),
    }
}

/// The workload-token key every node sharing `store` signs with, published
/// the same way the egress CA is.
fn shared_identity(store: &SnapshotStore, opts: &Options) -> Result<identity::Identity, String> {
    let dir = store.dir.join("identity");
    let load = |dir: &std::path::Path| {
        let der =
            std::fs::read(dir.join("key.pk8")).map_err(|e| format!("{}: {e}", dir.display()))?;
        identity::Identity::from_pkcs8(
            &der,
            opts.identity_issuer.clone(),
            opts.trust_domain.clone(),
        )
    };
    if dir.join("key.pk8").exists() {
        return load(&dir);
    }
    let made =
        identity::Identity::generate(opts.identity_issuer.clone(), opts.trust_domain.clone())?;
    let scratch = store
        .dir
        .join(format!(".identity.{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
    write_private(&scratch.join("key.pk8"), made.pkcs8())?;
    match std::fs::rename(&scratch, &dir) {
        Ok(()) => Ok(made),
        Err(_) => {
            let _ = std::fs::remove_dir_all(&scratch);
            load(&dir)
        }
    }
}

/// The egress CA every node sharing `store` signs with: loaded, or made
/// here and published the same way a template is.
fn shared_authority(store: &SnapshotStore) -> Result<Authority, String> {
    let dir = store.dir.join("egress-ca");
    let load = |dir: &std::path::Path| -> Result<Authority, String> {
        let cert = std::fs::read_to_string(dir.join("ca.pem"))
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let key = std::fs::read_to_string(dir.join("ca.key"))
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        Authority::from_pem(&cert, &key).map_err(|e| format!("the shared egress CA: {e}"))
    };
    if dir.join("ca.key").exists() {
        return load(&dir);
    }
    let authority = Authority::generate().map_err(|e| format!("generating the egress CA: {e}"))?;
    let scratch = store
        .dir
        .join(format!(".egress-ca.{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
    write_private(&scratch.join("ca.key"), authority.key_pem().as_bytes())?;
    write_private(&scratch.join("ca.pem"), authority.ca_pem().as_bytes())?;
    match std::fs::rename(&scratch, &dir) {
        Ok(()) => Ok(authority),
        Err(_) => {
            let _ = std::fs::remove_dir_all(&scratch);
            load(&dir)
        }
    }
}

/// The kernel command line every sandbox guest boots with. `loglevel=3`: the
/// kernel's errors and panics reach the console, which a guest that never
/// answers is reported with; nothing below that, which a booting guest
/// would write a character at a time, an exit each.
/// An MMIO guest's probe arguments: the fast microVM set, and no PCI.
const MMIO_BOOT_ARGS: &str = concat!(
    "8250.nr_uarts=1 i8042.noaux i8042.nomux i8042.nopnp i8042.dumbkbd",
    " pci=off"
);

fn guest_cmdline(network: bool, transport: GuestTransport) -> String {
    // `panic=1`: a kernel that panics resets a second later instead of
    // hanging, so the sandbox is rebooted in place (reboot.rs) rather than
    // left listed as running with nothing answering.
    format!(
        "console=ttyS0,115200 nokaslr rdinit=/init quiet loglevel=3 panic=1 {}{}",
        match transport {
            // No PCI device exists on an MMIO guest, so the kernel is told not
            // to look: probing bus 0 (and 254, 255) costs about 1,800
            // config-space port exits per boot, each a round trip to this
            // process, where Firecracker's guests make none (it boots its
            // PCI-less guests with pci=off too).
            GuestTransport::Mmio => MMIO_BOOT_ARGS,
            // Keep PCI and APIC available for enumeration and level INTx.
            // This headless machine has one UART and no auxiliary input device.
            GuestTransport::Pci =>
                "8250.nr_uarts=1 i8042.noaux i8042.nomux i8042.nopnp i8042.dumbkbd",
        },
        // The guest configures its NIC from this before init runs.
        if network {
            format!(" {}", GatewayConfig::default().kernel_ip_arg())
        } else {
            String::new()
        }
    )
}

type NetDevice = Arc<parking_lot::Mutex<ih2_core::devices::virtio_net_mmio::VirtioNetMmio>>;

/// A sandbox VM, built and wired but not started: guest channel on `cid`,
/// and a NIC with `mac` when one is given. With no `initrd`, the guest boots
/// from `disk` as its root filesystem -- a machine, not a sandbox.
async fn new_vm(
    opts: &Options,
    initrd: Option<&str>,
    name: &str,
    cid: u64,
    mac: Option<[u8; 6]>,
    disk: Option<(&std::path::Path, &str)>,
) -> Result<(AgentVM, Option<NetDevice>), String> {
    let mut capabilities = CapabilitySet::default();
    capabilities.add(Capability::GuestExec);
    let vm = AgentVM::builder()
        .name(name.to_string())
        .cpu_cores(opts.cpu_cores)
        .memory_mb(opts.memory_mb)
        .capabilities(capabilities)
        .boot_linux(&opts.kernel, initrd, {
            let cmdline = guest_cmdline(mac.is_some(), opts.guest_transport);
            if initrd.is_some() {
                cmdline
            } else {
                // No initramfs: the kernel mounts the disk and runs its init.
                cmdline.replace(
                    "rdinit=/init",
                    "root=/dev/vda rw rootfstype=ext4 init=/init",
                )
            }
        })
        .build()
        .await
        .map_err(|e| format!("building the VM: {e}"))?;
    match opts.guest_transport {
        GuestTransport::Mmio => {
            // No PCI here, so the guest can be told it is on a
            // hardware-reduced ACPI platform: no legacy PIC to set up and no
            // I/O APIC mask pass, as a Firecracker guest. A template keeps
            // the tables it booted with, so its cache key need not change.
            vm.vm().use_hw_reduced_acpi();
            vm.attach_guest_channel(cid)
                .await
                .map_err(|e| e.to_string())
        }
        GuestTransport::Pci => vm
            .vm()
            .attach_vsock_pci(cid)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
    }
    .map_err(|e| format!("attaching the guest channel: {e}"))?;
    // Attached before launch: virtio-mmio has no hotplug, and the kernel
    // learns where to probe from the command line `attach_net` extends.
    let nic = match mac {
        Some(mac) => {
            let nic = vm
                .vm()
                .attach_net(mac)
                .await
                .map_err(|e| format!("attaching the network device: {e}"))?;
            // The far end is always the gateway, a userspace stack that takes
            // a segment of any size: let the guest send 64 KiB at a time.
            nic.lock().set_host_offloads(!opts.no_net_offload);
            Some(nic)
        }
        None => None,
    };
    // Before launch, for the same reason.
    if let Some((image, serial)) = disk {
        vm.vm()
            .attach_block(image, false, serial)
            .await
            .map_err(|e| format!("attaching the disk: {e}"))?;
    } else if opts.disk_slot && initrd.is_some() {
        // A placeholder in the slot: a small empty disk of this VM's own, so
        // the guest's driver binds to something and a real disk can be put
        // there later. Its own, and anonymous: what a guest writes to it no
        // other guest reads, and it is gone with the VM.
        let path =
            std::env::temp_dir().join(format!("ih2-disk-slot-{}", uuid::Uuid::new_v4().simple()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|file| {
                std::fs::remove_file(&path)?;
                file.set_len(DISK_SLOT_BYTES)?;
                Ok(file)
            })
            .map_err(|e| format!("making the placeholder disk: {e}"))?;
        vm.vm()
            .attach_block_file(file, false, "placeholder")
            .await
            .map_err(|e| format!("attaching the placeholder disk: {e}"))?;
    }
    // A console, on every VM alike -- template, booted sandbox, restored
    // one -- so a guest that never answers says why: its kernel's panic, its
    // init's last words. On every VM, not only a template's, because a guest
    // restored from a template whose kernel found a UART at boot must find
    // one still there. Its buffer is capped (1 MiB), and a quiet kernel
    // (`loglevel=0`) writes little to it.
    {
        use ih2_core::{Device, SerialDevice};
        let mut console = SerialDevice::new("COM1".to_string(), 0x3F8);
        console
            .init()
            .await
            .map_err(|e| format!("attaching the console: {e}"))?;
        vm.vm()
            .devices()
            .register_device("COM1", Arc::new(tokio::sync::RwLock::new(console)))
            .await
            .map_err(|e| format!("attaching the console: {e}"))?;
        // Registered, a device is not yet reached: its ports route to it.
        vm.vm()
            .devices()
            .register_io_port_range("COM1".to_string(), 0x3F8, 0x3FF)
            .await
            .map_err(|e| format!("routing the console's ports: {e}"))?;
    }
    Ok((vm, nic))
}

/// The last of what `vm`'s guest wrote to its console, for an error that
/// says why a guest never answered.
async fn console_tail(vm: &AgentVM) -> String {
    let Some(output) = vm.console_output().await else {
        return "no console".into();
    };
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return "the guest wrote nothing to its console".into();
    }
    let tail = lines[lines.len().saturating_sub(15)..].join(" | ");
    format!("its console ended: {tail}")
}

/// What `vm`'s guest had to say, and whether its vCPUs were running at all:
/// each one's VM exits over half a second. A guest that wrote nothing could
/// be one that never ran (no exits), one spinning (exits but no progress),
/// or one halted and waiting (a few timer exits) -- and those are different
/// bugs.
async fn guest_report(vm: &AgentVM) -> String {
    let console = console_tail(vm).await;
    let Some(machine) = vm.try_vm() else {
        let kind = if vm.wasm_waker().is_some() {
            "wasm machine"
        } else {
            "process sandbox"
        };
        return format!("{console}; {kind} {:?}", vm.state());
    };
    let stats = machine.all_vcpu_stats();
    let before: Vec<(u64, u64)> = stats
        .iter()
        .map(|s| {
            (
                s.exits(),
                s.io_exits.load(std::sync::atomic::Ordering::Relaxed),
            )
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let vcpus: Vec<String> = stats
        .iter()
        .zip(before)
        .enumerate()
        .map(|(i, (s, (exits, io)))| {
            format!(
                "vCPU {i}: {} exits ({} I/O) in 0.5 s, {} in all",
                s.exits() - exits,
                s.io_exits.load(std::sync::atomic::Ordering::Relaxed) - io,
                s.exits()
            )
        })
        .collect();
    // VM-level GET_IRQCHIP/GET_PIT2 sample the kernel controllers before a
    // diagnostic kick can wake the guest. No vCPU register ioctl is issued
    // here, and these independent reads are not a restoration snapshot.
    let interrupts = match machine.backend().save_machine().await {
        Ok(Some(state)) => boot_diagnostics::machine_sample(&state),
        Ok(None) => "pre-kick machine sample unavailable".into(),
        Err(error) => format!("pre-kick machine diagnostic unavailable: {error}"),
    };
    let architecture = match machine.diagnostic_vcpu_samples().await {
        Ok(states) => states
            .into_iter()
            .map(|state| boot_diagnostics::owner_diagnostic(&state))
            .collect::<Vec<_>>()
            .join(", "),
        Err(error) => format!("owner diagnostic unavailable: {error}"),
    };
    format!(
        "{console}; VM {:?}; {}; {interrupts}; {architecture}",
        vm.state(),
        vcpus.join(", ")
    )
}

/// Boot the template once, configure it as every sandbox needs, and write it
/// to disk with its memory as an image a restore can map.
async fn build_template(
    opts: &Options,
    authority: Option<&Authority>,
    dir: std::path::PathBuf,
) -> Result<Template, String> {
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut template = Template {
        snapshot: dir.join("template.snap"),
        dir,
        owned: true,
        working_set: Vec::new(),
    };

    let started = std::time::Instant::now();
    let (vm, _nic) = new_vm(
        opts,
        Some(&opts.initrd),
        "template",
        TEMPLATE_CID,
        opts.network.then_some(TEMPLATE_MAC),
        None,
    )
    .await?;
    vm.launch().await.map_err(|e| format!("launching: {e}"))?;
    let result = async {
        // Booted once, at startup, so allowed longer than a sandbox is: a
        // template from an OCI image first unpacks its whole filesystem --
        // 130 MiB for python:3.12-slim -- and missed 15 s on a busy host.
        if let Err(e) = vm
            .ping_guest(opts.ready_timeout.max(TEMPLATE_BOOT_TIMEOUT))
            .await
        {
            return Err(format!(
                "the template's agent never answered: {e}; {}",
                guest_report(&vm).await
            ));
        }
        if opts.network {
            configure_guest_network(&vm, authority.map(Authority::ca_pem)).await?;
        }
        // Touch the paths a sandbox's first requests take, so their pages are
        // in the image rather than faulted in by every sandbox.
        if let Err(e) = vm
            .exec_in_guest(
                "/bin/sh",
                &["-c".into(), "true".into()],
                Duration::from_secs(5),
            )
            .await
        {
            // Only an optimisation, and there is no shell path to warm.
            if !guest_has_no_shell(&e.to_string()) {
                return Err(format!("warming the template: {e}"));
            }
        }
        vm.snapshot_to(&template.snapshot)
            .await
            .map_err(|e| format!("snapshotting the template: {e}"))
    }
    .await;
    let _ = vm.stop().await;
    result?;

    // What a sandbox restored from it touches before it first answers:
    // measured on one, restored and asked exactly that. A failure costs only
    // the optimisation.
    if opts.prefault {
        match working_set(opts, &template.snapshot).await {
            Ok(ranges) => template.working_set = ranges,
            Err(e) => tracing::warn!("measuring the template's working set: {e}; not prefaulting"),
        }
    }
    let pages: u64 = template.working_set.iter().map(|(_, len)| len / 4096).sum();
    tracing::info!(
        "template ready in {:?} at {}; working set {pages} pages in {} ranges",
        started.elapsed(),
        template.snapshot.display(),
        template.working_set.len()
    );
    Ok(template)
}

/// Boot a wasm template kernel once at startup, wait for its agent (and DHCP
/// when `--network` is enabled), warm `/bin/sh`, and save it to an owner-only
/// `template.iusnap` image under `--process-dir/templates/`. Plain sandboxes
/// created from this template restore from that image copy-on-write instead
/// of cold-booting.
async fn build_wasm_template(
    proc_cfg: &process_backend::ProcessConfig,
    opts: &Options,
    name: &str,
    kernel: &str,
    initrd_extra: Option<&std::path::Path>,
) -> Result<Template, String> {
    let dir = proc_cfg
        .root_dir
        .join("templates")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    process_backend::make_owner_only_dir(&dir)?;
    let template = Template {
        snapshot: dir.join("template.iusnap"),
        dir,
        owned: true,
        working_set: Vec::new(),
    };

    let started = std::time::Instant::now();
    let run_dir = process_backend::next_wasm_run_dir(proc_cfg);
    let template_net = if opts.network {
        Some(start_wasm_template_network(&run_dir)?)
    } else {
        None
    };
    let vm = match process_backend::start_sandbox(
        proc_cfg,
        &format!("template-{name}"),
        std::path::Path::new(kernel),
        1,
        opts.memory_mb,
        opts.ready_timeout.max(TEMPLATE_BOOT_TIMEOUT),
        template_net.as_ref().map(|(sock, _)| sock.as_path()),
        None,
        None,
        Some(&run_dir),
        initrd_extra,
    )
    .await
    {
        Ok(vm) => vm,
        Err(e) => {
            if let Some((_, carrier)) = template_net {
                carrier.abort();
            }
            let _ = std::fs::remove_dir(&run_dir);
            return Err(e);
        }
    };
    let result = async {
        if opts.network {
            configure_wasm_guest_network(&vm, None).await?;
        }
        if let Err(e) = vm
            .exec_in_guest(
                "/bin/sh",
                &["-c".into(), "true".into()],
                Duration::from_secs(5),
            )
            .await
        {
            if !guest_has_no_shell(&e.to_string()) {
                return Err(format!("warming the wasm template: {e}"));
            }
        }
        process_backend::save_wasm_and_stop(&vm, &template.snapshot)
            .await
            .map(|_| ())
    }
    .await;
    if let Some((_, carrier)) = template_net {
        carrier.abort();
    }
    if let Err(e) = result {
        let _ = vm.stop().await;
        return Err(e);
    }
    tracing::info!(
        "wasm template {name} ready in {:?} at {}",
        started.elapsed(),
        template.snapshot.display()
    );
    Ok(template)
}

/// The pages a guest restored from `snapshot` touches to answer its first
/// request, found by restoring one and asking it.
async fn working_set(
    opts: &Options,
    snapshot: &std::path::Path,
) -> Result<Vec<(u64, u64)>, String> {
    let (vm, _nic) = new_vm(
        opts,
        Some(&opts.initrd),
        "template-probe",
        TEMPLATE_CID,
        opts.network.then_some(TEMPLATE_MAC),
        None,
    )
    .await?;
    let measured = async {
        vm.launch_from_snapshot(snapshot)
            .await
            .map_err(|e| format!("restoring a probe: {e}"))?;
        // Exactly what a create does before it answers, and no more: every
        // page prefaulted costs a little, whether or not it is then used.
        vm.after_restore(opts.ready_timeout)
            .await
            .map_err(|e| format!("the probe's agent: {e}"))?;
        vm.touched_ranges().map_err(|e| e.to_string())
    }
    .await;
    let _ = vm.stop().await;
    measured
}

/// `PUT /sandboxes/{id}/network` -- replace a running sandbox's egress rules.
///
/// The body is `SandboxNetworkUpdateConfig`: "Omitting field clears it", so
/// this builds a whole new policy rather than patching the old one.
async fn update_network(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    Json(update): Json<SandboxNetworkConfig>,
) -> Response {
    let gateway = {
        let sandboxes = state.sandboxes.lock();
        match sandboxes.get(&sandbox_id) {
            None => return api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}")),
            Some(live) => live.network.as_ref().map(|n| n.gateway.clone()),
        }
    };
    let Some(gateway) = gateway else {
        return api_error(StatusCode::BAD_REQUEST, "this sandbox has no network");
    };
    let policy = match policy_from(
        None,
        Some(&update),
        state.opts.egress_default,
        &state.opts.tenant_reserved,
    ) {
        Ok(policy) => policy,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    let proxy = match egress_proxy_from(&state.opts, Some(&update)).await {
        Ok(proxy) => proxy,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    // Both or neither: a policy applied with the old proxy, or the reverse,
    // is a configuration nobody asked for.
    gateway.set_policy(policy);
    gateway.set_egress_proxy(proxy);
    if let Some(live) = state.sandboxes.lock().get_mut(&sandbox_id) {
        // The update replaces the rules; the tokens were registered at
        // creation and are not part of it.
        let iam = live
            .network_request
            .take()
            .map(|r| r.iam)
            .unwrap_or_default();
        live.network_request = Some(NetworkRequest {
            allow_internet_access: None,
            network: Some(update),
            iam,
        });
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /sandboxes/{id}/network/decisions` -- not E2B's; what the gateway
/// allowed and refused, most recent last.
async fn network_decisions(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
) -> Response {
    let gateway = {
        let sandboxes = state.sandboxes.lock();
        match sandboxes.get(&sandbox_id) {
            None => return api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}")),
            Some(live) => live.network.as_ref().map(|n| n.gateway.clone()),
        }
    };
    let Some(gateway) = gateway else {
        return api_error(StatusCode::BAD_REQUEST, "this sandbox has no network");
    };
    Json(gateway_decisions(&gateway)).into_response()
}

/// A gateway's audit log and counters, as the decisions routes answer.
fn gateway_decisions(gateway: &GatewayHandle) -> serde_json::Value {
    decisions_json(gateway.decision_log(), gateway.stats())
}

/// The JSON of a decisions answer. `seq` orders entries and shows gaps; `at`
/// is the gateway's wall-clock time in milliseconds since the Unix epoch;
/// `recorded` counts every decision ever made and `dropped` those of them
/// that are not in `decisions` (the log keeps the first and the most recent
/// ones).
fn decisions_json(
    log: ih2_net::gateway::DecisionSnapshot,
    stats: ih2_net::gateway::GatewayStats,
) -> serde_json::Value {
    let decisions: Vec<_> = log
        .decisions
        .into_iter()
        .map(|d| {
            let at =
                d.at.duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX));
            json!({
                "seq": d.seq,
                "at": at,
                "kind": d.kind,
                "destination": d.destination.to_string(),
                "name": d.name,
                "verdict": format!("{:?}", d.verdict).to_lowercase(),
                "reason": d.reason,
            })
        })
        .collect();
    json!({
        "decisions": decisions,
        "recorded": log.recorded,
        "dropped": log.dropped,
        "stats": {
            "connectionsAllowed": stats.connections_allowed,
            "connectionsRefused": stats.connections_refused,
            "dnsAnswered": stats.dns_answered,
            "dnsRefused": stats.dns_refused,
            "intercepted": stats.intercepted,
        }
    })
}

/// `GET /sandboxes/{id}/processes`: every process in its guest, as `ps`
/// lists them. See processes.rs.
async fn sandbox_processes(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    Query(query): Query<processes::Listing>,
) -> Response {
    let vm = state
        .sandboxes
        .lock()
        .get(&sandbox_id)
        .map(|live| Arc::clone(&live.vm));
    let Some(vm) = vm else {
        return if state.paused.lock().contains_key(&sandbox_id) {
            api_error(
                StatusCode::CONFLICT,
                format!("sandbox {sandbox_id} is paused, and runs nothing"),
            )
        } else {
            api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}"))
        };
    };
    match processes::list(&vm, &query).await {
        Ok(listed) => Json(listed).into_response(),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, e),
    }
}

async fn exec(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
    Json(req): Json<ExecRequest>,
) -> Response {
    let (vm, _active) = {
        let sandboxes = state.sandboxes.lock();
        match sandboxes.get(&sandbox_id) {
            // In use for as long as the command runs: an idle pause must not
            // freeze a quiet command halfway (see idle.rs).
            Some(s) => (Arc::clone(&s.vm), ActivityGuard::enter(&s.activity)),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": format!("no sandbox {sandbox_id}") })),
                )
                    .into_response();
            }
        }
    };

    // Only the shell form earns the "send argv instead" answer: an argv that
    // names /bin/sh itself fails the same way and gets the plain error.
    let shell_form = req.cmd.is_some();
    let (program, program_args, history_cmd) = match exec_program(req.cmd, req.args, req.argv) {
        Ok(parts) => parts,
        Err(message) => return api_error(StatusCode::BAD_REQUEST, message),
    };
    let timeout = Duration::from_secs(req.timeout_secs.unwrap_or(30).min(MAX_TIMEOUT_SECS));
    let n = history::begin(
        &sandbox_id,
        history::Begun {
            source: "exec",
            cmd: history_cmd,
            cwd: None,
            user: None,
            tag: None,
            pid: None,
            pty: false,
        },
    );
    // Direct exec, not through a shell -- see AgentVM::exec_in_guest's own
    // doc comment. Run through /bin/sh -c only when the caller's "cmd" is
    // meant as a shell line, which is the common case for a code-exec
    // endpoint (E2B's own run_code passes a whole script, not argv).
    let result = vm
        .exec_in_guest_as(&program, &program_args, req.user.as_deref(), timeout)
        .await;

    match &result {
        Ok(exec) => {
            history::printed(&sandbox_id, n, &exec.stdout, &exec.stderr, (0, 0));
            let timed_out = exec
                .timed_out
                .then_some("it ran past its timeout and was killed");
            history::ended(&sandbox_id, n, exec.exit_code, exec.signal, timed_out);
        }
        Err(e) => history::ended(&sandbox_id, n, None, None, Some(&e.to_string())),
    }
    match result {
        Ok(exec) => Json(ExecResponse {
            exit_code: exec.exit_code,
            stdout: exec.stdout,
            stderr: exec.stderr,
            timed_out: exec.timed_out,
        })
        .into_response(),
        Err(e) if shell_form && guest_has_no_shell(&e.to_string()) => api_error(
            StatusCode::BAD_REQUEST,
            guest_setup::no_shell_message(true, &e.to_string()),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("exec_in_guest: {e}") })),
        )
            .into_response(),
    }
}

async fn destroy_sandbox(
    State(state): State<Arc<AppState>>,
    Path(sandbox_id): Path<String>,
) -> Response {
    if end_sandbox(&state, &sandbox_id, "sandbox-deleted").await {
        StatusCode::NO_CONTENT.into_response()
    } else {
        api_error(StatusCode::NOT_FOUND, format!("no sandbox {sandbox_id}"))
    }
}

/// Stop a sandbox and everything it had, and say why (`kind` is the cluster
/// event). Returns whether there was such a sandbox.
async fn end_sandbox(state: &AppState, sandbox_id: &str, kind: &str) -> bool {
    // Free its alias and address on every local network at once, whether
    // it is ending running or paused: harmless if it was in none, and
    // otherwise lets the same alias be reused immediately rather than
    // waiting for `dial` to notice the sandbox is gone.
    state.local_networks.disconnect_all(sandbox_id);
    // Not while it is pausing, resuming or being forked from.
    let lock = transition_lock(state, sandbox_id);
    let held = lock.lock().await;
    let (removed, running) = {
        let mut sandboxes = state.sandboxes.lock();
        let removed = sandboxes.remove(sandbox_id);
        (removed, u32::try_from(sandboxes.len()).unwrap_or(u32::MAX))
    };
    let Some(live) = removed else {
        // A paused one has only its snapshot and its record to lose -- and
        // in a store, only once it is claimed, so a sandbox another node is
        // resuming is not deleted from under it.
        let paused = state.paused.lock().remove(sandbox_id);
        let claimed = match &state.store {
            Some(store) => match store.claim(sandbox_id, &state.node_id) {
                Some((claimed, meta)) => {
                    store.finish_for(sandbox_id, &claimed, meta.wasm);
                    true
                }
                None => false,
            },
            None => false,
        };
        drop(held);
        state.transitions.lock().remove(sandbox_id);
        if let Some(paused) = &paused {
            if let Some(proc_cfg) = &state.process {
                process_backend::cleanup_sandbox(proc_cfg, sandbox_id);
                if is_wasm(state) && !paused.record.portable {
                    let _ = std::fs::remove_file(&paused.snapshot);
                }
            } else if state.store.is_none() {
                let _ = std::fs::remove_file(&paused.snapshot);
            }
        }
        // With a store, only a claim makes it this node's to delete: a note
        // of a sandbox this node paused, claimed since by another that has
        // resumed it, is not a sandbox here -- and its record, which now
        // names the other node, is not this node's to remove. Locally kept
        // non-portable paused sandboxes (e.g. holding a disk) belong to this
        // node alone.
        let ours = if state.store.is_some() {
            claimed || paused.as_ref().is_some_and(|p| !p.record.portable)
        } else {
            paused.is_some()
        };
        if !ours {
            return false;
        }
        state.metrics.ended_deleted.inc();
        ended(
            state,
            sandbox_id,
            paused.as_ref().map(|p| &p.record),
            kind,
            running,
        )
        .await;
        return true;
    };
    drop(held);
    state.transitions.lock().remove(sandbox_id);
    telemetry::forget(state, sandbox_id);
    if kind == "sandbox-expired" {
        state.metrics.ended_expired.inc();
    } else {
        state.metrics.ended_deleted.inc();
    }
    // Stop resolving the name first: a request that arrives during teardown
    // should fail to route rather than be sent at a VM that is stopping.
    forwards::stop(state, sandbox_id);
    state.routes.remove_sandbox(sandbox_id);
    let _ = live.process_shutdown.send(());
    // Dropping the bridge drops the gateway, whose stack task ends with it;
    // open upstream connections close as their tasks see the guest side go.
    if let Some(network) = live.network {
        network.bridge.abort();
    }
    if let Err(e) = live.vm.stop().await {
        tracing::warn!("stopping sandbox {sandbox_id}: {e}");
    }
    if let Some(proc_cfg) = &state.process {
        process_backend::cleanup_sandbox(proc_cfg, sandbox_id);
    }
    // Release capacity & CPU-budget permits before publishing the updated load.
    let record = live.record;
    drop(live._slot);
    ended(state, sandbox_id, Some(&record), kind, state.running()).await;
    true
}

/// End every sandbox whose time is up, once a second -- or pause it, if it
/// asked to be paused instead. A paused sandbox has no timeout: it waits on
/// disk until it is resumed or deleted, as E2B's do.
async fn expire(state: Arc<AppState>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = now_ms();
        let due: Vec<(String, bool)> = state
            .sandboxes
            .lock()
            .iter()
            .filter(|(_, live)| live.record.end_at_ms <= now)
            .map(|(id, live)| (id.clone(), live.lifecycle.pause_on_timeout))
            .collect();
        for (id, pause) in due {
            if pause {
                match pause_sandbox(&state, &id, false).await {
                    Ok(()) => {
                        tracing::info!("sandbox {id} reached its timeout and paused");
                        continue;
                    }
                    // Ended rather than left running past its time.
                    Err((_, e)) => tracing::warn!("pausing {id} at its timeout: {e}; ending it"),
                }
            }
            if end_sandbox(&state, &id, "sandbox-expired").await {
                tracing::info!("sandbox {id} reached its timeout");
            }
        }
        reboot::reboot_stopped(&state).await;
        idle::standby_idle(&state, now).await;
        idle::pause_idle(&state, now).await;
        checkpoints::take_due(&state, now).await;
    }
}

/// Ctrl-C or SIGTERM.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = async {
                match term.as_mut() {
                    Some(term) => { term.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let opts = match parse_options() {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("ih2-sandboxd: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    // Before anything is bound: this may re-execute the daemon.
    if opts.backend == Backend::Process && opts.process_scope {
        process_backend::enter_delegated_scope();
    }
    // FIPS mode: refuse to run a build that only claims it.
    if opts.fips || std::env::var("IH2_FIPS").is_ok_and(|v| v == "1") {
        if let Err(e) = ih2_tls::require_fips() {
            eprintln!("ih2-sandboxd: {e}");
            return std::process::ExitCode::FAILURE;
        }
        eprintln!("ih2-sandboxd: FIPS mode: IronCrypto in approved mode, TLS with approved algorithms only (not a validated module)");
    }
    if !opts.bind_ip.is_loopback() && !opts.authenticates() {
        // `bind_address` refused this unless it was asked for; say so, every
        // time it starts, where it will be read.
        let warning = format!(
            "--allow-unauthenticated: this node's API (port {}) and proxy (port {}) listen on \
             {} with no cluster token and no mTLS. Every host that can reach them can run \
             commands in sandboxes and machines, read and write their files, create machines, \
             and reach any port a machine publishes through the proxy, desktops included",
            opts.port, opts.proxy_port, opts.bind_ip
        );
        eprintln!("ih2-sandboxd: WARNING: {warning}");
        tracing::warn!("{warning}");
    }
    if opts.proxy_open && opts.cluster_token.as_deref().is_some_and(|t| !t.is_empty()) {
        let warning = format!(
            "--proxy-open: this node's proxy (port {}) does not check the cluster token, so \
             any host that can reach it can reach every port a machine publishes and every \
             sandbox's envd; keep it reachable only from the control plane",
            opts.proxy_port
        );
        eprintln!("ih2-sandboxd: WARNING: {warning}");
        tracing::warn!("{warning}");
    }
    let port = opts.port;
    let proxy_port = opts.proxy_port;
    let tls_cert = opts.tls_cert.clone();
    let tls_key = opts.tls_key.clone();

    let store = match &opts.snapshot_store {
        None => None,
        Some(dir) => match SnapshotStore::open(dir) {
            Ok(store) => Some(store),
            Err(e) => {
                eprintln!("ih2-sandboxd: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
    };
    let authority = if opts.network {
        let made = match &store {
            Some(store) => shared_authority(store),
            None => Authority::generate().map_err(|e| format!("generating the egress CA: {e}")),
        };
        match made {
            Ok(authority) => Some(Arc::new(authority)),
            Err(e) => {
                eprintln!("ih2-sandboxd: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    let upstream_roots = match &opts.egress_upstream_ca {
        None => Vec::new(),
        Some(path) => {
            if !opts.network {
                eprintln!("ih2-sandboxd: --egress-upstream-ca requires --network");
                return std::process::ExitCode::FAILURE;
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = path;
                eprintln!("ih2-sandboxd: private upstream root loading requires Linux");
                return std::process::ExitCode::FAILURE;
            }
            #[cfg(target_os = "linux")]
            match ih2_net::gateway::mitm::upstream_roots_from_private_file(std::path::Path::new(
                path,
            )) {
                Ok(roots) => roots,
                Err(_) => {
                    eprintln!("ih2-sandboxd: private upstream root validation failed");
                    return std::process::ExitCode::FAILURE;
                }
            }
        }
    };
    let host_git = if opts.git_in_sandbox || !opts.team_git_credentials.is_empty() {
        if !opts.network {
            eprintln!("ih2-sandboxd: Git credentials for sandboxes require --network");
            return std::process::ExitCode::FAILURE;
        }
        match HostGit::build(
            opts.git_in_sandbox,
            &opts.git_credentials,
            &opts.team_git_credentials,
        ) {
            Ok(built) => built,
            Err(e) => {
                eprintln!("ih2-sandboxd: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else {
        HostGit::default()
    };
    let secret_scopes = match &opts.egress_secrets_file {
        None => None,
        Some(path) => {
            if !opts.network {
                eprintln!("ih2-sandboxd: --egress-secrets-file requires --network");
                return std::process::ExitCode::FAILURE;
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = path;
                eprintln!("ih2-sandboxd: private secret policy loading requires Linux");
                return std::process::ExitCode::FAILURE;
            }
            #[cfg(target_os = "linux")]
            match ih2_net::secret_substitution::ScopedStores::from_file(std::path::Path::new(path))
            {
                Ok(scopes) => Some(Arc::new(scopes)),
                Err(_) => {
                    eprintln!("ih2-sandboxd: private secret policy validation failed");
                    return std::process::ExitCode::FAILURE;
                }
            }
        }
    };
    // Workload identity, for sandboxes with a network: a key given, shared
    // through the snapshot store so every node signs alike, or made here.
    let identity = if opts.network {
        let made = match (&opts.identity_key, &store) {
            (Some(path), _) => std::fs::read(path)
                .map_err(|e| format!("{}: {e}", path.display()))
                .and_then(|der| {
                    identity::Identity::from_pkcs8(
                        &der,
                        opts.identity_issuer.clone(),
                        opts.trust_domain.clone(),
                    )
                }),
            (None, Some(store)) => shared_identity(store, &opts),
            (None, None) => identity::Identity::generate(
                opts.identity_issuer.clone(),
                opts.trust_domain.clone(),
            ),
        };
        match made {
            Ok(identity) => Some(Arc::new(identity)),
            Err(e) => {
                eprintln!("ih2-sandboxd: workload identity: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    let network_line = if opts.network {
        format!(
            "sandboxes get a network, egress default {:?} for a sandbox that configures none",
            opts.egress_default
        )
    } else {
        "sandboxes get no network interface (--network to change that)".to_string()
    };

    let process = if opts.backend == Backend::Wasm {
        let agent = std::path::PathBuf::from(
            opts.guest_agent
                .as_deref()
                .expect("validated in parse_options"),
        );
        let iu = opts.wasm_iu.clone().expect("validated in parse_options");
        let root_dir = opts.process_dir.clone().unwrap_or_else(|| {
            store.as_ref().map_or_else(
                || std::env::temp_dir().join(format!("ih2-sandboxd-{}-wasm", std::process::id())),
                |s| s.dir.join("wasm"),
            )
        });
        match process_backend::init_wasm(agent, iu, root_dir, opts.require_wasm_confinement) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                eprintln!("ih2-sandboxd: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else if opts.backend == Backend::Process {
        let agent = std::path::PathBuf::from(
            opts.guest_agent
                .as_deref()
                .expect("validated in parse_options"),
        );
        let root_dir = opts.process_dir.clone().unwrap_or_else(|| {
            store.as_ref().map_or_else(
                || {
                    std::env::temp_dir()
                        .join(format!("ih2-sandboxd-{}-process", std::process::id()))
                },
                |s| s.dir.join("process"),
            )
        });
        match process_backend::init(
            agent,
            root_dir,
            opts.process_binds.clone(),
            opts.process_disk_bytes,
            opts.process_disk_fuse,
            opts.process_ids,
        ) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                eprintln!("ih2-sandboxd: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    // The template, before anything listens: a node that advertised itself
    // and then spent a second booting would be scheduled onto meanwhile.
    // Normally a failed build falls back to cold boot. Operators requiring
    // snapshot latency can refuse that fallback before listening or joining.
    let mut initrds = BTreeMap::new();
    if opts.backend == Backend::Wasm {
        // A wasm machine's template is its kernel, which bundles its initrd.
        if let Some(kernel) = &opts.wasm_kernel {
            initrds.insert("base".to_string(), kernel.clone());
        }
        for (name, path) in &opts.templates {
            initrds.insert(name.clone(), path.clone());
        }
        for (name, path) in &initrds {
            if !std::path::Path::new(path).is_file() {
                eprintln!("ih2-sandboxd: --backend wasm template {name} ({path}) is not a file");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else if opts.backend == Backend::Process {
        if let Some(rootfs) = &opts.rootfs {
            initrds.insert("base".to_string(), rootfs.clone());
        }
        for (name, path) in &opts.templates {
            initrds.insert(name.clone(), path.clone());
        }
        for (name, path) in &initrds {
            if !std::path::Path::new(path).is_dir() {
                eprintln!(
                    "ih2-sandboxd: --backend process template {name} ({path}) is not a directory"
                );
                return std::process::ExitCode::FAILURE;
            }
        }
    } else {
        initrds.insert("base".to_string(), opts.initrd.clone());
        for (name, path) in &opts.templates {
            initrds.insert(name.clone(), path.clone());
        }
    }
    let mut templates = BTreeMap::new();
    if opts.backend == Backend::Wasm && !opts.no_template {
        if let Some(proc_cfg) = &process {
            for (name, kernel) in &initrds {
                match build_wasm_template(proc_cfg, &opts, name, kernel, None).await {
                    Ok(template) => {
                        templates.insert(name.clone(), Arc::new(template));
                    }
                    Err(e) if opts.require_template => {
                        eprintln!("ih2-sandboxd: required wasm template {name} failed: {e}");
                        return std::process::ExitCode::FAILURE;
                    }
                    Err(e) => tracing::warn!(
                        "no snapshot for wasm template {name} ({e}); its sandboxes will boot instead"
                    ),
                }
            }
        }
    } else if opts.backend == Backend::Vm && !opts.no_template {
        for (name, initrd) in &initrds {
            // Each template is the guest its own initramfs boots: the same
            // build, with that initramfs.
            let mut for_this = opts.clone();
            for_this.initrd.clone_from(initrd);
            let built = match &store {
                Some(store) => shared_template(&for_this, authority.as_deref(), store).await,
                None => {
                    let dir = std::env::temp_dir()
                        .join(format!("ih2-sandboxd-{}-{name}", std::process::id()));
                    build_template(&for_this, authority.as_deref(), dir).await
                }
            };
            match built {
                Ok(template) => {
                    templates.insert(name.clone(), Arc::new(template));
                }
                Err(e) if opts.require_template => {
                    eprintln!("ih2-sandboxd: required template {name} failed: {e}");
                    return std::process::ExitCode::FAILURE;
                }
                Err(e) => tracing::warn!(
                    "no snapshot for template {name} ({e}); its sandboxes will boot instead"
                ),
            }
        }
    }
    let template_line = if let Some(wasm) = process.as_ref().and_then(|p| p.wasm.as_ref()) {
        if templates.is_empty() {
            format!(
                "backend: wasm (unkernel's Linux compiled to WebAssembly, run by iu; no VM/KVM/root; \
                 software isolation, a weaker boundary than a VM); one vCPU; host confinement: {}; \
                 kernel templates (cold boot): {}",
                wasm.confinement_summary,
                initrds.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        } else {
            format!(
                "backend: wasm (unkernel's Linux compiled to WebAssembly, run by iu; no VM/KVM/root; \
                 software isolation, a weaker boundary than a VM); one vCPU; host confinement: {}; \
                 sandboxes are restored from template images: {}",
                wasm.confinement_summary,
                templates.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        }
    } else if let Some(proc_cfg) = &process {
        let names = if initrds.is_empty() {
            "none (pull OCI images on demand)".to_string()
        } else {
            initrds.keys().cloned().collect::<Vec<_>>().join(", ")
        };
        let mem = if proc_cfg.enforce_memory {
            "enforced (delegated cgroup)"
        } else {
            "unenforced (no delegated cgroup)"
        };
        format!(
            "backend: process (Linux namespaces + overlayfs, no VM/KVM/root; shared host kernel \
             is a weaker boundary than a VM); cgroup memory limit {mem}; rootfs templates: {names}"
        )
    } else if templates.is_empty() {
        "sandboxes boot from the kernel (no template snapshot)".to_string()
    } else {
        format!(
            "sandboxes are restored from template snapshots: {}",
            templates.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    };

    let core_slots = match std::env::var("IH2_NODE_CPU_BUDGET") {
        Ok(value) => match value.parse::<u32>() {
            Ok(cpus)
                if opts.backend == Backend::Process
                    && cpus >= opts.cpu_cores
                    && cpus as usize <= tokio::sync::Semaphore::MAX_PERMITS =>
            {
                Some((cpus, Arc::new(tokio::sync::Semaphore::new(cpus as usize))))
            }
            _ => {
                eprintln!("IH2_NODE_CPU_BUDGET requires a process node and at least its default guest CPU count");
                return std::process::ExitCode::FAILURE;
            }
        },
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => {
            eprintln!("IH2_NODE_CPU_BUDGET: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    // Cluster membership, if asked for: checked and joined before anything
    // listens, so a node that cannot reach its store fails at start rather
    // than serving sandboxes no control plane can find.
    let node = match &opts.cluster_store {
        None => None,
        Some(url) => {
            let (Some(api), Some(proxy)) =
                (opts.advertise_api.clone(), opts.advertise_proxy.clone())
            else {
                eprintln!(
                    "ih2-sandboxd: --cluster-store needs --advertise-api and --advertise-proxy: \
                     the addresses a control plane dials, which 0.0.0.0 is not"
                );
                return std::process::ExitCode::FAILURE;
            };
            let proxy = match tokio::net::lookup_host(&proxy).await.map(|mut a| a.next()) {
                Ok(Some(addr)) => addr,
                Ok(None) | Err(_) => {
                    eprintln!("ih2-sandboxd: --advertise-proxy {proxy} does not resolve");
                    return std::process::ExitCode::FAILURE;
                }
            };
            if !opts.authenticates() {
                tracing::warn!(
                    "no --cluster-token: anyone who can reach this node's port can use it, \
                     bypassing the control plane's API key"
                );
            }
            let store = match ih2_cluster::store::open(url, &opts.cluster_namespace).await {
                Ok(store) => store,
                Err(e) => {
                    eprintln!("ih2-sandboxd: {e}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            let id = opts
                .node_id
                .clone()
                .unwrap_or_else(|| format!("node-{}", proxy.to_string().replace([':', '.'], "-")));
            let agent = NodeAgent::new(
                store,
                NodeConfig {
                    id,
                    api,
                    proxy,
                    capacity: opts.capacity,
                    ttl: opts.node_ttl,
                    jwk: identity.as_ref().map(|i| i.jwk()),
                    templates: initrds.keys().cloned().collect(),
                    wasm: opts.backend == Backend::Wasm,
                },
            );
            agent.set_allocatable_cores(core_slots.as_ref().map(|(cpus, _)| *cpus));
            agent.set_template_metadata(
                initrds
                    .keys()
                    .map(|name| {
                        (
                            name.clone(),
                            ih2_cluster::model::TemplateInfo {
                                snapshot: templates.contains_key(name),
                                cpu_count: opts.cpu_cores,
                                memory_mb: opts.memory_mb,
                                team: None,
                                shared_with: Vec::new(),
                            },
                        )
                    })
                    .collect(),
            );
            if let Err(e) = agent.join().await {
                eprintln!("ih2-sandboxd: joining the cluster: {e}");
                return std::process::ExitCode::FAILURE;
            }
            Some(agent)
        }
    };

    // Where paused sandboxes and fork checkpoints go: the store's, if there
    // is one; else beside the template, whose image every one of them is
    // layered over.
    let suspend_dir = match &store {
        Some(store) => store.paused_dir(),
        None => std::env::temp_dir().join(format!("ih2-sandboxd-{}-suspended", std::process::id())),
    };
    if let Err(e) = std::fs::create_dir_all(&suspend_dir) {
        eprintln!("ih2-sandboxd: {}: {e}", suspend_dir.display());
        return std::process::ExitCode::FAILURE;
    }

    #[cfg(target_os = "linux")]
    e2fs_jail::allow_unconfined(opts.allow_unconfined_e2fs_tools);
    #[cfg(not(target_os = "linux"))]
    let _ = opts.allow_unconfined_e2fs_tools;

    let routes = Arc::new(PortMap::new());
    let opts_capacity = opts.capacity as usize;
    let cold_boot_slots = opts
        .cold_start_concurrency
        .map(|limit| Arc::new(tokio::sync::Semaphore::new(limit)));
    let event_store: Arc<dyn ih2_cluster::store::ClusterStore> = match &node {
        Some(node) => Arc::clone(node.store()),
        None => Arc::new(ih2_cluster::store::MemoryStore::new()),
    };
    let events =
        ih2_cluster::events::Dispatcher::new(Arc::clone(&event_store), opts.allow_private_webhooks);
    let node_shields = match shields::NodeShields::open(&opts.shields) {
        Ok(node_shields) => node_shields,
        Err(e) => {
            eprintln!("ih2-sandboxd: shields: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let state = Arc::new(AppState {
        shields: node_shields,
        events,
        checkpoints: parking_lot::Mutex::new(HashMap::new()),
        authority,
        secret_scopes,
        host_git,
        upstream_roots,
        #[cfg(test)]
        resolver: None,
        opts,
        process,
        sandboxes: Mutex::new(HashMap::new()),
        next_cid: Mutex::new(0),
        local_networks: Arc::new(local_network::Registry::default()),
        routes: Arc::clone(&routes),
        slots: Arc::new(tokio::sync::Semaphore::new(opts_capacity)),
        core_slots,
        cold_boot_slots,
        templates: parking_lot::RwLock::new(templates),
        initrds: parking_lot::RwLock::new(initrds),
        built_process_templates: parking_lot::RwLock::new(BTreeMap::new()),
        wasm_initrds: parking_lot::RwLock::new(BTreeMap::new()),
        builds: Mutex::new(BTreeMap::new()),
        sizes: parking_lot::RwLock::new(BTreeMap::new()),
        sized: sized::SizedTemplates::default(),
        telemetry: parking_lot::Mutex::new(HashMap::new()),
        pool: pool::Pool::default(),
        forwards: forwards::Forwards::default(),
        snapshots: parking_lot::RwLock::new(BTreeMap::new()),
        step_builds: parking_lot::Mutex::new(HashMap::new()),
        uploads: builds::UploadGrants::default(),
        // A stalled or endless response from a registry or login server ends:
        // each request has two minutes in all (registry blobs ask for their
        // own, longer, in `oci`), and a connection that goes quiet one.
        http: ih2_tls::http_client(None)
            .unwrap_or_default()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_default(),
        metrics: NodeMetrics::default(),
        node: node.clone(),
        paused: Mutex::new(HashMap::new()),
        suspend_dir,
        store,
        identity,
        node_id: node
            .as_ref()
            .map_or_else(|| "local".to_string(), |n| n.id().to_string()),
        transitions: Mutex::new(HashMap::new()),
    });
    let heartbeat = node.clone().map(|node| {
        let beating = Arc::clone(&state);
        tokio::spawn(node.heartbeat(move || beating.running()))
    });
    #[cfg(target_os = "linux")]
    if let Some(scopes) = state.secret_scopes.clone() {
        let mut reload = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        {
            Ok(signal) => signal,
            Err(_) => {
                eprintln!("ih2-sandboxd: registering secret policy reload failed");
                return std::process::ExitCode::FAILURE;
            }
        };
        let selected = Arc::clone(&state);
        tokio::spawn(async move {
            while reload.recv().await.is_some() {
                let path = selected
                    .opts
                    .egress_secrets_file
                    .as_ref()
                    .expect("configured policy");
                let _ = reload_secret_policy(&selected, &scopes, std::path::Path::new(path));
            }
        });
    }
    if let Some(interval) = state.opts.registration_reconcile_interval {
        tokio::spawn(reconcile_pending_registrations(
            Arc::downgrade(&state),
            interval,
        ));
    }
    tokio::spawn(expire(Arc::clone(&state)));
    if state.process.is_none() || is_wasm(&state) {
        tokio::spawn(adopt_built(Arc::clone(&state)));
        for size in state.opts.template_sizes.clone() {
            sized::want(&state, "base", size);
        }
        tokio::spawn(snapshots::follow_store(Arc::clone(&state)));
        tokio::spawn(machines::supervise(Arc::clone(&state)));
        tokio::spawn(pool::keep_full(Arc::clone(&state)));
    }
    if let Some(config) = state.opts.otlp.clone() {
        let pushed = Arc::clone(&state);
        tokio::spawn(ih2_cluster::otlp::push(
            config,
            state.node_id.clone(),
            Arc::clone(&state.metrics.otlp),
            move || node_exposition(&pushed),
        ));
    }
    tokio::spawn(telemetry::sample(Arc::clone(&state)));

    // The proxy, on its own port beside the control plane.
    //
    // `_proxy_shutdown` is load-bearing despite the name: a oneshot receiver
    // resolves when its sender is dropped, so dropping this stops the proxy.
    // Holding it until `main` returns is what keeps the proxy up. Deleting the
    // binding as unused would take the proxy down before the first request --
    // which is exactly how the proxy's own tests failed the first time they
    // were written.
    let (_proxy_shutdown, proxy_rx) = tokio::sync::oneshot::channel();
    let proxy_addr = std::net::SocketAddr::new(state.opts.bind_ip, proxy_port);
    // Mutual TLS, when configured, for both of this node's ports: only a
    // peer whose certificate the cluster's CA signed -- a control plane --
    // gets a handshake at all. It replaces --tls-cert/--tls-key, which
    // authenticate this end only.
    let mtls = match (
        &state.opts.mtls_ca,
        &state.opts.mtls_cert,
        &state.opts.mtls_key,
    ) {
        (None, None, None) => None,
        (Some(ca), Some(cert), Some(key)) => {
            let loaded = ih2_cluster::mtls::Mtls::load(
                std::path::Path::new(ca),
                std::path::Path::new(cert),
                std::path::Path::new(key),
                ih2_cluster::mtls::DEFAULT_NODE_NAME,
            )
            .and_then(|mtls| mtls.server_config());
            match loaded {
                Ok(config) => Some(config),
                Err(e) => {
                    eprintln!("ih2-sandboxd: mTLS: {e}");
                    return std::process::ExitCode::FAILURE;
                }
            }
        }
        _ => {
            eprintln!("ih2-sandboxd: --mtls-ca, --mtls-cert and --mtls-key go together");
            return std::process::ExitCode::FAILURE;
        }
    };
    if mtls.is_some()
        && state
            .opts
            .advertise_api
            .as_deref()
            .is_some_and(|api| !api.starts_with("https://"))
    {
        eprintln!("ih2-sandboxd: with mTLS, --advertise-api must be an https:// URL");
        return std::process::ExitCode::FAILURE;
    }
    let tls = match (&tls_cert, &tls_key) {
        _ if mtls.is_some() => mtls.clone(),
        (Some(cert), Some(key)) => {
            match sandbox_proxy::tls_config(std::path::Path::new(cert), std::path::Path::new(key)) {
                Ok(config) => Some(config),
                Err(e) => {
                    eprintln!("ih2-sandboxd: TLS: {e}");
                    return std::process::ExitCode::FAILURE;
                }
            }
        }
        (None, None) => None,
        // Half a TLS configuration is a mistake, and starting in plaintext
        // because one flag was missing is the wrong way to report it.
        _ => {
            eprintln!("ih2-sandboxd: --tls-cert and --tls-key must be given together");
            return std::process::ExitCode::FAILURE;
        }
    };
    let scheme = if tls.is_some() {
        "HTTP/2 over TLS"
    } else {
        "HTTP/2"
    };

    // A process sandbox's disk use, measured; one over its cap is paused.
    // Not where the kernel holds each sandbox to its own disk.
    if state.process.as_ref().is_some_and(|p| {
        p.disk_bytes.is_some() && p.disk_hold == process_backend::DiskHold::Measured
    }) {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(disk_cap::SWEEP_EVERY);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                disk_cap::sweep(&state).await;
            }
        });
    }

    // Where the kernel caps no sandbox's memory, it is measured instead.
    #[cfg(target_os = "linux")]
    if state
        .process
        .as_ref()
        .is_some_and(|p| p.wasm.is_none() && !p.enforce_memory)
    {
        eprintln!(
            "ih2-sandboxd: no cgroup memory limit here; each sandbox's memory is measured every \
             {} ms and its largest process killed when it is over",
            memory_watch::WATCH_EVERY.as_millis()
        );
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(memory_watch::WATCH_EVERY);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                memory_watch::sweep(&state).await;
            }
        });
    }

    // Where the kernel caps no sandbox's cores, they are measured instead.
    #[cfg(target_os = "linux")]
    if state
        .process
        .as_ref()
        .is_some_and(|p| p.wasm.is_none() && !p.enforce_cpu)
    {
        eprintln!(
            "ih2-sandboxd: no cgroup CPU limit here; each sandbox's CPU time is measured every \
             {} ms and its processes paused while it is over its cores",
            cpu_watch::WATCH_EVERY.as_millis()
        );
        cpu_watch::start(Arc::clone(&state));
    }

    // A shield is out of force the moment it expires; this measures that it
    // went, whether or not anything asked.
    {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    () = state.shields.guests.nudged() => {}
                }
                state.shields.tick();
                guest_shields::sweep(&state).await;
            }
        });
    }

    // The proxy asks the node, not the bare map, so that a request for a
    // paused sandbox can resume it.
    let routes: Arc<dyn sandbox_proxy::SandboxRoutes> = Arc::new(ResumingRoutes {
        preamble: proxy_preamble_policy(&state.opts),
        state: Arc::clone(&state),
    });
    tokio::spawn(async move {
        let result = match tls {
            Some(config) => sandbox_proxy::serve_tls(proxy_addr, routes, config, proxy_rx).await,
            None => sandbox_proxy::serve(proxy_addr, routes, proxy_rx).await,
        };
        if let Err(e) = result {
            tracing::error!("sandbox proxy on {proxy_addr} stopped: {e}");
        }
    });

    let app = Router::new()
        .route("/sandboxes", post(create_v1).get(list_sandboxes))
        .route("/registrations/pending", get(pending_registrations))
        // What current SDKs (2.51+) call: `NewSandboxV2`, the same fields
        // used here, secure-only -- which every sandbox here already is.
        .route("/v2/sandboxes", post(create_v2).get(list_sandboxes))
        .route("/sandboxes/{sandboxID}/connect", post(connect_sandbox))
        .route("/v2/sandboxes/{sandboxID}/connect", post(connect_sandbox))
        .route("/sandboxes/{sandboxID}/timeout", post(set_timeout))
        .route("/sandboxes/{sandboxID}/refreshes", post(refresh_sandbox))
        .route(
            "/sandboxes/{sandboxID}/registration/reconcile",
            post(reconcile_registration),
        )
        .route("/networks", post(networks::create).get(networks::list))
        .route(
            "/networks/{name}",
            get(networks::inspect).delete(networks::remove),
        )
        .route("/networks/{name}/connect", post(networks::connect))
        .route("/networks/{name}/disconnect", post(networks::disconnect))
        .merge(shields::router(&state.shields))
        // Daytona's API, 0.x under /api and 2.x under /api/v2: see daytona.rs.
        .merge(daytona::router())
        .route("/templates", get(list_templates).post(build_template_route))
        .route("/pool", get(pool_route))
        .route("/sandboxes/{sandboxID}/pause", post(pause_route))
        .route(
            "/sandboxes/{sandboxID}/standby",
            post(standby_route).get(standby_status_route),
        )
        .route("/sandboxes/{sandboxID}/resume", post(resume_route))
        .route("/sandboxes/{sandboxID}/fork", post(fork_route))
        .route("/sandboxes/{sandboxID}/reboot", post(reboot::route))
        .route("/sandboxes/{sandboxID}/resize", post(reboot::resize_route))
        .route("/sandboxes/{sandboxID}/owner", post(adopt_owner_route))
        .route("/sandboxes/{sandboxID}/snapshots", post(snapshots::create))
        .route(
            "/sandboxes/{sandboxID}/checkpoints",
            post(checkpoints::create).get(checkpoints::list),
        )
        .route(
            "/sandboxes/{sandboxID}/checkpoints/{name}",
            axum::routing::delete(checkpoints::delete),
        )
        .route(
            "/sandboxes/{sandboxID}/checkpoints/{name}/restore",
            post(checkpoints::restore),
        )
        .route(
            "/sandboxes/{sandboxID}/checkpoints/{name}/files",
            get(checkpoint_files::list),
        )
        .route(
            "/sandboxes/{sandboxID}/checkpoints/{name}/file",
            get(checkpoint_files::file),
        )
        .route(
            "/sandboxes/{sandboxID}/checkpoints/{name}/archive",
            get(checkpoint_files::archive),
        )
        .route("/snapshots", get(snapshots::list))
        .route(
            "/templates/{templateID}",
            axum::routing::delete(snapshots::delete),
        )
        .route(
            "/templates/{templateID}/shares/{team}",
            axum::routing::put(snapshots::share).delete(snapshots::unshare),
        )
        .route("/v3/templates", post(builds::request))
        .route(
            "/templates/{templateID}/files/{hash}",
            get(builds::file_link),
        )
        .route(
            "/v2/templates/{templateID}/builds/{buildID}",
            post(builds::start),
        )
        .route(
            "/v2/templates/{templateID}/extract",
            post(builds::extract_route),
        )
        .route(
            "/templates/{templateID}/builds/{buildID}/status",
            get(builds::status),
        )
        .route("/templates/aliases/{alias}", get(builds::alias))
        .merge(team_scoped_store_routes(
            event_store,
            state.team_attribution(),
        ))
        .route("/volumes", get(volumes::list).post(volumes::create))
        .route("/disks", get(disks::list).post(disks::create))
        .route("/machines", get(machines::list).post(machines::create))
        .route(
            "/machines/{name}",
            get(machines::get)
                .delete(machines::delete)
                .patch(machines::resize::patch),
        )
        .route("/machines/{name}/exec", post(machines::exec))
        .route(
            "/machines/{name}/exec/stream",
            post(machines::exec_stream::open),
        )
        .route("/machines/{name}/processes", get(machines::processes))
        .route(
            "/machines/{name}/runs",
            get(machines::runs::list).post(machines::runs::start),
        )
        .route("/machines/{name}/runs/{runID}", get(machines::runs::get))
        .route(
            "/machines/{name}/runs/{runID}/stdin",
            post(machines::runs::stdin),
        )
        .route(
            "/machines/{name}/runs/{runID}/signal",
            post(machines::runs::signal),
        )
        .route(
            "/machines/{name}/prompts",
            get(machines::prompts::list).post(machines::prompts::start),
        )
        .route(
            "/machines/{name}/prompts/{promptID}",
            get(machines::prompts::get),
        )
        .route(
            "/machines/{name}/prompts/{promptID}/interrupt",
            post(machines::prompts::interrupt),
        )
        .route("/machines/{name}/desktop", get(machines::desktop::get))
        .route(
            "/machines/{name}/desktop/screenshot",
            get(machines::desktop::screenshot),
        )
        .route(
            "/machines/{name}/desktop/actions",
            post(machines::desktop::act),
        )
        .route(
            "/machines/{name}/conversations",
            get(machines::conversations::list).post(machines::conversations::create),
        )
        .route(
            "/machines/{name}/conversations/{conversation}",
            get(machines::conversations::get).delete(machines::conversations::delete),
        )
        .route(
            "/machines/{name}/conversations/{conversation}/messages",
            post(machines::conversations::message),
        )
        .route(
            "/machines/{name}/conversations/{conversation}/transcript",
            get(machines::conversations::get_transcript),
        )
        .route(
            "/machines/{name}/conversations/{conversation}/interrupt",
            post(machines::conversations::interrupt),
        )
        .route(
            "/machines/{name}/ports",
            get(machines::ports::list).post(machines::ports::publish),
        )
        .route(
            "/machines/{name}/snapshots",
            get(machines::snapshots::list).post(machines::snapshots::take),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}",
            get(machines::snapshots::get).delete(machines::snapshots::delete),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/restore",
            post(machines::snapshots::restore),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/disk",
            get(machines::snapshots::disk),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/files",
            get(machines::snapshot_files::list),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/file",
            get(machines::snapshot_files::file),
        )
        .route(
            "/machines/{name}/snapshots/{snapshotID}/archive",
            get(machines::snapshot_files::archive_of),
        )
        .route(
            "/machines/{name}/ports/{hostPort}",
            axum::routing::delete(machines::ports::unpublish),
        )
        .route(
            "/machines/{name}/files",
            get(machines::files::get)
                .put(machines::files::put)
                // A file is the request's whole body, and larger than the
                // little a JSON request is allowed.
                .layer(axum::extract::DefaultBodyLimit::max(
                    machines::files::MAX_FILE,
                )),
        )
        .route(
            "/machines/{name}/console",
            get(machines::console).post(machines::console_input),
        )
        .route(
            "/machines/{name}/network/decisions",
            get(machines::network_decisions),
        )
        .route("/machines/{name}/{action}", post(machines::action))
        .route("/disks/{diskID}", get(disks::get).delete(disks::delete))
        .route(
            "/volumes/{volumeID}",
            get(volumes::get).delete(volumes::delete),
        )
        .route("/volumes/{volumeID}/token", post(volumes::rotate_token))
        .route("/sandboxes/{sandboxID}/exec", post(exec))
        .route(
            "/machines/{name}/ports/{hostPort}/reverse",
            get(machines::reverse_tunnel),
        )
        .route("/sandboxes/{sandboxID}/commands", get(history::list))
        .route("/sandboxes/{sandboxID}/commands/{n}", get(history::get))
        .route("/sandboxes/{sandboxID}/processes", get(sandbox_processes))
        .route(
            "/sandboxes/{sandboxID}/private-ports/{port}/tcp",
            get(forwards::private_tcp_tunnel),
        )
        .route(
            "/sandboxes/{sandboxID}/private-ports/{port}/udp",
            get(forwards::private_udp_tunnel),
        )
        .route(
            "/sandboxes/{sandboxID}/ports/{port}/reverse",
            get(forwards::reverse_tunnel),
        )
        .route(
            "/sandboxes/{sandboxID}/ports/{port}/tcp",
            get(forwards::tcp_tunnel),
        )
        .route(
            "/sandboxes/{sandboxID}/ports/{port}/udp",
            get(forwards::udp_tunnel),
        )
        .route(
            "/sandboxes/{sandboxID}/ports/{port}/udp6",
            get(forwards::udp_tunnel_ipv6),
        )
        .route("/sandboxes/metrics", get(telemetry::latest))
        .route("/sandboxes/{sandboxID}/metrics", get(telemetry::metrics))
        .route("/sandboxes/{sandboxID}/logs", get(telemetry::logs_v1))
        .route("/v2/sandboxes/{sandboxID}/logs", get(telemetry::logs_v2))
        .route(
            "/sandboxes/{sandboxID}",
            get(sandbox_detail).delete(destroy_sandbox),
        )
        .route("/sandboxes/{sandboxID}/network", put(update_network))
        .route(
            "/sandboxes/{sandboxID}/network/decisions",
            get(network_decisions),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            require_cluster_token,
        ))
        .route("/metrics", get(node_metrics))
        // No API key: the SDK sends none with an upload. The URL's token,
        // from the authenticated `GET` of the same path, stands in.
        .route("/templates/{templateID}/files/{hash}", put(builds::upload))
        // Daytona 0.x S3-compatible build context uploads: authenticated by
        // short-lived `x-amz-security-token` grants issued by `push-access`.
        .merge(daytona::public_router())
        // E2B's volume content API: each volume's own bearer token, which
        // the SDK's `Volume` sends in place of the API key.
        .route(
            "/volumecontent/{volumeID}/file",
            get(volumes::read_file).put(volumes::write_file),
        )
        .route(
            "/volumecontent/{volumeID}/dir",
            get(volumes::list_dir).post(volumes::make_dir),
        )
        .route(
            "/volumecontent/{volumeID}/path",
            get(volumes::stat)
                .patch(volumes::update)
                .delete(volumes::remove_path),
        )
        // Public: a verifier of a sandbox's token fetches these. In a
        // cluster the control planes serve the same, for every node.
        .route("/.well-known/jwks.json", get(node_jwks))
        .route(
            "/.well-known/openid-configuration",
            get(node_openid_configuration),
        )
        // Even "no such route" has to be JSON: the SDK parses the body of
        // every non-2xx reply before it looks at the status.
        .fallback(|uri: axum::http::Uri| async move {
            api_error(StatusCode::NOT_FOUND, format!("no route {uri}"))
        })
        .with_state(Arc::clone(&state));

    let addr = std::net::SocketAddr::new(state.opts.bind_ip, port);
    println!(
        "ih2-sandboxd: listening on {addr}, capacity {}{}",
        state.opts.capacity,
        node.as_ref()
            .map(|n| format!(", cluster node {}", n.id()))
            .unwrap_or_default()
    );
    println!(
        "  POST   /sandboxes                -- E2B-shaped (NewSandbox -> Sandbox), boots a real \
         VM and its own process.Process gRPC listener (port in the response's processPort)"
    );
    println!(
        "  POST   /sandboxes/{{id}}/exec     -- NOT E2B's envd protocol; a real exec_in_guest \
         (simpler than grpcurl-ing processPort)"
    );
    println!(
        "  POST   /sandboxes/{{id}}/connect  -- attach to an existing sandbox; what the E2B SDK's \
         Sandbox.connect() calls"
    );
    println!("  DELETE /sandboxes/{{id}}          -- stop the VM and its process.Process listener");
    println!("  PUT    /sandboxes/{{id}}/network  -- replace a running sandbox's egress rules");
    println!(
        "  POST   /sandboxes/{{id}}/pause    -- suspend to disk; connect or resume brings it back, and with autoResume so does a request through the proxy"
    );
    println!("  POST   /sandboxes/{{id}}/fork     -- checkpoint in place, start `count` copies");
    println!("  GET    /sandboxes/{{id}}/network/decisions -- NOT E2B's; the gateway's audit log");
    println!(
        "  POST   /networks                 -- NOT E2B's; create a network joining sandboxes on this node"
    );
    println!("  GET    /networks                 -- NOT E2B's; list this node's networks");
    println!("  GET    /networks/{{name}}         -- NOT E2B's; a network's members and addresses");
    println!("  DELETE /networks/{{name}}         -- NOT E2B's; remove a network");
    println!("  POST   /networks/{{name}}/connect    -- NOT E2B's; join a sandbox under an alias");
    println!("  POST   /networks/{{name}}/disconnect -- NOT E2B's; leave a network");
    println!("{network_line}");
    println!("{template_line}");
    println!();
    println!(
        "sandbox proxy on {proxy_addr} -- {scheme}, routed by the authority a client asks \
         for, as {ENVD_PORT}-<sandboxID>.<anything>"
    );
    println!(
        "  grpcurl -plaintext -authority {ENVD_PORT}-$SBX.local -H \"X-Access-Token: $TOKEN\" \
         -import-path crates/ih2-api/proto -proto process.proto \\"
    );
    println!("      -d '{{\"process\":{{\"cmd\":\"/bin/sh\",\"args\":[\"-c\",\"echo hi\"]}}}}' \\");
    println!("      localhost:{proxy_port} process.Process/Start");

    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ih2-sandboxd: could not bind {addr}: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    // Ctrl-C or SIGTERM ends the server gracefully, then the node leaves the
    // cluster at once instead of lingering until its TTL runs out -- which is
    // what makes scaling a cluster down a non-event.
    let served = match mtls {
        None => axum::serve(
            axum::serve::ListenerExt::tap_io(listener, ih2_api::tls::configure_api_socket),
            app,
        )
        .with_graceful_shutdown({
            let state = Arc::clone(&state);
            async move { drain_on_shutdown(&state).await }
        })
        .await
        .map_err(|e| e.to_string()),
        Some(config) => ih2_api::tls::serve_tls(
            listener,
            app,
            tokio_rustls::TlsAcceptor::from(Arc::new(config)),
            drain_on_shutdown(&state),
        )
        .await
        .map_err(|e| e.to_string()),
    };
    // With a shared store, a node going away pauses what it runs rather
    // than ending it: another node resumes each on its next request, so
    // draining a node loses no sandbox. Without one, everything ends --
    // paused ones too, whose snapshots are layered over a template this
    // process is about to delete.
    if state.store.is_some()
        && ((state.process.is_none() && !state.templates.read().is_empty()) || is_wasm(&state))
    {
        let running: Vec<String> = state.sandboxes.lock().keys().cloned().collect();
        for id in running {
            match pause_sandbox(&state, &id, false).await {
                Ok(()) => tracing::info!("paused {id} into the store for another node"),
                Err((_, e)) => tracing::warn!("could not pause {id} on the way out: {e}"),
            }
        }
    }
    let ids: Vec<String> = if state.store.is_some() && (state.process.is_none() || is_wasm(&state))
    {
        state.sandboxes.lock().keys().cloned().collect()
    } else {
        state
            .sandboxes
            .lock()
            .keys()
            .chain(state.paused.lock().keys())
            .cloned()
            .collect()
    };
    for id in ids {
        end_sandbox(&state, &id, "sandbox-deleted").await;
    }
    // Without a store, paused sandboxes and fork checkpoints were this
    // process's alone, and ended with it above.
    if state.store.is_none() {
        let _ = std::fs::remove_dir_all(&state.suspend_dir);
    }
    if let Some(heartbeat) = heartbeat {
        heartbeat.abort();
        let _ = heartbeat.await;
    }
    if let Some(node) = &node {
        if let Err(e) = node.leave().await {
            tracing::warn!("leaving the cluster: {e}");
        }
    }
    if let Err(e) = served {
        eprintln!("ih2-sandboxd: server error: {e}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    /// A node listens where it can be trusted to: loopback until it
    /// authenticates its callers, every address once it does, and anywhere
    /// else only when told, twice over, that open is meant.
    #[test]
    fn a_node_binds_loopback_until_it_authenticates_its_callers() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        // Standalone and unauthenticated: loopback, by default.
        assert_eq!(
            bind_address(None, false, false, None).unwrap(),
            ip("127.0.0.1")
        );
        // With a cluster token or mTLS: every address, so a control plane can dial it.
        assert_eq!(
            bind_address(None, true, false, None).unwrap(),
            ip("0.0.0.0")
        );
        // An explicit loopback or a named interface, with or without a token.
        assert_eq!(
            bind_address(Some("::1"), false, false, None).unwrap(),
            ip("::1")
        );
        assert_eq!(
            bind_address(Some("[::1]"), false, false, None).unwrap(),
            ip("::1")
        );
        assert_eq!(
            bind_address(Some("10.1.2.3"), true, false, None).unwrap(),
            ip("10.1.2.3")
        );
        // Beyond loopback with nothing to authenticate callers: refused...
        for beyond in ["0.0.0.0", "::", "10.1.2.3", "192.168.1.5"] {
            let err = bind_address(Some(beyond), false, false, None).unwrap_err();
            assert!(err.contains("--allow-unauthenticated"), "{beyond}: {err}");
        }
        // ...unless it is asked for in as many words.
        assert_eq!(
            bind_address(Some("0.0.0.0"), false, true, None).unwrap(),
            ip("0.0.0.0")
        );
        // Not an address.
        assert!(bind_address(Some("localhost"), false, false, None).is_err());
        assert!(bind_address(Some(""), true, false, None).is_err());
        // A clustered node that advertises a reachable address but would
        // listen on loopback could never be dialled: said at start.
        let err = bind_address(None, false, false, Some("http://10.0.0.7:3980")).unwrap_err();
        assert!(err.contains("advertises"), "{err}");
        assert!(bind_address(None, false, false, Some("http://127.0.0.1:3980")).is_ok());
        assert!(bind_address(None, false, false, Some("https://localhost:3980/")).is_ok());
        assert!(bind_address(None, true, false, Some("http://10.0.0.7:3980")).is_ok());
        assert!(bind_address(Some("0.0.0.0"), false, true, Some("http://10.0.0.7:3980")).is_ok());
    }

    /// The digest a client sends after `@` names the built image's file. A
    /// multibyte one used to panic the request (`&short[..16]` mid-character),
    /// and a path in it wrote outside the images directory.
    #[test]
    fn an_image_file_tag_is_safe_whatever_the_client_sent() {
        let hex = "0123456789ABCDEFfedcba9876543210";
        assert_eq!(image_file_tag(&format!("sha256:{hex}")), "0123456789abcdef");
        for hostile in [
            "sha256:ééééééééééééééééééé",
            "ééééééééééééééééééééé",
            "latest",
            "sha256:../../../../etc/cron.d/x0123456789",
            "sha256:",
            "",
            "日本語日本語日本語日本語日本語",
        ] {
            let tag = image_file_tag(hostile);
            assert_eq!(tag.len(), 16, "{hostile:?} -> {tag:?}");
            assert!(tag.bytes().all(|b| b.is_ascii_hexdigit()), "{tag:?}");
        }
    }

    /// A team's sandboxes try the team's Git credentials first, then the
    /// node's if shared; others get the node's if shared; nothing otherwise.
    #[test]
    fn a_sandbox_is_given_its_teams_git_credentials_before_the_nodes() {
        use ih2_cluster::ownership::TeamId;
        let team = |n: &str| TeamId::parse(n).unwrap();
        let node = [git_repos::Credential::new("https://git.example/", "node:one").unwrap()];
        let red = (
            team("red"),
            git_repos::Credential::new("https://git.example/red/", "red:two").unwrap(),
        );
        let auth = |c: &Option<Arc<ih2_net::host_credentials::HostCredentials>>, path: &str| {
            c.as_ref()
                .and_then(|c| c.authorization_for("git.example", 443, path))
                .map(|v| v.to_str().unwrap().to_string())
        };
        let basic = |s: &str| format!("Basic {}", ih2_guest_agent::b64::encode(s.as_bytes()));

        let shared = HostGit::build(true, &node, std::slice::from_ref(&red)).unwrap();
        let reds = shared.for_team(Some(&team("red")));
        assert_eq!(auth(&reds, "/red/x"), Some(basic("red:two")));
        assert_eq!(
            auth(&reds, "/other/x"),
            Some(basic("node:one")),
            "the node's for the rest"
        );
        for other in [Some(team("blue")), None] {
            let got = shared.for_team(other.as_ref());
            assert_eq!(auth(&got, "/red/x"), Some(basic("node:one")), "not red's");
        }

        // Not shared: only the team's own, and nothing for anyone else.
        let private = HostGit::build(false, &node, std::slice::from_ref(&red)).unwrap();
        let reds = private.for_team(Some(&team("red")));
        assert_eq!(auth(&reds, "/red/x"), Some(basic("red:two")));
        assert_eq!(auth(&reds, "/other/x"), None, "the node's is not shared");
        assert!(private.for_team(Some(&team("blue"))).is_none());
        assert!(private.for_team(None).is_none());

        // Sharing needs a credential to share.
        assert!(HostGit::build(true, &[], &[]).is_err());
    }

    use super::*;

    /// A refresh moves a sandbox's end out to `duration` seconds from now and
    /// never brings it in; its duration is an integer from 0 to 3600, with
    /// the default when none is given, and the 24-hour cap still applies.
    #[test]
    fn a_refresh_extends_a_sandboxes_life_and_never_shortens_it() {
        let now = 1_000_000;
        // Later than the current end: the end moves out.
        assert_eq!(refreshed_end_ms(now + 60_000, now, 300), now + 300_000);
        // Sooner than the current end: the current end stands.
        assert_eq!(refreshed_end_ms(now + 600_000, now, 60), now + 600_000);
        assert_eq!(refreshed_end_ms(now + 600_000, now, 0), now + 600_000);
        // The 24-hour cap on a lifetime holds even for a huge duration.
        assert_eq!(
            refreshed_end_ms(0, now, u64::MAX),
            now + MAX_TIMEOUT_SECS * 1000
        );

        assert_eq!(refresh_duration(b"").unwrap(), 300, "no body: the default");
        assert_eq!(refresh_duration(b" \n").unwrap(), 300);
        assert_eq!(refresh_duration(b"{}").unwrap(), 300);
        assert_eq!(refresh_duration(br#"{"duration":null}"#).unwrap(), 300);
        assert_eq!(refresh_duration(br#"{"duration":0}"#).unwrap(), 0);
        assert_eq!(refresh_duration(br#"{"duration":3600}"#).unwrap(), 3600);
        for refused in [
            &br#"{"duration":3601}"#[..],
            br#"{"duration":-1}"#,
            br#"{"duration":1.5}"#,
            br#"{"duration":"60"}"#,
            b"[1,2]",
            b"{",
        ] {
            assert!(
                refresh_duration(refused).is_err(),
                "{:?} must be refused",
                String::from_utf8_lossy(refused)
            );
        }
    }

    fn exec_req(json: serde_json::Value) -> ExecRequest {
        serde_json::from_value(json).unwrap()
    }
    fn exec_parts(json: serde_json::Value) -> Result<(String, Vec<String>, String), String> {
        let r = exec_req(json);
        exec_program(r.cmd, r.args, r.argv)
    }

    #[test]
    fn a_missing_shell_is_told_apart_from_other_exec_failures() {
        assert!(guest_has_no_shell(
            "Script error: the guest agent could not run /bin/sh: could not start /bin/sh: \
             No such file or directory (os error 2)"
        ));
        assert!(!guest_has_no_shell(
            "the guest agent could not run /bin/true: could not start /bin/true: \
             No such file or directory (os error 2)"
        ));
        assert!(!guest_has_no_shell(
            "could not start /bin/sh: Permission denied (os error 13)"
        ));
        assert!(!guest_has_no_shell("Timeout: no answer from a guest agent"));
    }

    #[test]
    fn exec_cmd_still_runs_through_sh_dash_c() {
        let (program, args, line) =
            exec_parts(json!({"cmd": "echo \"$1\"", "args": ["a", "b"]})).unwrap();
        assert_eq!(program, "/bin/sh");
        assert_eq!(args, ["-c", "echo \"$1\"", "a", "b"]);
        assert_eq!(line, "echo \"$1\" a b");
    }

    #[test]
    fn exec_argv_alone_runs_the_program_directly() {
        let (program, args, line) =
            exec_parts(json!({"argv": ["/bin/ih2-urltrace", "http://x/;id", "--timeout", "5"]}))
                .unwrap();
        assert_eq!(program, "/bin/ih2-urltrace");
        assert_eq!(args, ["http://x/;id", "--timeout", "5"]);
        assert_eq!(line, "/bin/ih2-urltrace http://x/;id --timeout 5");
        assert!(exec_parts(json!({"argv": ["/bin/true"]})).is_ok());
    }

    #[test]
    fn exec_needs_exactly_one_of_cmd_and_argv() {
        let both = exec_parts(json!({"cmd": "true", "argv": ["/bin/true"]})).unwrap_err();
        assert!(both.contains("not both"), "{both}");
        let neither = exec_parts(json!({"timeout_secs": 3})).unwrap_err();
        assert!(
            neither.contains("\"cmd\"") && neither.contains("\"argv\""),
            "{neither}"
        );
        // Arguments beside argv would be a second, unchecked place for them.
        assert!(exec_parts(json!({"argv": ["/bin/true"], "args": ["x"]})).is_err());
    }

    #[test]
    fn exec_argv_is_bounded_and_absolute() {
        let err = |v: serde_json::Value| exec_parts(v).unwrap_err();
        assert!(err(json!({"argv": []})).contains("empty"));
        assert!(err(json!({"argv": ["bin/true"]})).contains("absolute"));
        assert!(err(json!({"argv": ["true"]})).contains("absolute"));
        assert!(err(json!({"argv": [""]})).contains("absolute"));
        let long = "a".repeat(EXEC_ARGV_MAX_ELEMENT_BYTES + 1);
        assert!(err(json!({"argv": ["/bin/true", long]})).contains("longer"));
        let ok = "a".repeat(EXEC_ARGV_MAX_ELEMENT_BYTES);
        assert!(exec_parts(json!({"argv": ["/bin/true", ok]})).is_ok());
        let many: Vec<String> = std::iter::once("/bin/true".to_string())
            .chain((0..EXEC_ARGV_MAX_ELEMENTS).map(|i| i.to_string()))
            .collect();
        assert!(err(json!({"argv": many})).contains("elements"));
        let at_limit: Vec<String> = std::iter::once("/bin/true".to_string())
            .chain((1..EXEC_ARGV_MAX_ELEMENTS).map(|i| i.to_string()))
            .collect();
        assert!(exec_parts(json!({"argv": at_limit})).is_ok());
        assert!(err(json!({"argv": ["/bin/true", "a\u{0}b"]})).contains("NUL"));
    }

    #[test]
    fn creator_context_requires_authenticated_cluster_and_one_valid_header() {
        use ih2_cluster::ownership::OWNER_HEADER;
        let mut headers = HeaderMap::new();
        assert!(creator_owner(&headers, false, false).unwrap().is_none());
        headers.insert(OWNER_HEADER, "principal-a".parse().unwrap());
        for (clustered, authenticated) in [(false, false), (false, true), (true, false)] {
            assert_eq!(
                creator_owner(&headers, clustered, authenticated)
                    .unwrap_err()
                    .0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        assert_eq!(
            creator_owner(&headers, true, true)
                .unwrap()
                .unwrap()
                .as_str(),
            "principal-a"
        );
        headers.append(OWNER_HEADER, "principal-b".parse().unwrap());
        assert_eq!(
            creator_owner(&headers, true, true).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        headers.insert(OWNER_HEADER, "bad/owner".parse().unwrap());
        assert_eq!(
            creator_owner(&headers, true, true).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }

    /// The team header, under the owner header's rules: only from an
    /// authenticated control plane, exactly once, and a valid label.
    #[test]
    fn team_context_requires_authenticated_cluster_and_one_valid_header() {
        use ih2_cluster::ownership::TEAM_HEADER;
        let mut headers = HeaderMap::new();
        assert!(creator_team(&headers, true, true).unwrap().is_none());
        headers.insert(TEAM_HEADER, "red".parse().unwrap());
        for (clustered, authenticated) in [(false, false), (false, true), (true, false)] {
            assert_eq!(
                creator_team(&headers, clustered, authenticated)
                    .unwrap_err()
                    .0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        assert_eq!(
            creator_team(&headers, true, true)
                .unwrap()
                .unwrap()
                .as_str(),
            "red"
        );
        headers.append(TEAM_HEADER, "blue".parse().unwrap());
        assert_eq!(
            creator_team(&headers, true, true).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        headers.insert(TEAM_HEADER, "bad/team".parse().unwrap());
        assert_eq!(
            creator_team(&headers, true, true).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn registration_reconciliation_requires_each_requests_cluster_credential() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            authorize_registration_reconciliation(&headers, false, Some("owned-token"))
                .unwrap_err()
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            authorize_registration_reconciliation(&headers, true, None)
                .unwrap_err()
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            authorize_registration_reconciliation(&headers, true, Some("owned-token"))
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        headers.insert(CLUSTER_TOKEN_HEADER, "wrong-token".parse().unwrap());
        assert_eq!(
            authorize_registration_reconciliation(&headers, true, Some("owned-token"))
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        headers.insert(CLUSTER_TOKEN_HEADER, "owned-token".parse().unwrap());
        assert!(authorize_registration_reconciliation(&headers, true, Some("owned-token")).is_ok());
    }
    use ih2_net::network_policy::AddressVerdict;

    fn allowing_everything() -> SandboxNetworkConfig {
        SandboxNetworkConfig {
            allow_out: vec!["0.0.0.0/0".into()],
            ..SandboxNetworkConfig::default()
        }
    }

    /// The daemon's policies carry the operator's grant: none by default, so
    /// a tenant's `0.0.0.0/0` reaches the internet and not the cluster store.
    #[test]
    fn a_tenant_rule_opens_reserved_ranges_only_as_the_operator_allows() {
        let store: std::net::IpAddr = "10.0.3.7".parse().unwrap();
        let public: std::net::IpAddr = "93.184.216.34".parse().unwrap();

        let policy = policy_from(None, Some(&allowing_everything()), Verdict::Deny, &[]).unwrap();
        assert_eq!(
            policy.decide_address(store),
            AddressVerdict::Deny("reserved address")
        );
        assert_eq!(
            policy.decide_address(public),
            AddressVerdict::Allow("allowOut address")
        );

        let grant = [Cidr::parse("10.0.3.0/24").unwrap()];
        let policy =
            policy_from(None, Some(&allowing_everything()), Verdict::Deny, &grant).unwrap();
        assert_eq!(
            policy.decide_address(store),
            AddressVerdict::Allow("allowOut address")
        );
    }
    #[test]
    fn named_cluster_creation_requires_valid_authenticated_operation_context() {
        let metadata = BTreeMap::from([("ih.name".into(), "guest".into())]);
        let mut headers = HeaderMap::new();
        assert_eq!(
            named_creation_operation(&headers, &metadata, true, true)
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        headers.insert(
            NAME_OPERATION_HEADER,
            "invalid-private-token".parse().unwrap(),
        );
        let error = named_creation_operation(&headers, &metadata, true, true).unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert!(!error.1.contains("invalid-private-token"));
        let owner = NameReservation::pending(SandboxName::parse("guest").unwrap());
        headers.insert(
            NAME_OPERATION_HEADER,
            owner.operation_token().parse().unwrap(),
        );
        assert_eq!(
            named_creation_operation(&headers, &metadata, true, false)
                .unwrap_err()
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let operation = named_creation_operation(&headers, &metadata, true, true)
            .unwrap()
            .unwrap();
        assert!(owner.matches_pending_operation(&operation));
        assert_eq!(
            named_creation_operation(&headers, &BTreeMap::new(), true, true)
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        let invalid = BTreeMap::from([("ih.name".into(), "bad name".into())]);
        assert_eq!(
            named_creation_operation(&headers, &invalid, true, true)
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn standalone_metadata_names_and_unnamed_cluster_requests_keep_their_protocol() {
        let metadata = BTreeMap::from([("ih.name".into(), "guest".into())]);
        let mut headers = HeaderMap::new();
        assert!(named_creation_operation(&headers, &metadata, false, false)
            .unwrap()
            .is_none());
        assert!(
            named_creation_operation(&headers, &BTreeMap::new(), true, false)
                .unwrap()
                .is_none()
        );
        headers.insert(NAME_OPERATION_HEADER, "untrusted".parse().unwrap());
        assert_eq!(
            named_creation_operation(&headers, &metadata, false, false)
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[cfg(test)]
mod backup_lock_tests {
    use super::SnapshotStore;

    #[test]
    fn nodes_share_store_lock_and_exclude_offline_backup_until_all_stop() {
        let dir = tempfile::tempdir().unwrap();
        let a = SnapshotStore::open(dir.path()).unwrap();
        let b = SnapshotStore::open(dir.path()).unwrap();
        let exclusive = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.path().join(".backup.lock"))
            .unwrap();
        assert!(exclusive.try_lock().is_err());
        drop(a);
        assert!(exclusive.try_lock().is_err());
        drop(b);
        exclusive.try_lock().unwrap();
        assert!(SnapshotStore::open(dir.path()).is_err());
        exclusive.unlock().unwrap();
        assert!(SnapshotStore::open(dir.path()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn store_lock_refuses_symlink_without_modifying_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"preserve").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(".backup.lock")).unwrap();
        assert!(SnapshotStore::open(dir.path()).is_err());
        assert_eq!(std::fs::read(target).unwrap(), b"preserve");
    }
}

#[cfg(test)]
mod adoption_claim_tests {
    use super::*;
    #[test]
    fn pending_pages_preserve_all_ids_and_exclude_capability_fields() {
        let rows: Vec<_> = (0..65)
            .rev()
            .map(|i| (format!("sbx-{i:03}"), "unnamed"))
            .collect();
        let mut cursor = None;
        let mut ids = Vec::new();
        let mut lengths = Vec::new();
        loop {
            let page = pending_registration_page(rows.clone(), cursor.as_deref());
            let values = page["registrations"].as_array().unwrap();
            lengths.push(values.len());
            for row in values {
                assert_eq!(row.as_object().unwrap().len(), 2);
                ids.push(row["sandboxID"].as_str().unwrap().to_owned());
            }
            cursor = page["nextCursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(lengths, vec![32, 32, 1]);
        assert_eq!(
            ids,
            (0..65).map(|i| format!("sbx-{i:03}")).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn real_proxy_resolution_refusal_preserves_paused_value() {
        let network = SandboxNetworkConfig {
            egress_proxy: Some(SandboxEgressProxyConfig {
                address: "localhost:1080".into(),
                username: None,
                password: None,
            }),
            ..SandboxNetworkConfig::default()
        };
        let (paused, result) = protected_paused_lookup(
            vec![0, 255, 42],
            |_| panic!("completed refusal must use caller cleanup"),
            resolve_egress_proxy(false, Some(&network)),
        )
        .await;
        assert_eq!(paused, vec![0, 255, 42]);
        assert!(result.err().unwrap().contains("private or internal range"));
    }
    #[tokio::test]
    async fn real_proxy_resolution_operator_override_preserves_paused_value() {
        let network = SandboxNetworkConfig {
            egress_proxy: Some(SandboxEgressProxyConfig {
                address: "localhost:1080".into(),
                username: None,
                password: None,
            }),
            ..SandboxNetworkConfig::default()
        };
        let (paused, result) = protected_paused_lookup(
            vec![0, 255, 42],
            |_| panic!("completed lookup must not roll back"),
            resolve_egress_proxy(true, Some(&network)),
        )
        .await;
        assert_eq!(paused, vec![0, 255, 42]);
        assert!(result.unwrap().is_some());
    }

    #[tokio::test]
    async fn cancelled_lookup_restores_owned_paused_value() {
        let restored = Arc::new(Mutex::new(None));
        let output = restored.clone();
        let ready = Arc::new(tokio::sync::Notify::new());
        let signal = ready.clone();
        let task = tokio::spawn(async move {
            protected_paused_lookup(
                vec![0, 255, 42],
                move |value| {
                    *output.lock() = Some(value);
                },
                async {
                    signal.notify_one();
                    std::future::pending::<()>().await;
                },
            )
            .await
        });
        ready.notified().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(*restored.lock(), Some(vec![0, 255, 42]));
    }
    #[tokio::test]
    async fn completed_lookup_returns_paused_value_without_rollback() {
        let (value, result) = protected_paused_lookup(
            vec![0, 255, 42],
            |_| panic!("completion must not roll back"),
            async { Err::<(), _>("unavailable") },
        )
        .await;
        assert_eq!(value, vec![0, 255, 42]);
        assert_eq!(result, Err("unavailable"));
    }

    #[tokio::test]
    async fn completed_lookup_keeps_claim_for_caller_cleanup() {
        let directory = tempfile::tempdir().unwrap();
        let store = SnapshotStore::open(directory.path()).unwrap();
        let path = store.paused_dir().join("sbx-lookup.json.claimed-node");
        std::fs::write(&path, b"preserved-description").unwrap();
        let claim = SnapshotClaim {
            store: &store,
            id: "sbx-lookup",
            path: path.clone(),
            released: false,
        };
        let result =
            protected_snapshot_lookup(Some(claim), async { Err::<(), _>("lookup failed") }).await;
        assert_eq!(result, Err("lookup failed"));
        assert!(!store.meta("sbx-lookup").exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"preserved-description");
        store.release("sbx-lookup", &path);
        assert_eq!(
            std::fs::read(store.meta("sbx-lookup")).unwrap(),
            b"preserved-description"
        );
    }

    #[tokio::test]
    async fn cancelled_protected_lookup_returns_paused_description() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(SnapshotStore::open(directory.path()).unwrap());
        let path = store.paused_dir().join("sbx-adoption.json.claimed-node");
        std::fs::write(&path, b"preserved-description").unwrap();
        let ready = Arc::new(tokio::sync::Notify::new());
        let task_store = store.clone();
        let task_ready = ready.clone();
        let task = tokio::spawn(async move {
            let claim = SnapshotClaim {
                store: &task_store,
                id: "sbx-adoption",
                path,
                released: false,
            };
            protected_snapshot_lookup(Some(claim), async {
                task_ready.notify_one();
                std::future::pending::<()>().await;
            })
            .await;
        });
        ready.notified().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            std::fs::read(store.meta("sbx-adoption")).unwrap(),
            b"preserved-description"
        );
    }

    #[test]
    fn paused_meta_wasm_flag_defaults_false_and_store_uses_matching_extension() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::open(dir.path()).unwrap();

        let descriptor = SandboxResponse {
            template_id: "base".into(),
            sandbox_id: "sbx-wasm1".into(),
            client_id: "sbx-wasm1".into(),
            envd_version: ENVD_VERSION.into(),
            process_port: 49983,
            envd_host: "49983-sbx-wasm1".into(),
            proxy_port: 8080,
            envd_access_token: "tok".into(),
        };
        let record = SandboxRecord {
            owner_id: None,
            team_id: None,
            sandbox_id: "sbx-wasm1".into(),
            node_id: "node-a".into(),
            template_id: "base".into(),
            started_at_ms: 1,
            end_at_ms: 2,
            cpu_count: 1,
            memory_mb: 256,
            metadata: BTreeMap::new(),
            envd_version: ENVD_VERSION.into(),
            descriptor: serde_json::json!({}),
            paused: true,
            portable: true,
            volume_mounts: Vec::new(),
            wasm: false,
        };

        // VM metadata omits `"wasm"` and defaults to `wasm = false` on older records.
        let vm_meta = PausedMeta {
            descriptor: descriptor.clone(),
            record: record.clone(),
            lifecycle: Lifecycle::default(),
            network: None,
            history: Vec::new(),
            history_off: false,
            wasm: false,
        };
        let vm_json = serde_json::to_string(&vm_meta).unwrap();
        assert!(!vm_json.contains("\"wasm\""), "{vm_json}");
        let vm_back: PausedMeta = serde_json::from_str(&vm_json).unwrap();
        assert!(!vm_back.wasm);

        // Wasm metadata serializes `"wasm":true` and uses `.iusnap` in `paused/`.
        let wasm_meta = PausedMeta {
            wasm: true,
            ..vm_meta
        };
        let wasm_json = serde_json::to_string(&wasm_meta).unwrap();
        assert!(wasm_json.contains("\"wasm\":true"), "{wasm_json}");
        store.put("sbx-wasm1", &wasm_meta).unwrap();
        let snap_path = store.snapshot_for("sbx-wasm1", true);
        assert!(snap_path.ends_with("sbx-wasm1.iusnap"));
        assert!(store
            .snapshot_for("sbx-wasm1", false)
            .ends_with("sbx-wasm1.snap"));
        std::fs::write(&snap_path, b"iusnap-bytes").unwrap();
        let (claimed, loaded) = store.claim("sbx-wasm1", "node-b").expect("claim");
        assert!(loaded.wasm);
        store.finish_for("sbx-wasm1", &claimed, loaded.wasm);
        assert!(!claimed.exists());
        assert!(!snap_path.exists());
    }
}

#[cfg(test)]
mod registration_worker_tests {
    use super::*;

    #[test]
    fn intervals_are_bounded() {
        for invalid in ["0", "3601", "-1", "abc", "18446744073709551616"] {
            assert!(parse_registration_reconcile_interval(invalid).is_err());
        }
        assert_eq!(
            parse_registration_reconcile_interval("1").unwrap(),
            Duration::from_secs(1)
        );
        assert_eq!(
            parse_registration_reconcile_interval("3600").unwrap(),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn persistent_failures_do_not_starve_later_registrations() {
        let ids: Vec<_> = (0..65).rev().map(|i| format!("sandbox-{i:03}")).collect();
        let first = registration_reconcile_batch(ids.clone(), None);
        let second = registration_reconcile_batch(ids.clone(), first.last().map(String::as_str));
        let third = registration_reconcile_batch(ids, second.last().map(String::as_str));
        assert_eq!(first.len(), 32);
        assert_eq!(second.len(), 32);
        assert_eq!(third[0], "sandbox-064");
        assert_eq!(third[1], "sandbox-000");
        let seen: std::collections::HashSet<_> =
            first.into_iter().chain(second).chain(third).collect();
        assert_eq!(seen.len(), 65);
        assert!(registration_reconcile_batch(Vec::new(), Some("gone")).is_empty());
    }
}

#[cfg(test)]
mod startup_cleanup_tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_aborts_unregistered_network_task() {
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            entered.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        waiting.await.unwrap();
        let cleanup = StartupVmCleanup {
            vm: None,
            network_abort: Some(task.abort_handle()),
        };
        drop(cleanup);
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn handoff_retains_registered_network_task() {
        let task = tokio::spawn(std::future::pending::<()>());
        let mut cleanup = StartupVmCleanup {
            vm: None,
            network_abort: Some(task.abort_handle()),
        };
        cleanup.disarm();
        drop(cleanup);
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    async fn guest(name: &str) -> Arc<AgentVM> {
        let kernel =
            std::env::var("IH_STARTUP_CLEANUP_KERNEL").expect("owned test kernel required");
        let initrd = std::env::var("IH_STARTUP_CLEANUP_INITRD").expect("owned test image required");
        let mut capabilities = CapabilitySet::default();
        capabilities.add(Capability::GuestExec);
        let vm = AgentVM::builder()
            .name(name.to_string())
            .cpu_cores(1)
            .memory_mb(1024)
            .capabilities(capabilities)
            .boot_linux(
                &kernel,
                Some(&initrd),
                guest_cmdline(false, GuestTransport::Mmio),
            )
            .build()
            .await
            .expect("build owned KVM guest");
        vm.attach_guest_channel(42).await.unwrap();
        use ih2_core::{Device, SerialDevice};
        let mut console = SerialDevice::new("COM1".to_string(), 0x3F8);
        console.init().await.unwrap();
        vm.vm()
            .devices()
            .register_device("COM1", Arc::new(tokio::sync::RwLock::new(console)))
            .await
            .unwrap();
        vm.vm()
            .devices()
            .register_io_port_range("COM1".to_string(), 0x3F8, 0x3FF)
            .await
            .unwrap();
        vm.launch().await.unwrap();
        Arc::new(vm)
    }

    #[tokio::test]
    #[ignore = "requires explicit owned Linux/KVM kernel and image"]
    async fn startup_cleanup_kvm_cancellation_stops_unregistered_guests() {
        for ready in [false, true] {
            let vm = guest(if ready {
                "cleanup-ready"
            } else {
                "cleanup-launching"
            })
            .await;
            if ready {
                vm.ping_guest(Duration::from_secs(15)).await.unwrap();
            }
            let cleanup = StartupVmCleanup::new(Arc::clone(&vm));
            let (entered, waiting) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                let _cleanup = cleanup;
                entered.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            waiting.await.unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            tokio::time::timeout(Duration::from_secs(5), async {
                while vm.state() != ih2_core::VMState::Stopped {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("canceled guest stopped");
        }
    }

    #[tokio::test]
    #[ignore = "requires explicit owned Linux/KVM kernel and image"]
    async fn startup_cleanup_kvm_handoff_keeps_registered_guest_running() {
        let vm = guest("cleanup-handoff").await;
        vm.ping_guest(Duration::from_secs(15)).await.unwrap();
        let mut cleanup = StartupVmCleanup::new(Arc::clone(&vm));
        cleanup.disarm();
        drop(cleanup);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(vm.state(), ih2_core::VMState::Running);
        vm.ping_guest(Duration::from_secs(5)).await.unwrap();
        vm.stop().await.unwrap();
        assert_eq!(vm.state(), ih2_core::VMState::Stopped);
    }
}

#[cfg(test)]
mod decisions_json_tests {
    use super::*;
    use ih2_net::gateway::{Decision, DecisionSnapshot, GatewayStats};

    #[test]
    fn decisions_json_carries_seq_at_recorded_and_dropped() {
        let at = std::time::UNIX_EPOCH + Duration::from_millis(1_700_000_123_456);
        let log = DecisionSnapshot {
            decisions: vec![Decision {
                seq: 7,
                at,
                kind: "dns",
                destination: "10.0.2.2:53".parse().unwrap(),
                name: Some("example.com".into()),
                verdict: Verdict::Allow,
                reason: "allowed".into(),
            }],
            recorded: 900,
            dropped: 899,
        };
        let v = decisions_json(log, GatewayStats::default());
        assert_eq!(v["recorded"], 900);
        assert_eq!(v["dropped"], 899);
        let d = &v["decisions"][0];
        assert_eq!(d["seq"], 7);
        assert_eq!(d["at"], 1_700_000_123_456_u64);
        // Existing fields keep their names and meanings.
        assert_eq!(d["kind"], "dns");
        assert_eq!(d["destination"], "10.0.2.2:53");
        assert_eq!(d["name"], "example.com");
        assert_eq!(d["verdict"], "allow");
        assert_eq!(d["reason"], "allowed");
        assert_eq!(v["stats"]["dnsRefused"], 0);
    }
}

/// The team header on the store-backed routes a node serves: a team sees
/// its own environments, webhooks and usage and no other team's, and a
/// caller without the header sees what an administrator sees.
#[cfg(test)]
mod team_scope_tests {
    use super::*;
    use ih2_cluster::model::{now_ms, ClusterEvent};
    use ih2_cluster::ownership::{TeamId, TEAM_HEADER};
    use ih2_cluster::store::{ClusterStore, MemoryStore};
    use serde_json::Value;

    /// The routes as `main` mounts them, on a clustered node whose control
    /// plane authenticated.
    async fn serve() -> (String, Arc<dyn ClusterStore>) {
        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        let attribution = TeamAttribution {
            clustered: true,
            authenticated_cluster: true,
        };
        let app: Router = team_scoped_store_routes(Arc::clone(&store), attribution);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, store)
    }

    async fn call(
        base: &str,
        method: &str,
        path: &str,
        team: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = ih2_tls::http_client_new().request(
            reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
            format!("{base}{path}"),
        );
        if let Some(team) = team {
            request = request.header(TEAM_HEADER, team);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
        let bytes = response.bytes().await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn names(listed: &Value) -> Vec<String> {
        let mut names: Vec<String> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_team_reaches_only_its_own_environments() {
        let (base, _store) = serve().await;
        let (status, _) = call(
            &base,
            "PUT",
            "/environments/alpha",
            Some("red"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = call(
            &base,
            "PUT",
            "/environments/beta",
            Some("blue"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        for (path, team) in [
            ("/environments/beta", "red"),
            ("/environments/alpha", "blue"),
        ] {
            let (status, _) = call(&base, "GET", path, Some(team), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{team} reads {path}");
        }
        let (status, _) = call(&base, "DELETE", "/environments/alpha", Some("blue"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "blue deletes red's");
        let (status, _) = call(&base, "GET", "/environments/alpha", Some("red"), None).await;
        assert_eq!(status, StatusCode::OK, "red's survives blue's delete");
        let (_, red) = call(&base, "GET", "/environments", Some("red"), None).await;
        assert_eq!(names(&red), vec!["alpha".to_owned()]);
        let (_, blue) = call(&base, "GET", "/environments", Some("blue"), None).await;
        assert_eq!(names(&blue), vec!["beta".to_owned()]);
        // Without a team, the environments that have none: never a team's.
        let (_, teamless) = call(&base, "GET", "/environments", None, None).await;
        assert!(names(&teamless).is_empty(), "{teamless}");
    }

    #[tokio::test]
    async fn a_team_reaches_only_its_own_webhooks() {
        let (base, _store) = serve().await;
        let hook = json!({
            "name": "ops",
            "url": "https://hooks.example.com/ops",
            "events": ["sandbox.lifecycle.created"],
            "signatureSecret": "s".repeat(16),
        });
        let (status, made) = call(&base, "POST", "/events/webhooks", Some("red"), Some(hook)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = made["id"].as_str().unwrap().to_owned();
        let own = format!("/events/webhooks/{id}");
        for path in [
            own.clone(),
            format!("{own}/deliveries"),
            format!("{own}/stats"),
        ] {
            let (status, _) = call(&base, "GET", &path, Some("blue"), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "blue reads {path}");
        }
        let (status, _) = call(&base, "DELETE", &own, Some("blue"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "blue deletes red's webhook");
        let (_, blue) = call(&base, "GET", "/events/webhooks", Some("blue"), None).await;
        assert!(!blue.to_string().contains(&id), "{blue}");
        let (_, red) = call(&base, "GET", "/events/webhooks", Some("red"), None).await;
        assert!(red.to_string().contains(&id), "{red}");
        // A caller without a team is an administrator: every team's webhook.
        let (_, admin) = call(&base, "GET", "/events/webhooks", None, None).await;
        assert!(admin.to_string().contains(&id), "{admin}");
        let (status, _) = call(&base, "DELETE", &own, Some("red"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn a_team_reads_only_its_own_usage() {
        let (base, store) = serve().await;
        for (sandbox, team) in [("sbx-red", "red"), ("sbx-blue", "blue")] {
            let mut event = ClusterEvent::new("sandbox-created", "n1", Some(sandbox));
            event.at_ms = now_ms() - 60_000;
            event.team_id = Some(TeamId::parse(team).unwrap());
            event.template_id = Some("base".into());
            event.data = Some(json!({"ih_usage": {
                "vcpuCount": 1, "memoryMB": 512, "running": true, "ownerId": "key-a",
            }}));
            store.publish(&event).await.unwrap();
        }
        let now = now_ms();
        let window = format!("/usage?from={}&to={}", now - 3_600_000, now);
        let keys = |answer: &Value| -> Vec<String> {
            answer["groups"]
                .as_array()
                .unwrap()
                .iter()
                .map(|g| g["key"].as_str().unwrap().to_owned())
                .collect()
        };
        let (status, red) = call(&base, "GET", &window, Some("red"), None).await;
        assert_eq!(status, StatusCode::OK, "{red}");
        assert_eq!(keys(&red), vec!["sbx-red".to_owned()]);
        let (_, blue) = call(&base, "GET", &window, Some("blue"), None).await;
        assert_eq!(keys(&blue), vec!["sbx-blue".to_owned()]);
        let (_, admin) = call(&base, "GET", &window, None, None).await;
        let mut both = keys(&admin);
        both.sort();
        assert_eq!(both, vec!["sbx-blue".to_owned(), "sbx-red".to_owned()]);
    }
}

/// Real two-node `--backend wasm` cluster mTLS private networking end-to-end:
/// verifies that sandboxes booted on two separate clustered wasm nodes resolve
/// `<sandbox-id>.<tag>.ih2.internal` and compose service aliases over
/// `PrivateNetworks::LocalAndClusterDeferred` + mTLS + cluster token, while
/// non-members and revoked members are refused.
#[cfg(all(test, target_os = "linux"))]
mod wasm_cluster_private_network_tests {
    use super::*;
    use ih2_cluster::model::SandboxRecord;
    use ih2_cluster::node::{NodeAgent, NodeConfig};
    use ih2_cluster::ownership::OwnerId;
    use ih2_cluster::private_networks::{MembershipChange, NetworkMembershipState, NetworkTag};
    use ih2_cluster::private_router::{COMPOSE_PROJECT, COMPOSE_SERVICE};
    use ih2_cluster::store::{ClusterStore, MemoryStore};
    use std::path::{Path, PathBuf};

    fn wasm_files() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let get = |var: &str| {
            let v = std::env::var(var).ok()?;
            let p = PathBuf::from(v);
            p.is_file().then_some(p)
        };
        let iu = get("IH2_IU")?;
        let kernel = get("IH2_WASM_KERNEL")?;
        let agent = get("IH2_WASM_AGENTD")?;
        Some((iu, kernel, agent))
    }

    fn generate_mtls_pems(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
        let openssl = Path::new("/usr/bin/openssl");
        if !openssl.is_file() {
            return None;
        }
        let ca_key = dir.join("ca.key");
        let ca_pem = dir.join("ca.pem");
        let node_key = dir.join("node.key");
        let node_csr = dir.join("node.csr");
        let node_pem = dir.join("node.pem");
        let node_ext = dir.join("node.ext");
        std::fs::write(
            &node_ext,
            "basicConstraints=CA:FALSE\n\
             keyUsage=critical,digitalSignature\n\
             extendedKeyUsage=serverAuth,clientAuth\n\
             subjectAltName=DNS:ih2-node,IP:127.0.0.1\n",
        )
        .expect("write node.ext");

        let run = |args: &[&str]| {
            let out = std::process::Command::new(openssl)
                .args(args)
                .output()
                .expect("run openssl");
            assert!(
                out.status.success(),
                "openssl {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca_pem.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=ih2-wasm-test-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ]);
        run(&[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-keyout",
            node_key.to_str().unwrap(),
            "-out",
            node_csr.to_str().unwrap(),
            "-subj",
            "/CN=ih2-node",
        ]);
        run(&[
            "x509",
            "-req",
            "-in",
            node_csr.to_str().unwrap(),
            "-CA",
            ca_pem.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-out",
            node_pem.to_str().unwrap(),
            "-days",
            "1",
            "-extfile",
            node_ext.to_str().unwrap(),
        ]);
        Some((ca_pem, node_pem, node_key))
    }

    async fn build_wasm_node(
        node_id: &str,
        dir: &Path,
        iu: &Path,
        kernel: &Path,
        agent: &Path,
        store: Arc<dyn ClusterStore>,
        pems: &(PathBuf, PathBuf, PathBuf),
        token: &str,
    ) -> (Arc<AppState>, tokio::sync::oneshot::Sender<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mTLS api");
        let api_addr = listener.local_addr().expect("api_addr");
        let api_url = format!("https://127.0.0.1:{}", api_addr.port());
        let proxy_addr: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();

        let proc_dir = dir.join(format!("{node_id}-wasm"));
        let suspend_dir = dir.join(format!("{node_id}-suspended"));
        std::fs::create_dir_all(&suspend_dir).expect("suspend_dir");
        let proc_cfg = process_backend::init_wasm(
            agent.to_path_buf(),
            iu.to_path_buf(),
            proc_dir.clone(),
            true,
        )
        .expect("init_wasm");

        let mut initrds = BTreeMap::new();
        initrds.insert("base".to_string(), kernel.to_string_lossy().into_owned());

        let node_agent = NodeAgent::new(
            Arc::clone(&store),
            NodeConfig {
                id: node_id.to_string(),
                api: api_url.clone(),
                proxy: proxy_addr,
                capacity: 8,
                ttl: Duration::from_secs(60),
                jwk: None,
                templates: vec!["base".to_string()],
                wasm: true,
            },
        );
        node_agent.join().await.expect("node join");

        let opts = Options {
            backend: Backend::Wasm,
            shares: std::collections::BTreeMap::new(),
            share_gpus: false,
            rootfs: None,
            process_dir: Some(proc_dir),
            process_binds: Vec::new(),
            process_disk_bytes: None,
            process_disk_fuse: true,
            process_scope: true,
            process_ids: true,
            wasm_iu: Some(iu.to_path_buf()),
            wasm_kernel: Some(kernel.to_string_lossy().into_owned()),
            require_wasm_confinement: true,
            port: api_addr.port(),
            proxy_port: 1,
            bind: None,
            allow_unauthenticated: false,
            proxy_open: false,
            bind_ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            tls_cert: None,
            tls_key: None,
            kernel: String::new(),
            initrd: String::new(),
            memory_mb: 256,
            cpu_cores: 1,
            ready_timeout: Duration::from_secs(30),
            cold_start_concurrency: None,
            guest_transport: GuestTransport::default(),
            network: true,
            egress_secrets_file: None,
            egress_upstream_ca: None,
            egress_default: Verdict::Deny,
            allow_private_egress_proxy: false,
            shields: shields::ShieldOptions::default(),
            verify_upload_hash: false,
            tenant_reserved: Vec::new(),
            capacity: 8,
            cluster_store: Some("memory:".to_string()),
            cluster_namespace: "wasm-test".to_string(),
            node_id: Some(node_id.to_string()),
            advertise_api: Some(api_url),
            advertise_proxy: Some(proxy_addr.to_string()),
            cluster_token: Some(token.to_string()),
            node_ttl: Duration::from_secs(60),
            registration_reconcile_interval: None,
            no_template: true,
            require_template: false,
            prefault: false,
            no_net_offload: false,
            fips: false,
            templates: Vec::new(),
            guest_kit: None,
            volume_dir: None,
            disk_dir: None,
            machine_dir: None,
            machine_ports: (20000, 29999),
            machine_port_address: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            firmware: None,
            guest_agent: None,
            image_dir: None,
            lit: None,
            lit_remotes: Vec::new(),
            git_remotes: Vec::new(),
            git_credentials: Vec::new(),
            git_in_sandbox: false,
            team_git_credentials: Vec::new(),
            otlp_flags: ih2_cluster::otlp::Flags::default(),
            otlp: None,
            allow_private_webhooks: false,
            allow_private_registries: false,
            registry_allow: Vec::new(),
            allow_unconfined_e2fs_tools: false,
            snapshot_store: None,
            mtls_ca: Some(pems.0.to_string_lossy().into_owned()),
            mtls_cert: Some(pems.1.to_string_lossy().into_owned()),
            mtls_key: Some(pems.2.to_string_lossy().into_owned()),
            identity_issuer: None,
            trust_domain: "hv2.local".to_string(),
            identity_key: None,
            evict_idle_after: None,
            warm_pool: 0,
            sized_templates: sized::DEFAULT_LIMIT,
            sized_template_disk_gb: sized::DEFAULT_DISK_GB,
            template_sizes: Vec::new(),
            disk_slot: false,
            idle_pause_after: None,
            auto_checkpoint_every: None,
            idle_standby_after: None,
        };

        let events = ih2_cluster::events::Dispatcher::new(Arc::clone(&store), false);
        let state = Arc::new(AppState {
            shields: shields::NodeShields::open(&opts.shields).expect("shields"),
            events,
            checkpoints: parking_lot::Mutex::new(HashMap::new()),
            authority: None,
            secret_scopes: None,
            host_git: HostGit {
                node: None,
                teams: BTreeMap::new(),
            },
            upstream_roots: Vec::new(),
            resolver: None,
            opts,
            process: Some(proc_cfg),
            sandboxes: Mutex::new(HashMap::new()),
            next_cid: Mutex::new(0),
            local_networks: Arc::new(local_network::Registry::default()),
            routes: Arc::new(PortMap::new()),
            slots: Arc::new(tokio::sync::Semaphore::new(8)),
            core_slots: None,
            cold_boot_slots: None,
            templates: parking_lot::RwLock::new(BTreeMap::new()),
            initrds: parking_lot::RwLock::new(initrds),
            built_process_templates: parking_lot::RwLock::new(BTreeMap::new()),
            wasm_initrds: parking_lot::RwLock::new(BTreeMap::new()),
            builds: Mutex::new(BTreeMap::new()),
            sizes: parking_lot::RwLock::new(BTreeMap::new()),
            sized: sized::SizedTemplates::default(),
            telemetry: parking_lot::Mutex::new(HashMap::new()),
            pool: pool::Pool::default(),
            forwards: forwards::Forwards::default(),
            snapshots: parking_lot::RwLock::new(BTreeMap::new()),
            step_builds: parking_lot::Mutex::new(HashMap::new()),
            uploads: builds::UploadGrants::default(),
            http: ih2_tls::http_client_new(),
            metrics: NodeMetrics::default(),
            node: Some(node_agent),
            paused: Mutex::new(HashMap::new()),
            suspend_dir,
            store: None,
            identity: None,
            node_id: node_id.to_string(),
            transitions: Mutex::new(HashMap::new()),
        });

        let mtls = ih2_cluster::mtls::Mtls::load(
            &pems.0,
            &pems.1,
            &pems.2,
            ih2_cluster::mtls::DEFAULT_NODE_NAME,
        )
        .expect("load mTLS")
        .server_config()
        .expect("mTLS server config");
        let app = Router::new()
            .route(
                "/sandboxes/{sandboxID}/private-ports/{port}/tcp",
                get(forwards::private_tcp_tunnel),
            )
            .route(
                "/sandboxes/{sandboxID}/private-ports/{port}/udp",
                get(forwards::private_udp_tunnel),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                Arc::clone(&state),
                require_cluster_token,
            ))
            .with_state(Arc::clone(&state));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = ih2_api::tls::serve_tls(
                listener,
                app,
                tokio_rustls::TlsAcceptor::from(Arc::new(mtls)),
                async {
                    let _ = shutdown_rx.await;
                },
            )
            .await;
        });

        (state, shutdown_tx)
    }

    async fn start_clustered_wasm_sandbox(
        state: &Arc<AppState>,
        sandbox_id: &str,
        owner: &OwnerId,
        metadata: BTreeMap<String, String>,
    ) -> SandboxRecord {
        let slot = reserve(state, None, 1).await.expect("reserve slot");
        let policy = policy_from(Some(false), None, Verdict::Deny, &[]).expect("policy");
        let spec = NetworkSpec {
            policy,
            proxy: None,
            tokens: BTreeMap::new(),
        };
        let token = format!("tok-{sandbox_id}");
        let running = bring_up(
            state,
            sandbox_id,
            "base",
            None,
            Some(spec),
            &[],
            None,
            None,
            &BTreeMap::new(),
            &[],
            &token,
            None,
        )
        .await
        .expect("bring_up wasm sandbox");
        let started_at_ms = now_ms();
        let descriptor = SandboxResponse {
            template_id: "base".to_string(),
            sandbox_id: sandbox_id.to_string(),
            client_id: sandbox_id.to_string(),
            envd_version: ENVD_VERSION.to_string(),
            process_port: running.process_addr.port(),
            envd_host: format!("{ENVD_PORT}-{sandbox_id}"),
            proxy_port: state.opts.proxy_port,
            envd_access_token: token,
        };
        let record = SandboxRecord {
            owner_id: Some(owner.clone()),
            team_id: None,
            sandbox_id: sandbox_id.to_string(),
            node_id: state.node_id.clone(),
            template_id: "base".to_string(),
            started_at_ms,
            end_at_ms: started_at_ms + 300_000,
            cpu_count: 1,
            memory_mb: 256,
            metadata,
            envd_version: ENVD_VERSION.to_string(),
            descriptor: serde_json::to_value(&descriptor).unwrap_or_default(),
            paused: false,
            portable: false,
            volume_mounts: Vec::new(),
            wasm: true,
        };
        register(
            state,
            slot,
            running,
            descriptor,
            record.clone(),
            Lifecycle {
                lifetime_secs: 300,
                ..Lifecycle::default()
            },
            None,
            RegistrationContext::default(),
        )
        .await
        .expect("register wasm sandbox");
        record
    }

    async fn exec_in(state: &Arc<AppState>, sandbox_id: &str, cmd: &str) -> String {
        let vm = Arc::clone(&state.sandboxes.lock().get(sandbox_id).expect("live").vm);
        let out = vm
            .exec_in_guest(
                "/bin/sh",
                &["-c".to_string(), cmd.to_string()],
                Duration::from_secs(30),
            )
            .await
            .expect("exec_in_guest");
        out.stdout.trim().to_string()
    }

    #[tokio::test]
    async fn wasm_sandboxes_communicate_across_nodes_over_mtls_cluster_private_network() {
        let Some((iu, kernel, agent)) = wasm_files() else {
            eprintln!(
                "skipping wasm cluster mTLS test: IH2_IU/IH2_WASM_KERNEL/IH2_WASM_AGENTD unset"
            );
            return;
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let Some(pems) = generate_mtls_pems(tmp.path()) else {
            eprintln!("skipping wasm cluster mTLS test: /usr/bin/openssl unavailable");
            return;
        };

        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        let token = "wasm-cluster-mtls-token";
        let (node_a, stop_a) = build_wasm_node(
            "node-a",
            tmp.path(),
            &iu,
            &kernel,
            &agent,
            Arc::clone(&store),
            &pems,
            token,
        )
        .await;
        let (node_b, stop_b) = build_wasm_node(
            "node-b",
            tmp.path(),
            &iu,
            &kernel,
            &agent,
            Arc::clone(&store),
            &pems,
            token,
        )
        .await;

        let owner = OwnerId::parse("owner-alpha").expect("owner");
        let mut dst_meta = BTreeMap::new();
        dst_meta.insert(COMPOSE_PROJECT.to_string(), "team".to_string());
        dst_meta.insert(COMPOSE_SERVICE.to_string(), "api".to_string());

        let src_rec =
            start_clustered_wasm_sandbox(&node_a, "sbx-src", &owner, BTreeMap::new()).await;
        let _outsider_rec =
            start_clustered_wasm_sandbox(&node_a, "sbx-outsider", &owner, BTreeMap::new()).await;
        let dst_rec = start_clustered_wasm_sandbox(&node_b, "sbx-dst", &owner, dst_meta).await;

        // Join `sbx-src` (node-a) and `sbx-dst` (node-b) to cluster network `team`.
        let tag = NetworkTag::parse("team").expect("tag");
        let src_mem = NetworkMembershipState::new(&src_rec, Some(vec![tag.clone()])).expect("sm");
        let dst_mem = NetworkMembershipState::new(&dst_rec, Some(vec![tag])).expect("dm");
        assert_eq!(
            store
                .compare_private_membership(None, &src_mem)
                .await
                .unwrap(),
            MembershipChange::Applied
        );
        assert_eq!(
            store
                .compare_private_membership(None, &dst_mem)
                .await
                .unwrap(),
            MembershipChange::Applied
        );

        // Start a TCP responder inside `sbx-dst` on `node-b`.
        assert_eq!(
            exec_in(
                &node_b,
                "sbx-dst",
                "setsid sh -c 'while :; do echo hello-over-wasm-mtls | nc -l -p 9000; done' \
                 </dev/null >/dev/null 2>&1 & echo serving"
            )
            .await,
            "serving"
        );

        let ask = |host: &str| {
            format!(
                "i=0; while [ $i -lt 20 ]; do i=$((i+1)); \
                 out=$(nc -w 3 {host} 9000 </dev/null 2>/dev/null); \
                 [ -n \"$out\" ] && {{ echo \"$out\"; exit 0; }}; sleep 0.3; done; echo none"
            )
        };
        let ask_once = |host: &str| {
            format!("out=$(nc -w 3 {host} 9000 </dev/null 2>/dev/null); echo \"${{out:-none}}\"")
        };

        // 1. Cross-node reachability by sandbox ID over mTLS cluster private network.
        assert_eq!(
            exec_in(&node_a, "sbx-src", &ask("sbx-dst.team.ih2.internal")).await,
            "hello-over-wasm-mtls",
            "sbx-src on node-a must reach sbx-dst on node-b over mTLS"
        );
        // 2. Cross-node reachability by compose service alias.
        assert_eq!(
            exec_in(&node_a, "sbx-src", &ask("api.team.ih2.internal")).await,
            "hello-over-wasm-mtls",
            "sbx-src on node-a must reach compose alias api.team.ih2.internal on node-b"
        );
        // 3. Same-owner outsider NOT in `team` is refused.
        assert_eq!(
            exec_in(
                &node_a,
                "sbx-outsider",
                &ask_once("sbx-dst.team.ih2.internal")
            )
            .await,
            "none",
            "outsider sandbox must not reach cluster private network member"
        );
        // 4. Revoking `sbx-src`'s membership immediately refuses new connections.
        let revoked = NetworkMembershipState::new(&src_rec, None).expect("revoked");
        assert_eq!(
            store
                .compare_private_membership(Some(src_mem.revision()), &revoked)
                .await
                .unwrap(),
            MembershipChange::Applied
        );
        assert_eq!(
            exec_in(&node_a, "sbx-src", &ask_once("sbx-dst.team.ih2.internal")).await,
            "none",
            "revoked member must no longer reach sbx-dst over mTLS"
        );

        end_sandbox(&node_a, "sbx-src", "sandbox-deleted").await;
        end_sandbox(&node_a, "sbx-outsider", "sandbox-deleted").await;
        end_sandbox(&node_b, "sbx-dst", "sandbox-deleted").await;
        let _ = stop_a.send(());
        let _ = stop_b.send(());
    }
}

/// Reload the operator-held egress secret policy from `path` and re-attach
/// updated scopes to every running sandbox's gateway. Returns `false` when the
/// policy file is invalid, leaving all active scopes untouched.
#[cfg(target_os = "linux")]
fn reload_secret_policy(
    state: &AppState,
    scopes: &ih2_net::secret_substitution::ScopedStores,
    path: &std::path::Path,
) -> bool {
    if scopes.rotate_file(path).is_err() {
        tracing::warn!("secret policy reload refused; active scopes retained");
        return false;
    }
    for (id, sandbox) in state.sandboxes.lock().iter() {
        if let Some(network) = &sandbox.network {
            if network.gateway.set_secret_store(scopes.get(id)).is_err() {
                tracing::warn!("secret policy gateway attachment failed");
            }
        }
    }
    tracing::info!("secret policy reload completed");
    true
}

/// End-to-end HTTPS egress secret substitution on `--backend wasm` under strict
/// Landlock + seccomp confinement: proves gateway MITM certificate installation,
/// verified upstream TLS against `--egress-upstream-ca`, exact-host placeholder
/// substitution in headers and query parameters, non-matching host isolation,
/// DNS-resolution binding refusal, upstream cert SAN mismatch refusal, malformed
/// policy retention, live rotation, pause + rotate-while-paused + resume, fork
/// exclusion, and live revocation.
#[cfg(all(test, target_os = "linux"))]
mod wasm_egress_secrets_tests {
    use super::*;
    use ih2_cluster::store::{ClusterStore, MemoryStore};
    use serde_json::{json, Value};
    use std::net::{IpAddr, Ipv4Addr};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

    fn wasm_files() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let iu = PathBuf::from(std::env::var_os("IH2_IU")?);
        let kernel = PathBuf::from(std::env::var_os("IH2_WASM_KERNEL")?);
        let agent = PathBuf::from(std::env::var_os("IH2_WASM_AGENTD")?);
        (iu.is_file() && kernel.is_file() && agent.is_file()).then_some((iu, kernel, agent))
    }

    fn host_non_loopback_ipv4() -> Option<Ipv4Addr> {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect("192.0.2.1:80").is_ok() {
                if let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr() {
                    if !v4.ip().is_loopback() && !v4.ip().is_unspecified() {
                        return Some(*v4.ip());
                    }
                }
            }
        }
        ih2_net::network_policy::host_interface_addresses()
            .into_iter()
            .find_map(|ip| match ip {
                IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
                _ => None,
            })
    }

    struct FixedResolver {
        entries: HashMap<String, Vec<IpAddr>>,
    }

    #[async_trait::async_trait]
    impl ih2_net::gateway::Resolver for FixedResolver {
        async fn resolve(&self, name: &str) -> std::io::Result<Vec<IpAddr>> {
            let key = name.trim_end_matches('.').to_ascii_lowercase();
            self.entries
                .get(&key)
                .cloned()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "unknown host"))
        }
    }

    fn generate_upstream_tls(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
        if !Path::new("/usr/bin/openssl").is_file() {
            return None;
        }
        let tls_dir = dir.join("tls");
        std::fs::create_dir_all(&tls_dir).expect("mkdir tls");
        std::fs::set_permissions(&tls_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod tls_dir");
        let ca_key = tls_dir.join("ca.key");
        let ca_pem = tls_dir.join("ca.pem");
        let srv_key = tls_dir.join("srv.key");
        let srv_csr = tls_dir.join("srv.csr");
        let srv_pem = tls_dir.join("srv.pem");
        let srv_ext = tls_dir.join("srv.ext");
        std::fs::write(
            &srv_ext,
            "subjectAltName=DNS:api.secret.example.test,DNS:other.secret.example.test\n\
             extendedKeyUsage=serverAuth\n\
             basicConstraints=critical,CA:FALSE\n",
        )
        .expect("write srv.ext");
        let run = |args: &[&str]| {
            let out = std::process::Command::new("/usr/bin/openssl")
                .args(args)
                .output()
                .expect("spawn openssl");
            assert!(
                out.status.success(),
                "openssl {args:?} failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca_pem.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=ih2-wasm-egress-test-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ]);
        run(&[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-keyout",
            srv_key.to_str().unwrap(),
            "-out",
            srv_csr.to_str().unwrap(),
            "-subj",
            "/CN=api.secret.example.test",
        ]);
        run(&[
            "x509",
            "-req",
            "-in",
            srv_csr.to_str().unwrap(),
            "-CA",
            ca_pem.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-out",
            srv_pem.to_str().unwrap(),
            "-days",
            "1",
            "-extfile",
            srv_ext.to_str().unwrap(),
        ]);
        std::fs::set_permissions(&ca_pem, std::fs::Permissions::from_mode(0o600))
            .expect("chmod ca");
        Some((ca_pem, srv_pem, srv_key))
    }

    #[tokio::test]
    async fn wasm_egress_secret_substitution_rotation_refusal_and_pause_resume() {
        let Some((iu, kernel, agent)) = wasm_files() else {
            eprintln!(
                "skipping wasm egress secrets E2E: IH2_IU/IH2_WASM_KERNEL/IH2_WASM_AGENTD unset"
            );
            return;
        };
        let Some(host_ip) = host_non_loopback_ipv4() else {
            eprintln!("skipping wasm egress secrets E2E: no non-loopback IPv4 interface");
            return;
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod tmp");
        let Some((ca_pem, srv_pem, srv_key)) = generate_upstream_tls(tmp.path()) else {
            eprintln!("skipping wasm egress secrets E2E: /usr/bin/openssl unavailable");
            return;
        };

        // Start in-process HTTPS upstream recording every request line + headers.
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&srv_pem)
            .expect("read server cert")
            .collect::<Result<_, _>>()
            .expect("parse server cert");
        let key = PrivateKeyDer::from_pem_file(&srv_key).expect("read server key");
        let server_cfg =
            tokio_rustls::rustls::ServerConfig::builder_with_provider(ih2_tls::provider())
                .with_protocol_versions(ih2_tls::PROTOCOL_VERSIONS)
                .expect("tls versions")
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .expect("tls server cfg");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
        let tls_listener = tokio::net::TcpListener::bind((host_ip, 0))
            .await
            .expect("bind https upstream");
        let https_port = tls_listener.local_addr().unwrap().port();
        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);
        let https_server = tokio::spawn(async move {
            while let Ok((tcp, _)) = tls_listener.accept().await {
                let acceptor = acceptor.clone();
                let recorded = Arc::clone(&recorded_srv);
                tokio::spawn(async move {
                    // Split coalesced TLS 1.2 handshake records so BusyBox 1.37
                    // `wget`/`ssl_client` in unkernel.wasm can handshake directly
                    // when the gateway passes unscoped TLS through unintercepted.
                    struct SplitTls12 {
                        inner: tokio::net::TcpStream,
                        plaintext_handshake: bool,
                        pending: Vec<u8>,
                        off: usize,
                    }
                    impl SplitTls12 {
                        fn poll_drain(
                            &mut self,
                            cx: &mut std::task::Context<'_>,
                        ) -> std::task::Poll<std::io::Result<()>> {
                            use tokio::io::AsyncWrite;
                            while self.off < self.pending.len() {
                                let n = std::task::ready!(std::pin::Pin::new(&mut self.inner)
                                    .poll_write(cx, &self.pending[self.off..]))?;
                                if n == 0 {
                                    return std::task::Poll::Ready(Err(std::io::Error::new(
                                        std::io::ErrorKind::WriteZero,
                                        "write zero",
                                    )));
                                }
                                self.off += n;
                            }
                            self.pending.clear();
                            self.off = 0;
                            std::task::Poll::Ready(Ok(()))
                        }
                    }
                    impl tokio::io::AsyncRead for SplitTls12 {
                        fn poll_read(
                            mut self: std::pin::Pin<&mut Self>,
                            cx: &mut std::task::Context<'_>,
                            buf: &mut tokio::io::ReadBuf<'_>,
                        ) -> std::task::Poll<std::io::Result<()>> {
                            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
                        }
                    }
                    impl tokio::io::AsyncWrite for SplitTls12 {
                        fn poll_write(
                            mut self: std::pin::Pin<&mut Self>,
                            cx: &mut std::task::Context<'_>,
                            buf: &[u8],
                        ) -> std::task::Poll<std::io::Result<usize>> {
                            if self.off < self.pending.len() {
                                std::task::ready!(self.poll_drain(cx))?;
                            }
                            if self.plaintext_handshake && buf.len() >= 5 && buf[0] == 0x16 {
                                let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
                                if buf[1] == 0x03 && buf[2] == 0x03 && 5 + rec_len == buf.len() {
                                    let body = &buf[5..];
                                    let mut parts = Vec::new();
                                    let mut pos = 0;
                                    while pos + 4 <= body.len() {
                                        let mlen = ((body[pos + 1] as usize) << 16)
                                            | ((body[pos + 2] as usize) << 8)
                                            | (body[pos + 3] as usize);
                                        if pos + 4 + mlen > body.len() {
                                            break;
                                        }
                                        parts.push(&body[pos..pos + 4 + mlen]);
                                        pos += 4 + mlen;
                                    }
                                    if pos == body.len() && parts.len() >= 2 {
                                        self.pending.clear();
                                        self.off = 0;
                                        for part in parts {
                                            self.pending.extend_from_slice(&[0x16, 0x03, 0x03]);
                                            self.pending.extend_from_slice(
                                                &(part.len() as u16).to_be_bytes(),
                                            );
                                            self.pending.extend_from_slice(part);
                                        }
                                        if let std::task::Poll::Ready(Err(e)) = self.poll_drain(cx)
                                        {
                                            return std::task::Poll::Ready(Err(e));
                                        }
                                        return std::task::Poll::Ready(Ok(buf.len()));
                                    }
                                }
                            } else if !buf.is_empty() && buf[0] != 0x16 {
                                self.plaintext_handshake = false;
                            }
                            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
                        }
                        fn poll_flush(
                            mut self: std::pin::Pin<&mut Self>,
                            cx: &mut std::task::Context<'_>,
                        ) -> std::task::Poll<std::io::Result<()>> {
                            std::task::ready!(self.poll_drain(cx))?;
                            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
                        }
                        fn poll_shutdown(
                            mut self: std::pin::Pin<&mut Self>,
                            cx: &mut std::task::Context<'_>,
                        ) -> std::task::Poll<std::io::Result<()>> {
                            std::task::ready!(self.poll_drain(cx))?;
                            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
                        }
                    }
                    let Ok(mut tls) = acceptor
                        .accept(SplitTls12 {
                            inner: tcp,
                            plaintext_handshake: true,
                            pending: Vec::new(),
                            off: 0,
                        })
                        .await
                    else {
                        return;
                    };
                    let mut req_buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while let Ok(n) = tls.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                        if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.len() >= 16384 {
                            break;
                        }
                    }
                    recorded
                        .lock()
                        .push(String::from_utf8_lossy(&req_buf).into_owned());
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                        )
                        .await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        let policy_dir = tmp.path().join("secrets");
        std::fs::create_dir_all(&policy_dir).expect("mkdir secrets");
        std::fs::set_permissions(&policy_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod secrets");
        let policy_path = policy_dir.join("policy.json");
        std::fs::write(&policy_path, r#"{"version":1,"sandboxes":[]}"#).expect("write policy");
        std::fs::set_permissions(&policy_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod policy");

        let upstream_roots = ih2_net::gateway::mitm::upstream_roots_from_private_file(&ca_pem)
            .expect("upstream_roots_from_private_file");
        let scopes = Arc::new(
            ih2_net::secret_substitution::ScopedStores::from_file(&policy_path).expect("from_file"),
        );
        let authority = Arc::new(Authority::generate().expect("authority"));

        let proc_dir = tmp.path().join("wasm");
        let suspend_dir = tmp.path().join("suspended");
        std::fs::create_dir_all(&suspend_dir).expect("suspend_dir");
        let proc_cfg = process_backend::init_wasm(agent, iu.clone(), proc_dir.clone(), true)
            .expect("init_wasm");
        let mut initrds = BTreeMap::new();
        initrds.insert("base".to_string(), kernel.to_string_lossy().into_owned());

        let cidr_str = format!("{host_ip}/32");
        let cidr = ih2_net::network_policy::Cidr::parse(&cidr_str).expect("cidr");
        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let api_port = api_listener.local_addr().unwrap().port();
        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        let opts = Options {
            backend: Backend::Wasm,
            shares: std::collections::BTreeMap::new(),
            share_gpus: false,
            rootfs: None,
            process_dir: Some(proc_dir),
            process_binds: Vec::new(),
            process_disk_bytes: None,
            process_disk_fuse: true,
            process_scope: true,
            process_ids: true,
            wasm_iu: Some(iu),
            wasm_kernel: Some(kernel.to_string_lossy().into_owned()),
            require_wasm_confinement: true,
            port: api_port,
            proxy_port: 1,
            bind: None,
            allow_unauthenticated: true,
            proxy_open: false,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            tls_cert: None,
            tls_key: None,
            kernel: String::new(),
            initrd: String::new(),
            memory_mb: 256,
            cpu_cores: 1,
            ready_timeout: Duration::from_secs(30),
            cold_start_concurrency: None,
            guest_transport: GuestTransport::default(),
            network: true,
            egress_secrets_file: Some(policy_path.to_string_lossy().into_owned()),
            egress_upstream_ca: Some(ca_pem.to_string_lossy().into_owned()),
            egress_default: Verdict::Deny,
            allow_private_egress_proxy: false,
            shields: shields::ShieldOptions::default(),
            verify_upload_hash: false,
            tenant_reserved: vec![cidr],
            capacity: 8,
            cluster_store: None,
            cluster_namespace: "wasm-secrets-test".to_string(),
            node_id: None,
            advertise_api: None,
            advertise_proxy: None,
            cluster_token: None,
            node_ttl: Duration::from_secs(60),
            registration_reconcile_interval: None,
            no_template: true,
            require_template: false,
            prefault: false,
            no_net_offload: false,
            fips: false,
            templates: Vec::new(),
            guest_kit: None,
            volume_dir: None,
            disk_dir: None,
            machine_dir: None,
            machine_ports: (20000, 29999),
            machine_port_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            firmware: None,
            guest_agent: None,
            image_dir: None,
            lit: None,
            lit_remotes: Vec::new(),
            git_remotes: Vec::new(),
            git_credentials: Vec::new(),
            git_in_sandbox: false,
            team_git_credentials: Vec::new(),
            otlp_flags: ih2_cluster::otlp::Flags::default(),
            otlp: None,
            allow_private_webhooks: false,
            allow_private_registries: false,
            registry_allow: Vec::new(),
            allow_unconfined_e2fs_tools: false,
            snapshot_store: None,
            mtls_ca: None,
            mtls_cert: None,
            mtls_key: None,
            identity_issuer: None,
            trust_domain: "hv2.local".to_string(),
            identity_key: None,
            evict_idle_after: None,
            warm_pool: 0,
            sized_templates: sized::DEFAULT_LIMIT,
            sized_template_disk_gb: sized::DEFAULT_DISK_GB,
            template_sizes: Vec::new(),
            disk_slot: false,
            idle_pause_after: None,
            auto_checkpoint_every: None,
            idle_standby_after: None,
        };

        let resolver: Arc<dyn ih2_net::gateway::Resolver> = Arc::new(FixedResolver {
            entries: HashMap::from([
                (
                    "api.secret.example.test".to_string(),
                    vec![IpAddr::V4(host_ip)],
                ),
                (
                    "other.secret.example.test".to_string(),
                    vec![IpAddr::V4(host_ip)],
                ),
                (
                    "wrong-cert.secret.example.test".to_string(),
                    vec![IpAddr::V4(host_ip)],
                ),
            ]),
        });
        let events = ih2_cluster::events::Dispatcher::new(Arc::clone(&store), false);
        let state = Arc::new(AppState {
            shields: shields::NodeShields::open(&opts.shields).expect("shields"),
            events,
            checkpoints: parking_lot::Mutex::new(HashMap::new()),
            authority: Some(authority),
            secret_scopes: Some(Arc::clone(&scopes)),
            host_git: HostGit {
                node: None,
                teams: BTreeMap::new(),
            },
            upstream_roots,
            resolver: Some(resolver),
            opts,
            process: Some(proc_cfg),
            sandboxes: Mutex::new(HashMap::new()),
            next_cid: Mutex::new(0),
            local_networks: Arc::new(local_network::Registry::default()),
            routes: Arc::new(PortMap::new()),
            slots: Arc::new(tokio::sync::Semaphore::new(8)),
            core_slots: None,
            cold_boot_slots: None,
            templates: parking_lot::RwLock::new(BTreeMap::new()),
            initrds: parking_lot::RwLock::new(initrds),
            built_process_templates: parking_lot::RwLock::new(BTreeMap::new()),
            wasm_initrds: parking_lot::RwLock::new(BTreeMap::new()),
            builds: Mutex::new(BTreeMap::new()),
            sizes: parking_lot::RwLock::new(BTreeMap::new()),
            sized: sized::SizedTemplates::default(),
            telemetry: parking_lot::Mutex::new(HashMap::new()),
            pool: pool::Pool::default(),
            forwards: forwards::Forwards::default(),
            snapshots: parking_lot::RwLock::new(BTreeMap::new()),
            step_builds: parking_lot::Mutex::new(HashMap::new()),
            uploads: builds::UploadGrants::default(),
            http: ih2_tls::http_client_new(),
            metrics: NodeMetrics::default(),
            node: None,
            paused: Mutex::new(HashMap::new()),
            suspend_dir,
            store: None,
            identity: None,
            node_id: "wasm-secrets-node".to_string(),
            transitions: Mutex::new(HashMap::new()),
        });

        let app = Router::new()
            .route("/sandboxes", post(create_v1))
            .route(
                "/sandboxes/{sandboxID}",
                axum::routing::delete(destroy_sandbox),
            )
            .route("/sandboxes/{sandboxID}/exec", post(exec))
            .route("/sandboxes/{sandboxID}/pause", post(pause_route))
            .route("/sandboxes/{sandboxID}/resume", post(resume_route))
            .route("/sandboxes/{sandboxID}/fork", post(fork_route))
            .route(
                "/sandboxes/{sandboxID}/network/decisions",
                get(network_decisions),
            )
            .with_state(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(api_listener, app)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await;
        });

        let base = format!("http://127.0.0.1:{api_port}");
        let client = ih2_tls::http_client_new();

        let created: Value = client
            .post(format!("{base}/sandboxes"))
            .json(&json!({
                "templateID": "base",
                "timeout": 180,
                "network": { "allowOut": [cidr_str] },
            }))
            .send()
            .await
            .expect("create")
            .json()
            .await
            .expect("create json");
        let id = created["sandboxID"]
            .as_str()
            .expect("sandboxID")
            .to_string();

        let exec_raw = |sbx: &str, cmd: &str| {
            let req = client
                .post(format!("{base}/sandboxes/{sbx}/exec"))
                .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
            async move {
                let resp = req.send().await.expect("exec");
                assert_eq!(resp.status().as_u16(), 200);
                resp.json::<Value>().await.expect("exec json")
            }
        };

        // Verify the gateway interception CA was installed in the wasm guest,
        // and seed `/etc/hosts` so the guest connects to `host_ip` for each
        // hostname while the gateway verifies resolution against `FixedResolver`.
        let setup = exec_raw(
            &id,
            &format!(
                "grep -c 'BEGIN CERTIFICATE' /etc/ssl/certs/ca-certificates.crt && \
                 echo '{host_ip} api.secret.example.test other.secret.example.test wrong-cert.secret.example.test unmapped.secret.example.test' >> /etc/hosts"
            ),
        )
        .await;
        assert_eq!(setup["exit_code"].as_i64(), Some(0), "setup: {setup}");
        let ca_count: usize = setup["stdout"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .parse()
            .expect("ca cert count");
        assert!(ca_count >= 1, "gateway CA must be installed in guest");

        let placeholder = format!("hms_{}", "a".repeat(64));
        let send_https = |sbx: &str, host: &str| {
            let cmd = format!(
                "wget --no-check-certificate -T 10 -O- \
                 --header='X-Fixture: {placeholder}' \
                 'https://{host}:{https_port}/fixture?key={placeholder}'"
            );
            let req = client
                .post(format!("{base}/sandboxes/{sbx}/exec"))
                .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
            let recorded = Arc::clone(&recorded);
            async move {
                let before = recorded.lock().len();
                let resp = req.send().await.expect("exec");
                let v: Value = resp.json().await.expect("exec json");
                assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd}` failed: {v}");
                assert_eq!(v["stdout"].as_str().unwrap_or_default().trim(), "OK");
                let all = recorded.lock();
                assert_eq!(all.len(), before + 1, "expected 1 upstream request");
                all.last().unwrap().clone()
            }
        };

        let write_and_reload = |content: &str, expect_ok: bool| {
            std::fs::write(&policy_path, content).expect("write policy");
            assert_eq!(
                reload_secret_policy(&state, &scopes, &policy_path),
                expect_ok,
                "reload_secret_policy outcome mismatch"
            );
        };

        // 1. Unscoped guest: upstream receives raw placeholder.
        let req0 = send_https(&id, "api.secret.example.test").await;
        assert!(req0.contains(&format!("key={placeholder}")), "{req0}");
        assert!(
            req0.to_ascii_lowercase()
                .contains(&format!("x-fixture: {placeholder}")),
            "{req0}"
        );

        // 2. Bind `api.secret.example.test` -> `wasm-secret-v1`: substituted in header + query.
        let policy_v1 = serde_json::to_string(&json!({
            "version": 1,
            "sandboxes": [{
                "sandbox_id": &id,
                "bindings": [{
                    "placeholder": &placeholder,
                    "value": "wasm-secret-v1",
                    "hosts": [
                        "api.secret.example.test",
                        "unmapped.secret.example.test",
                        "wrong-cert.secret.example.test",
                    ],
                }],
            }],
        }))
        .unwrap();
        write_and_reload(&policy_v1, true);
        let req1 = send_https(&id, "api.secret.example.test").await;
        assert!(req1.contains("key=wasm-secret-v1"), "{req1}");
        assert!(
            req1.to_ascii_lowercase()
                .contains("x-fixture: wasm-secret-v1"),
            "{req1}"
        );
        assert!(!req1.contains(&placeholder), "placeholder leaked: {req1}");

        // 3. Different unbound host (`other.secret.example.test`) must NOT receive the secret.
        let req_other = send_https(&id, "other.secret.example.test").await;
        assert!(
            req_other.contains(&format!("key={placeholder}")),
            "{req_other}"
        );
        assert!(
            !req_other.contains("wasm-secret-v1"),
            "secret leaked to unbound host: {req_other}"
        );

        // 4. Bound host that does NOT resolve to destination IP is refused before upstream sees anything.
        let before_unmapped = recorded.lock().len();
        let unmapped = exec_raw(
            &id,
            &format!(
                "wget --no-check-certificate -T 10 -O- \
                 --header='X-Fixture: {placeholder}' \
                 'https://unmapped.secret.example.test:{https_port}/fixture'"
            ),
        )
        .await;
        assert_ne!(
            unmapped["exit_code"].as_i64(),
            Some(0),
            "unmapped host must be refused: {unmapped}"
        );
        assert_eq!(
            recorded.lock().len(),
            before_unmapped,
            "unmapped host must never deliver HTTP payload upstream"
        );

        // 5. Bound host resolving to destination IP whose upstream TLS cert SAN does NOT match
        //    reaches https-intercept and is rejected by upstream TLS verification.
        let before_wrong_cert = recorded.lock().len();
        let wrong_cert = exec_raw(
            &id,
            &format!(
                "wget --no-check-certificate -T 10 -O- \
                 --header='X-Fixture: {placeholder}' \
                 'https://wrong-cert.secret.example.test:{https_port}/fixture'"
            ),
        )
        .await;
        assert_ne!(
            wrong_cert["exit_code"].as_i64(),
            Some(0),
            "cert SAN mismatch must be refused: {wrong_cert}"
        );
        assert_eq!(
            recorded.lock().len(),
            before_wrong_cert,
            "cert SAN mismatch must never deliver HTTP payload upstream"
        );
        let decisions: Value = client
            .get(format!("{base}/sandboxes/{id}/network/decisions"))
            .send()
            .await
            .expect("decisions")
            .json()
            .await
            .expect("decisions json");
        let rows = decisions["decisions"].as_array().expect("decisions array");
        assert!(
            rows.iter().any(|r| {
                r["kind"].as_str() == Some("https-intercept")
                    && r["name"].as_str() == Some("wrong-cert.secret.example.test")
            }),
            "expected https-intercept audit entry for wrong-cert host: {decisions}"
        );
        assert!(
            rows.iter().any(|r| {
                r["verdict"].as_str() == Some("deny")
                    && r["name"].as_str() == Some("unmapped.secret.example.test")
                    && r["reason"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("not where it resolves")
            }),
            "expected resolves-here refusal for unmapped host: {decisions}"
        );

        // 6. Malformed policy reload fails and retains `wasm-secret-v1`.
        write_and_reload("{not-json", false);
        let req_malformed = send_https(&id, "api.secret.example.test").await;
        assert!(
            req_malformed
                .to_ascii_lowercase()
                .contains("x-fixture: wasm-secret-v1"),
            "{req_malformed}"
        );

        // 7. Live rotation to `wasm-secret-v2`.
        let make_policy = |val: &str| {
            serde_json::to_string(&json!({
                "version": 1,
                "sandboxes": [{
                    "sandbox_id": &id,
                    "bindings": [{
                        "placeholder": &placeholder,
                        "value": val,
                        "hosts": ["api.secret.example.test"],
                    }],
                }],
            }))
            .unwrap()
        };
        write_and_reload(&make_policy("wasm-secret-v2"), true);
        let req2 = send_https(&id, "api.secret.example.test").await;
        assert!(
            req2.to_ascii_lowercase()
                .contains("x-fixture: wasm-secret-v2"),
            "{req2}"
        );

        // 8. Pause -> rotate to `wasm-secret-v3` while paused -> resume: resumed sandbox uses v3.
        let pause = client
            .post(format!("{base}/sandboxes/{id}/pause"))
            .send()
            .await
            .expect("pause");
        assert_eq!(pause.status().as_u16(), 204);
        write_and_reload(&make_policy("wasm-secret-v3"), true);
        let resume = client
            .post(format!("{base}/sandboxes/{id}/resume"))
            .send()
            .await
            .expect("resume");
        assert_eq!(resume.status().as_u16(), 201);
        let req3 = send_https(&id, "api.secret.example.test").await;
        assert!(
            req3.to_ascii_lowercase()
                .contains("x-fixture: wasm-secret-v3"),
            "{req3}"
        );

        // 9. Fork receives a new sandbox ID and does NOT inherit the parent's secret scope.
        let forked: Value = client
            .post(format!("{base}/sandboxes/{id}/fork"))
            .json(&json!({ "count": 1 }))
            .send()
            .await
            .expect("fork")
            .json()
            .await
            .expect("fork json");
        let fork_id = forked[0]["sandbox"]["sandboxID"]
            .as_str()
            .unwrap_or_else(|| panic!("fork sandboxID: {forked}"))
            .to_string();
        assert_ne!(fork_id, id);
        let req_fork = send_https(&fork_id, "api.secret.example.test").await;
        assert!(
            req_fork
                .to_ascii_lowercase()
                .contains(&format!("x-fixture: {placeholder}")),
            "fork must not inherit parent secret scope: {req_fork}"
        );
        assert!(
            !req_fork.contains("wasm-secret-v3"),
            "parent secret leaked to fork: {req_fork}"
        );

        // 10. Revocation (`sandboxes: []`): parent immediately reverts to raw placeholder.
        write_and_reload(r#"{"version":1,"sandboxes":[]}"#, true);
        let req_revoked = send_https(&id, "api.secret.example.test").await;
        assert!(
            req_revoked
                .to_ascii_lowercase()
                .contains(&format!("x-fixture: {placeholder}")),
            "{req_revoked}"
        );
        assert!(!req_revoked.contains("wasm-secret-v3"), "{req_revoked}");

        let _ = client
            .delete(format!("{base}/sandboxes/{fork_id}"))
            .send()
            .await;
        let _ = client.delete(format!("{base}/sandboxes/{id}")).send().await;
        https_server.abort();
        let _ = stop_tx.send(());
    }
}

/// End-to-end verification of the remaining HTTPS MITM gateway transforms on
/// `--backend wasm` under strict Landlock + seccomp confinement:
/// - Workload OIDC identity tokens (`GET /.well-known/openid-configuration`,
///   `GET /.well-known/jwks.json`, `iam.tokens`, `${e2b.identity.tokens.*}`):
///   verifies ES256 signature against the node's JWK, `iss`/`sub`/`aud` claims,
///   and fresh per-request minting without the guest ever holding the key.
/// - Static rule header transforms (`network.rules.*.transform.headers`):
///   injected only on matched hostnames.
/// - Host-held Git credentials (`--git-credential-in-sandbox`,
///   `--git-credential`, `--team-git-credential`): injects Basic auth only under
///   the authorized URL prefix (overriding guest-supplied `Authorization`),
///   withholds credentials outside the prefix and on `..`/`%2e%2e` traversals,
///   and isolates team-scoped credentials across teams.
#[cfg(all(test, target_os = "linux"))]
mod wasm_identity_and_git_credentials_tests {
    use super::*;
    use ih2_cluster::ownership::TeamId;
    use ih2_cluster::store::{ClusterStore, MemoryStore};
    use serde_json::{json, Value};
    use std::net::{IpAddr, Ipv4Addr};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

    fn wasm_files() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let iu = PathBuf::from(std::env::var_os("IH2_IU")?);
        let kernel = PathBuf::from(std::env::var_os("IH2_WASM_KERNEL")?);
        let agent = PathBuf::from(std::env::var_os("IH2_WASM_AGENTD")?);
        (iu.is_file() && kernel.is_file() && agent.is_file()).then_some((iu, kernel, agent))
    }

    fn host_non_loopback_ipv4() -> Option<Ipv4Addr> {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect("192.0.2.1:80").is_ok() {
                if let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr() {
                    if !v4.ip().is_loopback() && !v4.ip().is_unspecified() {
                        return Some(*v4.ip());
                    }
                }
            }
        }
        ih2_net::network_policy::host_interface_addresses()
            .into_iter()
            .find_map(|ip| match ip {
                IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
                _ => None,
            })
    }

    struct FixedResolver {
        entries: HashMap<String, Vec<IpAddr>>,
    }

    #[async_trait::async_trait]
    impl ih2_net::gateway::Resolver for FixedResolver {
        async fn resolve(&self, name: &str) -> std::io::Result<Vec<IpAddr>> {
            let key = name.trim_end_matches('.').to_ascii_lowercase();
            self.entries
                .get(&key)
                .cloned()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "unknown host"))
        }
    }

    fn b64url_decode(s: &str) -> Vec<u8> {
        let value = |c: u8| -> u32 {
            match c {
                b'A'..=b'Z' => u32::from(c - b'A'),
                b'a'..=b'z' => u32::from(c - b'a') + 26,
                b'0'..=b'9' => u32::from(c - b'0') + 52,
                b'-' => 62,
                b'_' => 63,
                _ => panic!("not base64url: {c}"),
            }
        };
        let mut out = Vec::new();
        for chunk in s.as_bytes().chunks(4) {
            let mut n = 0u32;
            for (i, c) in chunk.iter().enumerate() {
                n |= value(*c) << (18 - 6 * i);
            }
            let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
            out.extend_from_slice(&bytes[..chunk.len() - 1]);
        }
        out
    }

    fn b64_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn generate_upstream_tls(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
        if !Path::new("/usr/bin/openssl").is_file() {
            return None;
        }
        let tls_dir = dir.join("tls");
        std::fs::create_dir_all(&tls_dir).expect("mkdir tls");
        std::fs::set_permissions(&tls_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod tls");
        let ca_key = tls_dir.join("ca.key");
        let ca_pem = tls_dir.join("ca.pem");
        let srv_key = tls_dir.join("srv.key");
        let srv_csr = tls_dir.join("srv.csr");
        let srv_pem = tls_dir.join("srv.pem");
        let srv_ext = tls_dir.join("srv.ext");
        std::fs::write(
            &srv_ext,
            "subjectAltName=DNS:api.cloud.example.test,DNS:other.cloud.example.test,DNS:git.example.test\n\
             extendedKeyUsage=serverAuth\n\
             basicConstraints=critical,CA:FALSE\n",
        )
        .expect("write srv.ext");
        let run = |args: &[&str]| {
            let out = std::process::Command::new("/usr/bin/openssl")
                .args(args)
                .output()
                .expect("spawn openssl");
            assert!(
                out.status.success(),
                "openssl {args:?} failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca_pem.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=ih2-wasm-id-git-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ]);
        run(&[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-keyout",
            srv_key.to_str().unwrap(),
            "-out",
            srv_csr.to_str().unwrap(),
            "-subj",
            "/CN=api.cloud.example.test",
        ]);
        run(&[
            "x509",
            "-req",
            "-in",
            srv_csr.to_str().unwrap(),
            "-CA",
            ca_pem.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-out",
            srv_pem.to_str().unwrap(),
            "-days",
            "1",
            "-extfile",
            srv_ext.to_str().unwrap(),
        ]);
        std::fs::set_permissions(&ca_pem, std::fs::Permissions::from_mode(0o600))
            .expect("chmod ca");
        Some((ca_pem, srv_pem, srv_key))
    }

    #[tokio::test]
    async fn wasm_workload_oidc_jwt_header_injection_and_team_git_credentials() {
        let Some((iu, kernel, agent)) = wasm_files() else {
            eprintln!(
                "skipping wasm identity/git test: IH2_IU/IH2_WASM_KERNEL/IH2_WASM_AGENTD unset"
            );
            return;
        };
        let Some(host_ip) = host_non_loopback_ipv4() else {
            eprintln!("skipping wasm identity/git test: no non-loopback IPv4 interface");
            return;
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod tmp");
        let Some((ca_pem, srv_pem, srv_key)) = generate_upstream_tls(tmp.path()) else {
            eprintln!("skipping wasm identity/git test: /usr/bin/openssl unavailable");
            return;
        };

        // Start in-process HTTPS upstream recording every request line + headers.
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&srv_pem)
            .expect("read server cert")
            .collect::<Result<_, _>>()
            .expect("parse server cert");
        let key = PrivateKeyDer::from_pem_file(&srv_key).expect("read server key");
        let server_cfg =
            tokio_rustls::rustls::ServerConfig::builder_with_provider(ih2_tls::provider())
                .with_protocol_versions(ih2_tls::PROTOCOL_VERSIONS)
                .expect("tls versions")
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .expect("tls server cfg");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
        let tls_listener = tokio::net::TcpListener::bind((host_ip, 0))
            .await
            .expect("bind https upstream");
        let https_port = tls_listener.local_addr().unwrap().port();
        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);
        let https_server = tokio::spawn(async move {
            while let Ok((tcp, _)) = tls_listener.accept().await {
                let acceptor = acceptor.clone();
                let recorded = Arc::clone(&recorded_srv);
                tokio::spawn(async move {
                    struct SplitTls12 {
                        inner: tokio::net::TcpStream,
                        plaintext_handshake: bool,
                        pending: Vec<u8>,
                        off: usize,
                    }
                    impl SplitTls12 {
                        fn poll_drain(
                            &mut self,
                            cx: &mut std::task::Context<'_>,
                        ) -> std::task::Poll<std::io::Result<()>> {
                            use tokio::io::AsyncWrite;
                            while self.off < self.pending.len() {
                                let n = std::task::ready!(std::pin::Pin::new(&mut self.inner)
                                    .poll_write(cx, &self.pending[self.off..]))?;
                                if n == 0 {
                                    return std::task::Poll::Ready(Err(std::io::Error::new(
                                        std::io::ErrorKind::WriteZero,
                                        "write zero",
                                    )));
                                }
                                self.off += n;
                            }
                            self.pending.clear();
                            self.off = 0;
                            std::task::Poll::Ready(Ok(()))
                        }
                    }
                    impl tokio::io::AsyncRead for SplitTls12 {
                        fn poll_read(
                            mut self: std::pin::Pin<&mut Self>,
                            cx: &mut std::task::Context<'_>,
                            buf: &mut tokio::io::ReadBuf<'_>,
                        ) -> std::task::Poll<std::io::Result<()>> {
                            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
                        }
                    }
                    impl tokio::io::AsyncWrite for SplitTls12 {
                        fn poll_write(
                            mut self: std::pin::Pin<&mut Self>,
                            cx: &mut std::task::Context<'_>,
                            buf: &[u8],
                        ) -> std::task::Poll<std::io::Result<usize>> {
                            if self.off < self.pending.len() {
                                std::task::ready!(self.poll_drain(cx))?;
                            }
                            if self.plaintext_handshake && buf.len() >= 5 && buf[0] == 0x16 {
                                let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
                                if buf[1] == 0x03 && buf[2] == 0x03 && 5 + rec_len == buf.len() {
                                    let body = &buf[5..];
                                    let mut parts = Vec::new();
                                    let mut pos = 0;
                                    while pos + 4 <= body.len() {
                                        let mlen = ((body[pos + 1] as usize) << 16)
                                            | ((body[pos + 2] as usize) << 8)
                                            | (body[pos + 3] as usize);
                                        if pos + 4 + mlen > body.len() {
                                            break;
                                        }
                                        parts.push(&body[pos..pos + 4 + mlen]);
                                        pos += 4 + mlen;
                                    }
                                    if pos == body.len() && parts.len() >= 2 {
                                        self.pending.clear();
                                        self.off = 0;
                                        for part in parts {
                                            self.pending.extend_from_slice(&[0x16, 0x03, 0x03]);
                                            self.pending.extend_from_slice(
                                                &(part.len() as u16).to_be_bytes(),
                                            );
                                            self.pending.extend_from_slice(part);
                                        }
                                        if let std::task::Poll::Ready(Err(e)) = self.poll_drain(cx)
                                        {
                                            return std::task::Poll::Ready(Err(e));
                                        }
                                        return std::task::Poll::Ready(Ok(buf.len()));
                                    }
                                }
                            } else if !buf.is_empty() && buf[0] != 0x16 {
                                self.plaintext_handshake = false;
                            }
                            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
                        }
                        fn poll_flush(
                            mut self: std::pin::Pin<&mut Self>,
                            cx: &mut std::task::Context<'_>,
                        ) -> std::task::Poll<std::io::Result<()>> {
                            std::task::ready!(self.poll_drain(cx))?;
                            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
                        }
                        fn poll_shutdown(
                            mut self: std::pin::Pin<&mut Self>,
                            cx: &mut std::task::Context<'_>,
                        ) -> std::task::Poll<std::io::Result<()>> {
                            std::task::ready!(self.poll_drain(cx))?;
                            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
                        }
                    }
                    let Ok(mut tls) = acceptor
                        .accept(SplitTls12 {
                            inner: tcp,
                            plaintext_handshake: true,
                            pending: Vec::new(),
                            off: 0,
                        })
                        .await
                    else {
                        return;
                    };
                    let mut req_buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while let Ok(n) = tls.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                        if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.len() >= 16384 {
                            break;
                        }
                    }
                    recorded
                        .lock()
                        .push(String::from_utf8_lossy(&req_buf).into_owned());
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                        )
                        .await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        let upstream_roots = ih2_net::gateway::mitm::upstream_roots_from_private_file(&ca_pem)
            .expect("upstream roots");
        let authority = Arc::new(Authority::generate().expect("authority"));
        let issuer = "https://oidc.ih2.example.test".to_string();
        let identity = Arc::new(
            identity::Identity::generate(Some(issuer.clone()), "hv2.local".into())
                .expect("identity"),
        );

        let git_base = format!("https://git.example.test:{https_port}");
        let node_cred =
            git_repos::Credential::new(&format!("{git_base}/other/"), "bot:node-secret")
                .expect("node git cred");
        let alpha = TeamId::parse("alpha").expect("alpha");
        let beta = TeamId::parse("beta").expect("beta");
        let alpha_cred =
            git_repos::Credential::new(&format!("{git_base}/team/"), "bot:alpha-secret")
                .expect("alpha git cred");
        let beta_cred = git_repos::Credential::new(&format!("{git_base}/team/"), "bot:beta-secret")
            .expect("beta git cred");
        let host_git = HostGit::build(
            true,
            &[node_cred],
            &[(alpha.clone(), alpha_cred), (beta.clone(), beta_cred)],
        )
        .expect("HostGit::build");

        let proc_dir = tmp.path().join("wasm");
        let suspend_dir = tmp.path().join("suspended");
        std::fs::create_dir_all(&suspend_dir).expect("suspend_dir");
        let proc_cfg = process_backend::init_wasm(agent, iu.clone(), proc_dir.clone(), true)
            .expect("init_wasm");
        let mut initrds = BTreeMap::new();
        initrds.insert("base".to_string(), kernel.to_string_lossy().into_owned());

        let cidr_str = format!("{host_ip}/32");
        let cidr = ih2_net::network_policy::Cidr::parse(&cidr_str).expect("cidr");
        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let api_port = api_listener.local_addr().unwrap().port();
        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        let token = "wasm-id-git-cluster-token";
        let node_agent = ih2_cluster::node::NodeAgent::new(
            Arc::clone(&store),
            ih2_cluster::node::NodeConfig {
                id: "wasm-id-git-node".to_string(),
                api: format!("http://127.0.0.1:{api_port}"),
                proxy: "127.0.0.1:1".parse().unwrap(),
                capacity: 8,
                ttl: Duration::from_secs(60),
                jwk: None,
                templates: vec!["base".to_string()],
                wasm: true,
            },
        );
        node_agent.join().await.expect("node join");

        let opts = Options {
            backend: Backend::Wasm,
            shares: std::collections::BTreeMap::new(),
            share_gpus: false,
            rootfs: None,
            process_dir: Some(proc_dir),
            process_binds: Vec::new(),
            process_disk_bytes: None,
            process_disk_fuse: true,
            process_scope: true,
            process_ids: true,
            wasm_iu: Some(iu),
            wasm_kernel: Some(kernel.to_string_lossy().into_owned()),
            require_wasm_confinement: true,
            port: api_port,
            proxy_port: 1,
            bind: None,
            allow_unauthenticated: false,
            proxy_open: false,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            tls_cert: None,
            tls_key: None,
            kernel: String::new(),
            initrd: String::new(),
            memory_mb: 256,
            cpu_cores: 1,
            ready_timeout: Duration::from_secs(30),
            cold_start_concurrency: None,
            guest_transport: GuestTransport::default(),
            network: true,
            egress_secrets_file: None,
            egress_upstream_ca: Some(ca_pem.to_string_lossy().into_owned()),
            egress_default: Verdict::Deny,
            allow_private_egress_proxy: false,
            shields: shields::ShieldOptions::default(),
            verify_upload_hash: false,
            tenant_reserved: vec![cidr],
            capacity: 8,
            cluster_store: Some("memory:".to_string()),
            cluster_namespace: "wasm-id-git".to_string(),
            node_id: Some("wasm-id-git-node".to_string()),
            advertise_api: Some(format!("http://127.0.0.1:{api_port}")),
            advertise_proxy: Some("127.0.0.1:1".to_string()),
            cluster_token: Some(token.to_string()),
            node_ttl: Duration::from_secs(60),
            registration_reconcile_interval: None,
            no_template: true,
            require_template: false,
            prefault: false,
            no_net_offload: false,
            fips: false,
            templates: Vec::new(),
            guest_kit: None,
            volume_dir: None,
            disk_dir: None,
            machine_dir: None,
            machine_ports: (20000, 29999),
            machine_port_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            firmware: None,
            guest_agent: None,
            image_dir: None,
            lit: None,
            lit_remotes: Vec::new(),
            git_remotes: Vec::new(),
            git_credentials: Vec::new(),
            git_in_sandbox: true,
            team_git_credentials: Vec::new(),
            otlp_flags: ih2_cluster::otlp::Flags::default(),
            otlp: None,
            allow_private_webhooks: false,
            allow_private_registries: false,
            registry_allow: Vec::new(),
            allow_unconfined_e2fs_tools: false,
            snapshot_store: None,
            mtls_ca: None,
            mtls_cert: None,
            mtls_key: None,
            identity_issuer: Some(issuer.clone()),
            trust_domain: "hv2.local".to_string(),
            identity_key: None,
            evict_idle_after: None,
            warm_pool: 0,
            sized_templates: sized::DEFAULT_LIMIT,
            sized_template_disk_gb: sized::DEFAULT_DISK_GB,
            template_sizes: Vec::new(),
            disk_slot: false,
            idle_pause_after: None,
            auto_checkpoint_every: None,
            idle_standby_after: None,
        };

        let resolver: Arc<dyn ih2_net::gateway::Resolver> = Arc::new(FixedResolver {
            entries: HashMap::from([
                (
                    "api.cloud.example.test".to_string(),
                    vec![IpAddr::V4(host_ip)],
                ),
                (
                    "other.cloud.example.test".to_string(),
                    vec![IpAddr::V4(host_ip)],
                ),
                ("git.example.test".to_string(), vec![IpAddr::V4(host_ip)]),
            ]),
        });
        let events = ih2_cluster::events::Dispatcher::new(Arc::clone(&store), false);
        let state = Arc::new(AppState {
            shields: shields::NodeShields::open(&opts.shields).expect("shields"),
            events,
            checkpoints: parking_lot::Mutex::new(HashMap::new()),
            authority: Some(authority),
            secret_scopes: None,
            host_git,
            upstream_roots,
            resolver: Some(resolver),
            opts,
            process: Some(proc_cfg),
            sandboxes: Mutex::new(HashMap::new()),
            next_cid: Mutex::new(0),
            local_networks: Arc::new(local_network::Registry::default()),
            routes: Arc::new(PortMap::new()),
            slots: Arc::new(tokio::sync::Semaphore::new(8)),
            core_slots: None,
            cold_boot_slots: None,
            templates: parking_lot::RwLock::new(BTreeMap::new()),
            initrds: parking_lot::RwLock::new(initrds),
            built_process_templates: parking_lot::RwLock::new(BTreeMap::new()),
            wasm_initrds: parking_lot::RwLock::new(BTreeMap::new()),
            builds: Mutex::new(BTreeMap::new()),
            sizes: parking_lot::RwLock::new(BTreeMap::new()),
            sized: sized::SizedTemplates::default(),
            telemetry: parking_lot::Mutex::new(HashMap::new()),
            pool: pool::Pool::default(),
            forwards: forwards::Forwards::default(),
            snapshots: parking_lot::RwLock::new(BTreeMap::new()),
            step_builds: parking_lot::Mutex::new(HashMap::new()),
            uploads: builds::UploadGrants::default(),
            http: ih2_tls::http_client_new(),
            metrics: NodeMetrics::default(),
            node: Some(node_agent),
            paused: Mutex::new(HashMap::new()),
            suspend_dir,
            store: None,
            identity: Some(identity),
            node_id: "wasm-id-git-node".to_string(),
            transitions: Mutex::new(HashMap::new()),
        });

        let app = Router::new()
            .route("/sandboxes", post(create_v1))
            .route(
                "/sandboxes/{sandboxID}",
                axum::routing::delete(destroy_sandbox),
            )
            .route("/sandboxes/{sandboxID}/exec", post(exec))
            .route_layer(axum::middleware::from_fn_with_state(
                Arc::clone(&state),
                require_cluster_token,
            ))
            .route("/.well-known/jwks.json", get(node_jwks))
            .route(
                "/.well-known/openid-configuration",
                get(node_openid_configuration),
            )
            .with_state(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(api_listener, app)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await;
        });

        let base = format!("http://127.0.0.1:{api_port}");
        let client = ih2_tls::http_client_new();

        // 1. Verify OIDC discovery + JWKS public key endpoints.
        let oidc: Value = client
            .get(format!("{base}/.well-known/openid-configuration"))
            .send()
            .await
            .expect("oidc")
            .json()
            .await
            .expect("oidc json");
        assert_eq!(oidc["issuer"].as_str(), Some(issuer.as_str()));
        let jwks: Value = client
            .get(format!("{base}/.well-known/jwks.json"))
            .send()
            .await
            .expect("jwks")
            .json()
            .await
            .expect("jwks json");
        let jwk = &jwks["keys"][0];
        let mut pub_point = vec![4u8];
        pub_point.extend(b64url_decode(jwk["x"].as_str().expect("x")));
        pub_point.extend(b64url_decode(jwk["y"].as_str().expect("y")));

        let create_sbx = |team: &str| {
            let req = client
                .post(format!("{base}/sandboxes"))
                .header("X-Ih2-Cluster-Token", token)
                .header(ih2_cluster::ownership::TEAM_HEADER, team)
                .json(&json!({
                    "templateID": "base",
                    "timeout": 180,
                    "iam": {
                        "tokens": {
                            "cloud": {
                                "audience": "sts.cloud.example",
                                "tokenType": "JWT-SVID",
                            }
                        }
                    },
                    "network": {
                        "allowOut": [cidr_str],
                        "rules": {
                            "api.cloud.example.test": [{
                                "transform": {
                                    "headers": {
                                        "Authorization": "Bearer ${e2b.identity.tokens.cloud}",
                                        "X-Injected-By": "ih2-gateway",
                                    }
                                }
                            }]
                        }
                    }
                }));
            async move {
                let resp = req.send().await.expect("create");
                assert_eq!(resp.status().as_u16(), 201);
                let v: Value = resp.json().await.expect("create json");
                v["sandboxID"].as_str().expect("sandboxID").to_string()
            }
        };

        let sbx_alpha = create_sbx("alpha").await;
        let sbx_beta = create_sbx("beta").await;

        let exec_ok = |sbx: &str, cmd: &str| {
            let req = client
                .post(format!("{base}/sandboxes/{sbx}/exec"))
                .header("X-Ih2-Cluster-Token", token)
                .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
            let cmd_owned = cmd.to_string();
            async move {
                let v: Value = req.send().await.expect("exec").json().await.expect("json");
                assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd_owned}`: {v}");
                v["stdout"].as_str().unwrap_or_default().trim().to_string()
            }
        };

        for sbx in [&sbx_alpha, &sbx_beta] {
            exec_ok(
                sbx,
                &format!(
                    "echo '{host_ip} api.cloud.example.test other.cloud.example.test git.example.test' >> /etc/hosts"
                ),
            )
            .await;
        }

        let fetch = |sbx: &str, url: &str, extra_header: Option<&str>| {
            let hdr = extra_header
                .map(|h| format!("--header='{h}' "))
                .unwrap_or_default();
            let cmd = format!("wget --no-check-certificate -T 10 -O- {hdr}'{url}'");
            let req = client
                .post(format!("{base}/sandboxes/{sbx}/exec"))
                .header("X-Ih2-Cluster-Token", token)
                .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
            let recorded = Arc::clone(&recorded);
            async move {
                let before = recorded.lock().len();
                let v: Value = req.send().await.expect("exec").json().await.expect("json");
                assert_eq!(v["exit_code"].as_i64(), Some(0), "exec `{cmd}`: {v}");
                assert_eq!(v["stdout"].as_str().unwrap_or_default().trim(), "OK");
                let all = recorded.lock();
                assert_eq!(all.len(), before + 1);
                all.last().unwrap().clone()
            }
        };

        let header_value = |raw: &str, name: &str| -> Option<String> {
            let needle = format!("{}:", name.to_ascii_lowercase());
            raw.lines().find_map(|line| {
                let lower = line.to_ascii_lowercase();
                lower
                    .starts_with(&needle)
                    .then(|| line[needle.len()..].trim().to_string())
            })
        };

        // 2. Workload OIDC JWT-SVID + static header injection on `api.cloud.example.test`.
        let req_cloud_1 = fetch(
            &sbx_alpha,
            &format!("https://api.cloud.example.test:{https_port}/v1/call"),
            None,
        )
        .await;
        assert_eq!(
            header_value(&req_cloud_1, "x-injected-by").as_deref(),
            Some("ih2-gateway"),
            "{req_cloud_1}"
        );
        let auth1 = header_value(&req_cloud_1, "authorization").expect("Bearer JWT");
        let jwt1 = auth1.strip_prefix("Bearer ").expect("Bearer prefix");
        let parts: Vec<&str> = jwt1.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT parts: {jwt1}");
        assert!(
            ih2_tls::certs::verify_fixed(
                &pub_point,
                format!("{}.{}", parts[0], parts[1]).as_bytes(),
                &b64url_decode(parts[2]),
            ),
            "JWT-SVID ES256 signature verifies against node JWKS"
        );
        let claims: Value = serde_json::from_slice(&b64url_decode(parts[1])).expect("claims json");
        assert_eq!(claims["iss"].as_str(), Some(issuer.as_str()));
        assert_eq!(
            claims["sub"].as_str(),
            Some(format!("spiffe://hv2.local/sandbox/{sbx_alpha}").as_str())
        );
        assert_eq!(claims["aud"], json!(["sts.cloud.example"]));

        // Fresh token minted per request (distinct `jti`), and unmatched host receives no headers.
        let req_cloud_2 = fetch(
            &sbx_alpha,
            &format!("https://api.cloud.example.test:{https_port}/v1/call"),
            None,
        )
        .await;
        let auth2 = header_value(&req_cloud_2, "authorization").expect("second Bearer JWT");
        assert_ne!(auth1, auth2, "each request must receive a fresh minted JWT");

        let req_other_cloud = fetch(
            &sbx_alpha,
            &format!("https://other.cloud.example.test:{https_port}/v1/call"),
            None,
        )
        .await;
        assert!(header_value(&req_other_cloud, "authorization").is_none());
        assert!(header_value(&req_other_cloud, "x-injected-by").is_none());

        // 3. Host Git credentials: team `alpha` gets alpha's token under `/team/`
        //    (replacing any guest-supplied Authorization), node-scoped fallback under
        //    `/other/`, nothing under `/open/`, prefix-boundary `/team-other/`, or
        //    traversal paths (`/team/../open/`, `/team/%2e%2e/open/`), and team `beta`
        //    gets beta's token (never alpha's).
        let node_auth = format!("Basic {}", b64_encode(b"bot:node-secret"));
        let alpha_auth = format!("Basic {}", b64_encode(b"bot:alpha-secret"));
        let beta_auth = format!("Basic {}", b64_encode(b"bot:beta-secret"));

        let git_alpha = fetch(
            &sbx_alpha,
            &format!("{git_base}/team/repo.git/info/refs"),
            Some("Authorization: Basic Z3Vlc3Q6ZmFrZQ=="),
        )
        .await;
        assert_eq!(
            header_value(&git_alpha, "authorization").as_deref(),
            Some(alpha_auth.as_str()),
            "{git_alpha}"
        );

        let git_node = fetch(
            &sbx_alpha,
            &format!("{git_base}/other/repo.git/info/refs"),
            None,
        )
        .await;
        assert_eq!(
            header_value(&git_node, "authorization").as_deref(),
            Some(node_auth.as_str()),
            "node-scoped host Git credential must apply under /other/: {git_node}"
        );

        for blocked_path in [
            "/open/repo.git/info/refs",
            "/team-other/repo.git/info/refs",
            "/team/../open/repo.git/info/refs",
            "/team/%2e%2e/open/repo.git/info/refs",
        ] {
            let req = fetch(&sbx_alpha, &format!("{git_base}{blocked_path}"), None).await;
            assert!(
                header_value(&req, "authorization").is_none(),
                "path {blocked_path} must not receive host Git credential: {req}"
            );
        }

        let git_beta = fetch(
            &sbx_beta,
            &format!("{git_base}/team/repo.git/info/refs"),
            None,
        )
        .await;
        assert_eq!(
            header_value(&git_beta, "authorization").as_deref(),
            Some(beta_auth.as_str()),
            "team beta must receive beta's Git credential, not alpha's: {git_beta}"
        );

        let _ = client
            .delete(format!("{base}/sandboxes/{sbx_alpha}"))
            .header("X-Ih2-Cluster-Token", token)
            .send()
            .await;
        let _ = client
            .delete(format!("{base}/sandboxes/{sbx_beta}"))
            .header("X-Ih2-Cluster-Token", token)
            .send()
            .await;
        https_server.abort();
        let _ = stop_tx.send(());
    }
}

/// Real `ih2-cluster` `ControlPlane` + `ProxyResolver` driving two confined
/// `--backend wasm` nodes sharing a `SnapshotStore` alongside a higher-headroom
/// VM node in the same cluster:
/// - Multi-vCPU creates (`cpuCount: 2`) route to the VM node instead of failing
///   with 400 on the wasm nodes.
/// - A real `unkernel.wasm` sandbox created via `ControlPlane` records
///   `wasm: true`, pauses into the shared store, and fails over across wasm
///   nodes for BOTH `POST /sandboxes/{id}/resume` AND transparent cluster
///   sandbox proxy `autoResume` without ever routing to the higher-headroom VM
///   node.
#[cfg(all(test, target_os = "linux"))]
mod wasm_control_plane_tests {
    use super::*;
    use ih2_cluster::control::{ClusterRoutes, ControlConfig, ControlPlane};
    use ih2_cluster::store::{ClusterStore, MemoryStore};
    use serde_json::Value;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::PathBuf;

    fn wasm_bins() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let iu = PathBuf::from(std::env::var_os("IH2_IU")?);
        let kernel = PathBuf::from(std::env::var_os("IH2_WASM_KERNEL")?);
        let agent = PathBuf::from(std::env::var_os("IH2_WASM_AGENTD")?);
        (iu.is_file() && kernel.is_file() && agent.is_file()).then_some((iu, kernel, agent))
    }

    async fn spawn_wasm_cluster_node(
        node_id: &str,
        capacity: u32,
        store: Arc<dyn ClusterStore>,
        snap_store_dir: &std::path::Path,
        token: &str,
        iu: &std::path::Path,
        kernel: &std::path::Path,
        agent: &std::path::Path,
        dir: &std::path::Path,
    ) -> (
        Arc<AppState>,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let api_addr = api_listener.local_addr().unwrap();
        let proxy_probe = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("probe proxy");
        let proxy_addr = proxy_probe.local_addr().unwrap();
        drop(proxy_probe);

        let proc_dir = dir.join("wasm");
        let suspend_dir = dir.join("suspended");
        std::fs::create_dir_all(&suspend_dir).expect("suspend_dir");
        let proc_cfg = process_backend::init_wasm(
            agent.to_path_buf(),
            iu.to_path_buf(),
            proc_dir.clone(),
            true,
        )
        .expect("init_wasm");
        let mut initrds = BTreeMap::new();
        initrds.insert("base".to_string(), kernel.to_string_lossy().into_owned());
        initrds.insert(
            "wasm-only".to_string(),
            kernel.to_string_lossy().into_owned(),
        );

        let snap_store = SnapshotStore::open(snap_store_dir).expect("open snapshot store");
        let node_agent = NodeAgent::new(
            Arc::clone(&store),
            NodeConfig {
                id: node_id.to_string(),
                api: format!("http://{api_addr}"),
                proxy: proxy_addr,
                capacity,
                ttl: Duration::from_secs(60),
                jwk: None,
                templates: vec!["base".to_string(), "wasm-only".to_string()],
                wasm: true,
            },
        );
        node_agent.join().await.expect("node join");

        let opts = Options {
            backend: Backend::Wasm,
            shares: std::collections::BTreeMap::new(),
            share_gpus: false,
            rootfs: None,
            process_dir: Some(proc_dir),
            process_binds: Vec::new(),
            process_disk_bytes: None,
            process_disk_fuse: true,
            process_scope: true,
            process_ids: true,
            wasm_iu: Some(iu.to_path_buf()),
            wasm_kernel: Some(kernel.to_string_lossy().into_owned()),
            require_wasm_confinement: true,
            port: api_addr.port(),
            proxy_port: proxy_addr.port(),
            bind: None,
            allow_unauthenticated: false,
            proxy_open: false,
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            tls_cert: None,
            tls_key: None,
            kernel: String::new(),
            initrd: String::new(),
            memory_mb: 256,
            cpu_cores: 1,
            ready_timeout: Duration::from_secs(30),
            cold_start_concurrency: None,
            guest_transport: GuestTransport::default(),
            network: false,
            egress_secrets_file: None,
            egress_upstream_ca: None,
            egress_default: Verdict::Deny,
            allow_private_egress_proxy: false,
            shields: shields::ShieldOptions::default(),
            verify_upload_hash: false,
            tenant_reserved: Vec::new(),
            capacity,
            cluster_store: Some("memory:".to_string()),
            cluster_namespace: "wasm-cp".to_string(),
            node_id: Some(node_id.to_string()),
            advertise_api: Some(format!("http://{api_addr}")),
            advertise_proxy: Some(proxy_addr.to_string()),
            cluster_token: Some(token.to_string()),
            node_ttl: Duration::from_secs(60),
            registration_reconcile_interval: None,
            no_template: true,
            require_template: false,
            prefault: false,
            no_net_offload: false,
            fips: false,
            templates: Vec::new(),
            guest_kit: None,
            volume_dir: None,
            disk_dir: None,
            machine_dir: None,
            machine_ports: (20000, 29999),
            machine_port_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            firmware: None,
            guest_agent: None,
            image_dir: None,
            lit: None,
            lit_remotes: Vec::new(),
            git_remotes: Vec::new(),
            git_credentials: Vec::new(),
            git_in_sandbox: false,
            team_git_credentials: Vec::new(),
            otlp_flags: ih2_cluster::otlp::Flags::default(),
            otlp: None,
            allow_private_webhooks: false,
            allow_private_registries: false,
            registry_allow: Vec::new(),
            allow_unconfined_e2fs_tools: false,
            snapshot_store: Some(snap_store_dir.to_path_buf()),
            mtls_ca: None,
            mtls_cert: None,
            mtls_key: None,
            identity_issuer: None,
            trust_domain: "hv2.local".to_string(),
            identity_key: None,
            evict_idle_after: None,
            warm_pool: 0,
            sized_templates: sized::DEFAULT_LIMIT,
            sized_template_disk_gb: sized::DEFAULT_DISK_GB,
            template_sizes: Vec::new(),
            disk_slot: false,
            idle_pause_after: None,
            auto_checkpoint_every: None,
            idle_standby_after: None,
        };

        let events = ih2_cluster::events::Dispatcher::new(Arc::clone(&store), false);
        let state = Arc::new(AppState {
            shields: shields::NodeShields::open(&opts.shields).expect("shields"),
            events,
            checkpoints: parking_lot::Mutex::new(HashMap::new()),
            authority: None,
            secret_scopes: None,
            host_git: HostGit::default(),
            upstream_roots: Vec::new(),
            resolver: None,
            opts,
            process: Some(proc_cfg),
            sandboxes: Mutex::new(HashMap::new()),
            next_cid: Mutex::new(0),
            local_networks: Arc::new(local_network::Registry::default()),
            routes: Arc::new(PortMap::new()),
            slots: Arc::new(tokio::sync::Semaphore::new(capacity as usize)),
            core_slots: None,
            cold_boot_slots: None,
            templates: parking_lot::RwLock::new(BTreeMap::new()),
            initrds: parking_lot::RwLock::new(initrds),
            built_process_templates: parking_lot::RwLock::new(BTreeMap::new()),
            wasm_initrds: parking_lot::RwLock::new(BTreeMap::new()),
            builds: Mutex::new(BTreeMap::new()),
            sizes: parking_lot::RwLock::new(BTreeMap::new()),
            sized: sized::SizedTemplates::default(),
            telemetry: parking_lot::Mutex::new(HashMap::new()),
            pool: pool::Pool::default(),
            forwards: forwards::Forwards::default(),
            snapshots: parking_lot::RwLock::new(BTreeMap::new()),
            step_builds: parking_lot::Mutex::new(HashMap::new()),
            uploads: builds::UploadGrants::default(),
            http: ih2_tls::http_client_new(),
            metrics: NodeMetrics::default(),
            node: Some(node_agent),
            paused: Mutex::new(HashMap::new()),
            suspend_dir,
            store: Some(snap_store),
            identity: None,
            node_id: node_id.to_string(),
            transitions: Mutex::new(HashMap::new()),
        });

        let routes: Arc<dyn sandbox_proxy::SandboxRoutes> = Arc::new(ResumingRoutes {
            preamble: proxy_preamble_policy(&state.opts),
            state: Arc::clone(&state),
        });
        let (proxy_tx, proxy_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = sandbox_proxy::serve(proxy_addr, routes, proxy_rx).await;
        });

        let app = Router::new()
            .route("/sandboxes", post(create_v1).get(list_sandboxes))
            .route(
                "/sandboxes/{sandboxID}",
                get(sandbox_detail).delete(destroy_sandbox),
            )
            .route("/sandboxes/{sandboxID}/exec", post(exec))
            .route("/sandboxes/{sandboxID}/pause", post(pause_route))
            .route("/sandboxes/{sandboxID}/resume", post(resume_route))
            .route_layer(axum::middleware::from_fn_with_state(
                Arc::clone(&state),
                require_cluster_token,
            ))
            .with_state(Arc::clone(&state));
        let (api_tx, api_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(api_listener, app)
                .with_graceful_shutdown(async {
                    let _ = api_rx.await;
                })
                .await;
        });

        (state, api_tx, proxy_tx)
    }

    #[tokio::test]
    async fn wasm_cluster_control_plane_mixed_routing_failover_and_proxy_autoresume() {
        let Some((iu, kernel, agent)) = wasm_bins() else {
            eprintln!(
                "skipping wasm control-plane E2E: IH2_IU/IH2_WASM_KERNEL/IH2_WASM_AGENTD unset"
            );
            return;
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let snap_store_dir = tmp.path().join("shared-store");
        let store: Arc<dyn ClusterStore> = Arc::new(MemoryStore::new());
        let cluster_token = "wasm-cp-cluster-token";
        let api_key = "wasm-cp-api-key";

        // 1. Two real confined `--backend wasm` nodes sharing `--snapshot-store`
        //    plus a higher-headroom simulated VM node (`vm-c`, `wasm: false`).
        let (state_a, stop_a, pstop_a) = spawn_wasm_cluster_node(
            "wasm-a",
            4,
            Arc::clone(&store),
            &snap_store_dir,
            cluster_token,
            &iu,
            &kernel,
            &agent,
            &tmp.path().join("node-a"),
        )
        .await;
        let (state_b, stop_b, pstop_b) = spawn_wasm_cluster_node(
            "wasm-b",
            2,
            Arc::clone(&store),
            &snap_store_dir,
            cluster_token,
            &iu,
            &kernel,
            &agent,
            &tmp.path().join("node-b"),
        )
        .await;

        let vm_hits = Arc::new(Mutex::new(Vec::<String>::new()));
        let vm_hits_clone = Arc::clone(&vm_hits);
        let vm_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind vm stub");
        let vm_addr = vm_listener.local_addr().unwrap();
        let vm_app =
            Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri| {
                let vm_hits = Arc::clone(&vm_hits_clone);
                async move {
                    vm_hits.lock().push(format!("{method} {}", uri.path()));
                    (
                        StatusCode::CREATED,
                        Json(json!({ "sandboxID": "vm-sbx-2cpu", "node": "vm-c" })),
                    )
                }
            });
        let vm_server = tokio::spawn(async move {
            let _ = axum::serve(vm_listener, vm_app).await;
        });
        let vm_node = ih2_cluster::model::NodeInfo {
            id: "vm-c".to_string(),
            api: format!("http://{vm_addr}"),
            proxy: vm_addr,
            capacity: 64,
            running: 0,
            heartbeat_ms: now_ms(),
            version: "fixture".to_string(),
            jwk: None,
            templates: vec!["base".to_string()],
            template_metadata: BTreeMap::new(),
            wasm: false,
            allocatable_cores: None,
            cores_used: 0,
        };
        store
            .put_node(&vm_node, Duration::from_secs(60))
            .await
            .expect("put vm node");

        // 2. Real `ControlPlane` API + cluster `sandbox_proxy` with `ClusterRoutes`.
        let cp_proxy_probe = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("probe cp proxy");
        let cp_proxy_addr = cp_proxy_probe.local_addr().unwrap();
        drop(cp_proxy_probe);
        let cp_routes = Arc::new(
            ClusterRoutes::new(Arc::clone(&store), Duration::from_millis(50))
                .with_proxy_token(Some(cluster_token.to_string())),
        );
        let (cp_proxy_tx, cp_proxy_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = sandbox_proxy::serve(cp_proxy_addr, cp_routes, cp_proxy_rx).await;
        });

        let control = ControlPlane::new(
            Arc::clone(&store),
            ControlConfig {
                api_key: Some(api_key.to_string()),
                api_keys: Vec::new(),
                access_audit: None,
                cluster_token: Some(cluster_token.to_string()),
                proxy_port: cp_proxy_addr.port(),
                create_timeout: Duration::from_secs(30),
                identity_issuer: None,
            },
        );
        let cp_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind cp");
        let cp_base = format!("http://{}", cp_listener.local_addr().unwrap());
        let (cp_tx, cp_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(cp_listener, ih2_cluster::control::router(control))
                .with_graceful_shutdown(async {
                    let _ = cp_rx.await;
                })
                .await;
        });

        let client = ih2_tls::http_client_new();

        // 3. Multi-vCPU request routes to `vm-c` despite wasm nodes being alive.
        let multi: Value = client
            .post(format!("{cp_base}/sandboxes"))
            .header("x-api-key", api_key)
            .json(&json!({ "templateID": "base", "cpuCount": 2 }))
            .send()
            .await
            .expect("multi cpu create")
            .json()
            .await
            .expect("multi cpu json");
        assert_eq!(multi["node"], "vm-c", "{multi}");
        vm_hits.lock().clear();

        // 4. Create real wasm sandbox via `ControlPlane` (`wasm-only` -> lands on `wasm-a`
        //    which has capacity 4 > `wasm-b`'s capacity 2).
        let created_resp = client
            .post(format!("{cp_base}/sandboxes"))
            .header("x-api-key", api_key)
            .json(&json!({
                "templateID": "wasm-only",
                "timeout": 300,
                "autoResume": { "enabled": true },
            }))
            .send()
            .await
            .expect("create wasm via cp");
        assert_eq!(created_resp.status().as_u16(), 201);
        let created: Value = created_resp.json().await.expect("created json");
        let sbx_id = created["sandboxID"]
            .as_str()
            .expect("sandboxID")
            .to_string();

        let rec = store
            .sandbox(&sbx_id)
            .await
            .expect("store sandbox")
            .expect("record exists");
        assert!(
            rec.wasm,
            "wasm sandbox must advertise wasm=true in cluster store"
        );
        assert_eq!(rec.node_id, "wasm-a");

        let exec_cp = |cmd: &str| {
            let req = client
                .post(format!("{cp_base}/sandboxes/{sbx_id}/exec"))
                .header("x-api-key", api_key)
                .json(&json!({ "cmd": cmd, "timeout_secs": 20 }));
            async move {
                let v: Value = req.send().await.expect("exec").json().await.expect("json");
                assert_eq!(v["exit_code"].as_i64(), Some(0), "{v}");
                v["stdout"].as_str().unwrap_or_default().trim().to_string()
            }
        };
        assert_eq!(
            exec_cp("echo cluster-failover-ok > /tmp/cp.txt && echo ok").await,
            "ok"
        );

        // Start a persistent HTTP responder on port 8080 inside the wasm guest.
        assert_eq!(
            exec_cp(
                "setsid sh -c 'while true; do printf \"HTTP/1.1 200 OK\\r\\nContent-Length: 16\\r\\nConnection: close\\r\\n\\r\\nwasm-cp-proxy-ok\" | nc -l -p 8080; done' </dev/null >/dev/null 2>&1 & echo ok"
            )
            .await,
            "ok"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 5. Pause into shared store and simulate `wasm-a` leaving the cluster.
        //    `vm-c` still has 64 free slots vs `wasm-b`'s 2, yet `ControlPlane` MUST
        //    resume strictly on `wasm-b` and never touch `vm-c`!
        let pause = client
            .post(format!("{cp_base}/sandboxes/{sbx_id}/pause"))
            .header("x-api-key", api_key)
            .send()
            .await
            .expect("pause");
        assert_eq!(pause.status().as_u16(), 204);
        store.remove_node("wasm-a").await.expect("remove wasm-a");

        let resume = client
            .post(format!("{cp_base}/sandboxes/{sbx_id}/resume"))
            .header("x-api-key", api_key)
            .send()
            .await
            .expect("resume via cp");
        assert_eq!(resume.status().as_u16(), 201);
        assert!(
            vm_hits.lock().is_empty(),
            "VM node must never receive wasm resume: {:?}",
            vm_hits.lock()
        );
        let rec_b = store.sandbox(&sbx_id).await.unwrap().unwrap();
        assert_eq!(rec_b.node_id, "wasm-b");
        assert_eq!(exec_cp("cat /tmp/cp.txt").await, "cluster-failover-ok");

        // 6. Pause again on `wasm-b`, remove `wasm-b` and rejoin `wasm-a`, then hit
        //    the CLUSTER sandbox proxy -> `ProxyResolver` routes strictly to `wasm-a`
        //    (never `vm-c`), transparently auto-resumes the wasm sandbox, and serves
        //    port 8080!
        let pause2 = client
            .post(format!("{cp_base}/sandboxes/{sbx_id}/pause"))
            .header("x-api-key", api_key)
            .send()
            .await
            .expect("pause 2");
        assert_eq!(pause2.status().as_u16(), 204);
        store.remove_node("wasm-b").await.expect("remove wasm-b");
        state_a
            .node
            .as_ref()
            .unwrap()
            .announce(0)
            .await
            .expect("rejoin wasm-a");
        tokio::time::sleep(Duration::from_millis(80)).await;

        let proxied = client
            .get(format!("http://{cp_proxy_addr}/"))
            .header("Host", format!("8080-{sbx_id}.local"))
            .send()
            .await
            .expect("cluster proxy autoResume");
        assert_eq!(proxied.status().as_u16(), 200);
        assert_eq!(proxied.text().await.expect("body"), "wasm-cp-proxy-ok");
        assert!(
            vm_hits.lock().is_empty(),
            "VM node must never receive wasm proxy autoResume: {:?}",
            vm_hits.lock()
        );
        let rec_a = store.sandbox(&sbx_id).await.unwrap().unwrap();
        assert_eq!(rec_a.node_id, "wasm-a");
        assert!(!rec_a.paused);

        let _ = client
            .delete(format!("{cp_base}/sandboxes/{sbx_id}"))
            .header("x-api-key", api_key)
            .send()
            .await;
        let _ = (state_a, state_b);
        vm_server.abort();
        let _ = cp_tx.send(());
        let _ = cp_proxy_tx.send(());
        let _ = stop_a.send(());
        let _ = pstop_a.send(());
        let _ = stop_b.send(());
        let _ = pstop_b.send(());
    }
}
