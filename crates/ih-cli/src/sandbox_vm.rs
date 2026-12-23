//! Client for the VM sandbox API. Host confinement remains `ih sandbox run`.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use reqwest::{Client, Method, Url};
use serde_json::{json, Value};

#[path = "sandbox_vm_login.rs"]
mod login;
#[path = "sandbox_vm_mcp.rs"]
mod mcp;
#[path = "sandbox_vm_mcp_http.rs"]
mod mcp_http;
#[path = "sandbox_vm_udp.rs"]
mod udp;

/// Connection and operation for a remote VM sandbox.
#[derive(Debug, Args)]
pub struct VmArgs {
    /// Sandbox API URL; defaults to IH2_SANDBOX_URL or http://127.0.0.1:3980
    #[arg(long, global = true)]
    pub endpoint: Option<String>,
    /// Additional PEM root certificate for the sandbox API
    #[arg(long, global = true)]
    pub api_ca_cert: Option<std::path::PathBuf>,
    /// HTTP deadline in seconds, including guest command execution
    #[arg(long, global = true, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..))]
    pub request_timeout: u64,
    #[command(subcommand)]
    pub command: VmCommand,
}

fn parse_owner_label(value: &str) -> std::result::Result<String, String> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("principal ID must be a bounded opaque ASCII label".into());
    }
    Ok(value.to_owned())
}

/// What to do with a compose project.
#[derive(Debug, Subcommand)]
pub enum ComposeCommand {
    /// Start every service, dependencies first, and print their sandbox IDs
    Up {
        /// Sandbox lifetime in seconds
        #[arg(long, default_value_t = 86400, value_parser = clap::value_parser!(u64).range(1..))]
        lifetime: u64,
        /// Seconds to wait for each image to be pulled or built
        #[arg(long, default_value_t = 1800, value_parser = clap::value_parser!(u64).range(1..))]
        build_wait: u64,
        /// Processors of its own, for every service
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        cpus: Option<u32>,
        /// Memory of its own, in MiB, for every service
        #[arg(long, value_parser = clap::value_parser!(u64).range(256..))]
        memory_mb: Option<u64>,
        #[command(flatten)]
        registry: RegistryArgs,
    },
    /// Delete every sandbox of the project; nothing to delete is success
    Down,
    /// Print the tail of each service's command output (`/tmp/ih-compose.log`)
    Logs {
        /// Only this service
        service: Option<String>,
        /// Lines to show from the end of each log
        #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u32).range(1..=5000))]
        tail: u32,
    },
}

/// VM sandbox lifecycle commands. Responses are JSON for shell automation.
#[derive(Debug, Subcommand)]
pub enum VmCommand {
    /// How long the caller's sandboxes ran, and with how much, in a window
    Usage {
        /// RFC 3339 or milliseconds; a day before --to unless given
        #[arg(long)]
        from: Option<String>,
        /// RFC 3339 or milliseconds; now unless given
        #[arg(long)]
        to: Option<String>,
        #[arg(long, value_enum, default_value_t = UsageBy::Sandbox)]
        by: UsageBy,
    },
    /// Administrator discovery of uncertain registrations on a node
    PendingRegistrations {
        #[arg(long)]
        node_id: String,
        /// Cursor from the preceding page
        #[arg(long)]
        after: Option<String>,
    },
    /// Administrator recovery of a preserved guest with uncertain registration
    ReconcileRegistration {
        id: String,
        /// Registered node retaining the preserved running guest
        #[arg(long)]
        node_id: String,
    },
    /// Administrator-only adoption of an existing ownerless VM
    AdoptOwner {
        id: String,
        #[arg(long, value_parser = parse_owner_label)]
        principal_id: String,
    },

    /// Manage owner-only public TCP/UDP reservations
    PublicPorts {
        #[command(subcommand)]
        command: PublicPortCommand,
    },
    /// Manage owner-bound browser sharing grants
    WebSharing {
        #[command(subcommand)]
        command: WebSharingCommand,
    },
    /// Forward loopback UDP peers to isolated guest UDP sessions
    Udp {
        id: String,
        /// Select IPv6 guest loopback (::1), without IPv4 fallback
        #[arg(long)]
        guest_ipv6: bool,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: std::net::SocketAddr,
        #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u32).range(1..=1024))]
        max_peers: u32,
    },
    /// Sign in through the control plane's single sign-on and keep the session
    Login {
        /// Seconds to wait for the browser sign-in
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(10..=3600))]
        wait: u64,
        /// Print the sign-in URL without opening a browser
        #[arg(long)]
        no_browser: bool,
    },
    /// Forget this endpoint's sign-on session
    Logout,
    /// Manage persistent volumes through the node or control-plane API
    Volume {
        #[command(subcommand)]
        command: VolumeCommand,
    },
    /// Manage block disks, each attached to one VM at a time, on a node
    Disk {
        #[command(subcommand)]
        command: DiskCommand,
    },
    /// Join sandboxes on one node to each other, like `docker network`: no
    /// cluster or control plane needed, since both ends are on this node
    Network {
        #[command(subcommand)]
        command: NetworkCommand,
    },
    /// Manage machines: long-lived VMs that boot from their own disk
    Machine {
        #[command(subcommand)]
        command: MachineCommand,
    },
    /// Serve remote sandbox lifecycle tools using the MCP stdio protocol
    Mcp {
        /// Operator-selected envd endpoint for binary file tools
        #[arg(long)]
        envd_endpoint: Option<String>,
        /// Proxy domain appended to the sandbox's envd host label
        #[arg(long, requires = "envd_endpoint")]
        envd_domain: Option<String>,
    },
    /// Serve authenticated MCP HTTP on loopback for an operator TLS proxy
    McpHttp {
        #[arg(long, default_value = "127.0.0.1:3985")]
        listen: std::net::SocketAddr,
        /// Exact browser origins allowed to access this endpoint
        #[arg(long)]
        allow_origin: Vec<String>,
        /// Operator-selected envd endpoint for bounded binary file tools
        #[arg(long)]
        envd_endpoint: Option<String>,
        #[arg(long, requires = "envd_endpoint")]
        envd_domain: Option<String>,
        /// Additional PEM trust root for the operator's envd HTTPS route
        #[arg(long, requires = "envd_endpoint")]
        envd_ca_cert: Option<std::path::PathBuf>,
    },
    /// Measure creation through a verified guest command, with bounded concurrency
    Benchmark {
        #[arg(long, default_value = "base")]
        template: String,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=10000))]
        samples: u32,
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=1000))]
        concurrency: u32,
        /// Description of the hardware, virtualization and template configuration
        #[arg(long)]
        environment: String,
        /// Fail if successful samples' P99 ready time exceeds this deadline
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        max_p99_ready_ms: Option<u64>,
        /// Refuse a run unless the server confirms a prepared snapshot template
        #[arg(long)]
        require_snapshot: bool,
    },
    /// Create a VM from a prepared template
    Create {
        /// Persist a human-readable label for named stdio connections
        #[arg(long, value_parser = sandbox_name)]
        name: Option<String>,
        #[arg(long, default_value = "base")]
        template: String,
        /// Sandbox lifetime in seconds
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
        lifetime: u64,
        /// Attach a disk, held by this VM until it ends: NAME:/guest/path
        #[arg(long, value_parser = disk_mount)]
        disk: Option<(String, String)>,
        /// Checkpoint it every this many seconds without being asked, memory
        /// included, each replacing the last; roll back with
        /// `checkpoint restore ID auto`. At least 60
        #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(60..))]
        auto_checkpoint: Option<u64>,
        /// Processors of its own, where the template's are not wanted; it
        /// boots rather than being restored
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        cpus: Option<u32>,
        /// Memory of its own, in MiB
        #[arg(long, value_parser = clap::value_parser!(u64).range(256..))]
        memory_mb: Option<u64>,
    },
    /// Build a template from a Dockerfile, as `docker build` would: the node
    /// pulls the FROM image, runs the steps in a VM, and keeps the result as
    /// the template TAG, which `run --template TAG` then runs
    Build {
        /// The directory holding the Dockerfile and the files it copies
        #[arg(default_value = ".")]
        context: std::path::PathBuf,
        /// The template's name
        #[arg(short = 't', long = "tag", value_name = "NAME")]
        tag: String,
        /// The Dockerfile, when it is not CONTEXT/Dockerfile
        #[arg(short = 'f', long = "file")]
        file: Option<std::path::PathBuf>,
        /// A value for an ARG: NAME=VALUE
        #[arg(long = "build-arg", value_name = "NAME=VALUE")]
        build_arg: Vec<String>,
        /// Run every step again, ignoring the node's cache of an identical build
        #[arg(long)]
        no_cache: bool,
        /// Processors of its own
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        cpus: Option<u32>,
        /// Memory of its own, in MiB
        #[arg(long, value_parser = clap::value_parser!(u64).range(256..))]
        memory_mb: Option<u64>,
        /// Seconds to wait for the build
        #[arg(long, default_value_t = 1800, value_parser = clap::value_parser!(u64).range(1..))]
        build_wait: u64,
        #[command(flatten)]
        registry: RegistryArgs,
    },
    /// Run a container image in a VM of its own, as `docker run` would:
    /// pull it into a template (once), create a sandbox, run the image's
    /// ENTRYPOINT and CMD (or COMMAND after the ENTRYPOINT), print its
    /// output, delete the sandbox and exit with the command's code
    #[command(disable_version_flag = true)]
    Run {
        /// An image: `[registry/]repository[:tag|@digest]`; with `--template`,
        /// the name of a template instead
        image: String,
        /// IMAGE names a template (from `build`, or one the node has), not
        /// an image to pull
        #[arg(long)]
        template: bool,
        /// A variable for the command: NAME=VALUE
        #[arg(short = 'e', long = "env", value_name = "NAME=VALUE")]
        env: Vec<String>,
        /// Keep the sandbox afterwards and print its ID on stderr
        #[arg(long)]
        keep: bool,
        /// Send this command's standard input to the command, like `docker run -i`
        /// (read to its end first; at most 256 KiB)
        #[arg(short = 'i', long = "stdin")]
        stdin: bool,
        /// Mount a named volume, like `docker run -v`: `NAME:/guest/path`. The
        /// volume is created if it does not exist and kept afterwards. A host
        /// directory is not a name, so it is refused
        #[arg(short = 'v', long = "volume", value_name = "NAME:/PATH", value_parser = disk_mount)]
        volume: Vec<(String, String)>,
        /// Join the private network of a compose project (its name), so the
        /// project's services resolve by their bare names. Needs a node in a
        /// cluster and a key with a principal; otherwise the run fails
        #[arg(long, value_name = "PROJECT")]
        network: Option<String>,
        /// Publish a container port, like `docker run -d -p`: `80`, `8080:80`,
        /// `53/udp`. The command then starts detached and the sandbox is kept
        /// (see --lifetime); the public port is printed. Needs a control plane
        /// with a native port range and a key with a principal.
        #[arg(short = 'p', long = "publish", value_name = "PORT")]
        publish: Vec<String>,
        /// With -p: seconds the detached sandbox lives
        #[arg(long, default_value_t = 3600, value_parser = clap::value_parser!(u64).range(1..))]
        lifetime: u64,
        /// Seconds the command may run
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
        timeout: u64,
        /// Seconds to wait for the image to be pulled and built
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..))]
        build_wait: u64,
        /// Processors of its own
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        cpus: Option<u32>,
        /// Memory of its own, in MiB
        #[arg(long, value_parser = clap::value_parser!(u64).range(256..))]
        memory_mb: Option<u64>,
        #[command(flatten)]
        registry: RegistryArgs,
        /// Replaces the image's CMD; the ENTRYPOINT, if it has one, stays
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Run the services of a compose file, each in a VM of its own, detached.
    /// v1 starts them in `depends_on` order and nothing more: no `ports`, no
    /// `volumes`, and the services cannot reach one another over a network
    Compose {
        /// The compose file
        #[arg(short = 'f', long = "file", default_value = "compose.yaml")]
        file: std::path::PathBuf,
        /// The project name; its sandboxes are `PROJECT-SERVICE`. Defaults to
        /// the compose file's directory
        #[arg(short = 'p', long = "project-name", value_name = "NAME")]
        project: Option<String>,
        #[command(subcommand)]
        command: ComposeCommand,
    },
    /// Assign or inspect a reserved alias for an existing VM
    Alias {
        #[command(subcommand)]
        command: AliasCommand,
    },
    /// List VM sandboxes
    List,
    /// Inspect a VM sandbox
    Inspect { id: String },
    /// Run a program inside a VM; prints its streams and exits with its code
    Exec {
        id: String,
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
        timeout: u64,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// List a VM sandbox's commands, or show one with what it printed
    History { id: String, n: Option<u64> },
    /// List every process in a VM sandbox's guest, as ps does
    Ps {
        id: String,
        /// Kernel threads too
        #[arg(long)]
        all: bool,
    },
    /// Pause a VM to disk
    Pause { id: String },
    /// Stop a VM's vCPUs and keep its memory; the next request resumes it
    Standby { id: String },
    /// Resume a paused VM with a new lifetime
    Resume {
        id: String,
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
        lifetime: u64,
        /// Come back with this many vCPUs: booted, not restored, so what was
        /// in its memory is not kept
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=32))]
        cpus: Option<u32>,
        /// Come back with this much memory, booted as with --cpus
        #[arg(long, value_parser = clap::value_parser!(u64).range(256..=65536))]
        memory_mb: Option<u64>,
    },
    /// Reboot a running VM at another size: its disk, volumes, network and
    /// variables are kept, what was in its memory is not
    Resize {
        id: String,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=32))]
        cpus: Option<u32>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(256..=65536))]
        memory_mb: Option<u64>,
    },
    /// Fork a running VM, including memory
    Fork {
        id: String,
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=100))]
        count: u32,
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
        lifetime: u64,
        /// Forks of another size boot at it: the source's disk, volumes,
        /// network and variables, not its memory
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=32))]
        cpus: Option<u32>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(256..=65536))]
        memory_mb: Option<u64>,
    },
    /// Destroy a VM sandbox
    Delete { id: String },
    /// Connect stdin/stdout to a guest TCP port (for OpenSSH ProxyCommand)
    TcpStdio {
        #[arg(required_unless_present = "name", conflicts_with = "name")]
        id: Option<String>,
        /// Resolve an exact ih.name metadata label; duplicate names fail
        #[arg(long, conflicts_with = "id", value_parser = sandbox_name)]
        name: Option<String>,
        #[arg(long, default_value_t = 22, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Make a port on this machine reachable from inside a running VM:
    /// programs in the guest connect to its 127.0.0.1:PORT and reach TO here
    Reverse {
        id: String,
        /// The guest port its programs connect to
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Where each connection goes, from this machine
        #[arg(long)]
        to: String,
        /// Connections kept waiting for the guest, and so how many it can
        /// make at once without one being turned away
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..=32))]
        waiting: u32,
    },
    /// Forward a loopback TCP listener to a running VM's guest port
    Tcp {
        id: String,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Local listening address; only loopback addresses are accepted
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: std::net::SocketAddr,
        #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u32).range(1..=1024))]
        max_connections: u32,
    },
    /// Transfer binary files through the sandbox's authenticated envd endpoint
    Files {
        id: String,
        /// Reachable envd listener or sandbox proxy URL; use TLS remotely
        #[arg(long)]
        envd_endpoint: String,
        /// Virtual host for a sandbox proxy reached by IP or a shared hostname
        #[arg(long)]
        envd_host: Option<String>,
        #[command(subcommand)]
        command: VmFileCommand,
    },
    /// Save, list, restore, or delete a checkpoint belonging to a VM
    Checkpoint {
        #[command(subcommand)]
        command: CheckpointCommand,
    },
    /// Bind operator-managed DNS hostnames to a VM's guest port (cluster API)
    Domain {
        #[command(subcommand)]
        command: DomainCommand,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PublicPortProtocol {
    Tcp,
    Udp,
    Both,
}
impl PublicPortProtocol {
    fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Both => "both",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum PublicPortCommand {
    /// Reserve a public port for a guest destination; replay keeps the public port
    Expose {
        id: String,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        #[arg(long, value_enum, default_value = "tcp")]
        protocol: PublicPortProtocol,
    },
    /// List this creator's public reservations for the VM
    List { id: String },
    /// Remove the public reservation for a guest destination
    Remove {
        id: String,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
}

fn parse_sharing_revision(value: &str) -> std::result::Result<String, String> {
    if !uuid::Uuid::parse_str(value)
        .is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == value)
    {
        return Err("sharing revision must be a canonical UUIDv4".into());
    }
    Ok(value.into())
}
#[derive(Debug, Subcommand)]
pub enum WebSharingCommand {
    /// Read the current revision and complete grant list
    Show { id: String },
    /// Replace grants from a bounded JSON request file; retain it for exact retries
    Replace {
        id: String,
        #[arg(long)]
        request: std::path::PathBuf,
    },
    /// Revoke stored grants with an explicit revision (operator scopes are independent)
    Revoke {
        id: String,
        #[arg(long, value_parser = parse_sharing_revision)]
        expected_revision: Option<String>,
        #[arg(long, value_parser = parse_sharing_revision)]
        revision: String,
    },
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SharingRequest {
    expected_revision: Option<String>,
    revision: String,
    grants: Vec<SharingGrant>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SharingGrant {
    subject: String,
    expires_at: i64,
}
fn validate_sharing_request(bytes: &[u8]) -> Result<Value> {
    if bytes.len() > 65536 {
        bail!("sharing request exceeds 64 KiB");
    }
    let body: SharingRequest = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("invalid sharing request JSON"))?;
    parse_sharing_revision(&body.revision).map_err(anyhow::Error::msg)?;
    if let Some(expected) = &body.expected_revision {
        parse_sharing_revision(expected).map_err(anyhow::Error::msg)?;
    }
    if body.grants.len() > 256 {
        bail!("sharing allows at most 256 subjects");
    }
    let mut seen = std::collections::BTreeSet::new();
    for grant in &body.grants {
        if grant.subject.is_empty()
            || grant.subject.len() > 128
            || grant.expires_at <= 0
            || !grant
                .subject
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._@+-".contains(&b))
            || !seen.insert(&grant.subject)
        {
            bail!("invalid or duplicate sharing subject/expiry");
        }
    }
    Ok(
        json!({"expectedRevision":body.expected_revision,"revision":body.revision,
        "grants":body.grants.iter().map(|g|json!({"subject":g.subject,"expires_at":g.expires_at})).collect::<Vec<_>>()}),
    )
}
async fn web_sharing(api: &Api, command: WebSharingCommand) -> Result<Value> {
    match command {
        WebSharingCommand::Show { id } => {
            api.request_bounded(Method::GET, &["sandboxes", &id, "web-sharing"], None, 65536)
                .await
        }
        WebSharingCommand::Replace { id, request } => {
            use std::io::Read;
            let file = std::fs::File::open(&request).context("opening sharing request file")?;
            if !file.metadata()?.is_file() {
                bail!("sharing request must be a regular file");
            }
            let mut bytes = Vec::new();
            file.take(65537).read_to_end(&mut bytes)?;
            let body = validate_sharing_request(&bytes)?;
            api.request_bounded(
                Method::PUT,
                &["sandboxes", &id, "web-sharing"],
                Some(body),
                65536,
            )
            .await
        }
        WebSharingCommand::Revoke {
            id,
            expected_revision,
            revision,
        } => {
            let body = validate_sharing_request(&serde_json::to_vec(
                &json!({"expectedRevision":expected_revision,"revision":revision,"grants":[]}),
            )?)?;
            api.request_bounded(
                Method::PUT,
                &["sandboxes", &id, "web-sharing"],
                Some(body),
                65536,
            )
            .await
        }
    }
}

/// A machine's name, or its `vm-…` ID.
fn machine_name(value: &str) -> std::result::Result<String, String> {
    if value.is_empty()
        || value.len() > 63
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(
            "machine names and IDs require 1-63 ASCII letters, digits, underscores or hyphens"
                .into(),
        );
    }
    Ok(value.into())
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MachineRestart {
    /// Boot it again when its guest reboots or crashes
    Always,
    /// Leave it stopped
    Never,
}

#[derive(Debug, Subcommand)]
pub enum MachineCommand {
    /// Create a machine with its own persistent root disk
    Create {
        #[arg(value_parser = machine_name)]
        name: String,
        /// Template whose file tree becomes the root disk [default: base]
        #[arg(long, conflicts_with = "image")]
        template: Option<String>,
        /// Boot by firmware from this raw disk image in the node's image
        /// directory, in place of a template
        #[arg(long)]
        image: Option<String>,
        /// cloud-init user data for a machine from an image: a file holding
        /// a `#cloud-config` document or a script. The image's cloud-init
        /// reads it at first boot, with the machine's name as its hostname
        #[arg(long, value_name = "FILE", requires = "image")]
        user_data: Option<std::path::PathBuf>,
        /// Run the guest agent in a machine from an image, so that `exec`
        /// works in it. The node installs it through the image's cloud-init
        #[arg(long, requires = "image")]
        guest_agent: bool,
        /// A coding agent to install at first boot, for prompts: `claude`
        /// or `codex`. Give it again for both. Needs --guest-agent
        #[arg(long = "agent", value_name = "NAME", value_parser = ["claude", "codex"],
              requires = "guest_agent")]
        agents: Vec<String>,
        /// Install a desktop, 1280x800, and computer use on it. Needs
        /// --guest-agent
        #[arg(long, requires = "guest_agent")]
        desktop: bool,
        /// A desktop of this size instead, such as 1920x1080
        #[arg(
            long,
            value_name = "WxH",
            requires = "guest_agent",
            conflicts_with = "desktop"
        )]
        desktop_size: Option<String>,
        /// Processors, up to 32. A machine from an image has one unless told
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=32))]
        cpus: Option<u32>,
        #[arg(long, value_parser = clap::value_parser!(u64).range(128..=1_048_576))]
        memory_mb: Option<u64>,
        /// Root disk size; the image is sparse [default: 8, or the image's size]
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=2048))]
        disk_gib: Option<u64>,
        /// Mount a folder the node offers by name (its --share). `ro` makes
        /// it read-only. Windows nodes only
        #[arg(long = "share", value_name = "NAME=PATH[,ro]")]
        shares: Vec<String>,
        /// Share the host's GPUs with it, for code you trust. Windows nodes
        /// run with --share-gpus only
        #[arg(long)]
        gpu: bool,
        /// Control plane only: the node to place it on
        #[arg(long)]
        node: Option<String>,
        /// Do not start it again when the node's daemon starts
        #[arg(long)]
        no_autostart: bool,
        #[arg(long, value_enum, default_value = "always")]
        restart: MachineRestart,
        /// Create it stopped
        #[arg(long)]
        no_start: bool,
        /// Give it a NIC with the node's default egress policy
        #[arg(long)]
        network: bool,
        /// Give it a NIC; a host, address or CIDR it may reach (repeatable)
        #[arg(long = "allow-out")]
        allow_out: Vec<String>,
        /// Give it a NIC; an address or CIDR it may not reach (repeatable)
        #[arg(long = "deny-out")]
        deny_out: Vec<String>,
        /// Give it a NIC that reaches only what --allow-out names
        #[arg(long)]
        no_internet: bool,
    },
    /// List machines
    List,
    /// Inspect a machine
    Inspect {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Start a stopped machine
    Start {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Stop a machine, its filesystems synced first
    Stop {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Stop a machine and start it again
    Restart {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Give a stopped machine other processors, other memory or a larger disk
    Resize {
        #[arg(value_parser = machine_name)]
        name: String,
        #[arg(long)]
        cpus: Option<u32>,
        #[arg(long)]
        memory_mb: Option<u64>,
        /// A disk only grows
        #[arg(long)]
        disk_gib: Option<u64>,
    },
    /// Delete a stopped machine and its disk
    Delete {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Run a program inside a machine; prints its streams and exits with its code
    Exec {
        #[arg(value_parser = machine_name)]
        name: String,
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout: u64,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Start a command in a machine and leave it running; prints the run
    Run {
        #[arg(value_parser = machine_name)]
        name: String,
        /// The directory it starts in
        #[arg(long)]
        cwd: Option<String>,
        /// The guest user it runs as; root unless given
        #[arg(long)]
        user: Option<String>,
        /// Give the command this variable of your own environment
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// List a machine's runs, or show one with what it has printed
    Runs {
        #[arg(value_parser = machine_name)]
        name: String,
        id: Option<u64>,
    },
    /// Make a port on this machine reachable from inside its guest: programs
    /// there connect to 127.0.0.1:PORT and reach TO here
    Reverse {
        name: String,
        /// The guest port its programs connect to
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Where each connection goes, from this machine
        #[arg(long)]
        to: String,
        /// Connections kept waiting for the guest
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..=32))]
        waiting: u32,
    },
    /// List every process in a machine's guest, as ps does
    Ps {
        #[arg(value_parser = machine_name)]
        name: String,
        /// Kernel threads too
        #[arg(long)]
        all: bool,
    },
    /// Run a coding agent in a machine on a prompt; prints its events and
    /// exits with its code
    Prompt {
        #[arg(value_parser = machine_name)]
        name: String,
        /// claude, codex, or custom with --command
        #[arg(long)]
        provider: String,
        #[arg(long)]
        model: Option<String>,
        /// A session of the agent's to carry on from: an earlier prompt's
        /// `session`
        #[arg(long)]
        resume: Option<String>,
        /// Let the agent act without asking for approval
        #[arg(long)]
        unattended: bool,
        /// For --provider custom: a shell line that reads $IH_PROMPT
        #[arg(long)]
        command: Option<String>,
        /// The directory the agent works in
        #[arg(long)]
        cwd: Option<String>,
        /// The guest user it runs as; root unless given
        #[arg(long)]
        user: Option<String>,
        /// Give the agent this variable of your own environment: its key
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// Print the prompt as it was started and do not wait for it
        #[arg(long)]
        detach: bool,
        prompt: String,
    },
    /// A machine's desktop, and computer use on it
    Desktop {
        #[command(subcommand)]
        command: MachineDesktopCommand,
    },
    /// A coding agent talked to over many turns: steered, and moved from
    /// one agent to another
    Conversation {
        #[command(subcommand)]
        command: MachineConversationCommand,
    },
    /// Snapshots of a stopped machine's disk
    Snapshot {
        #[command(subcommand)]
        command: MachineSnapshotCommand,
    },
    /// Give a port of a machine's guest one of the node's, to connect to
    Publish {
        #[arg(value_parser = machine_name)]
        name: String,
        /// The port the guest listens on
        #[arg(value_parser = clap::value_parser!(u16).range(1..))]
        guest_port: u16,
        /// One of the node's ports, in the range it gives out; the node
        /// chooses unless given
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        host_port: Option<u16>,
        /// Route it through the node's sandbox proxy too, by name
        #[arg(long)]
        proxy: bool,
    },
    /// List a machine's published ports
    Ports {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Take a published port back, by the node's port
    Unpublish {
        #[arg(value_parser = machine_name)]
        name: String,
        #[arg(value_parser = clap::value_parser!(u16).range(1..))]
        host_port: u16,
    },
    /// Copy a local file into a machine, making the directories above it
    Upload {
        #[arg(value_parser = machine_name)]
        name: String,
        source: std::path::PathBuf,
        /// Where in the machine: an absolute path, the file's own name
        path: String,
        /// The guest user who owns it; root unless given
        #[arg(long)]
        user: Option<String>,
    },
    /// Copy a file out of a machine; refuses to overwrite, and `-` prints it
    Download {
        #[arg(value_parser = machine_name)]
        name: String,
        /// The file in the machine: an absolute path
        path: String,
        destination: std::path::PathBuf,
    },
    /// Print the end of a machine's serial console
    Console {
        #[arg(value_parser = machine_name)]
        name: String,
        /// Print this many of its last bytes exactly as the guest wrote them,
        /// in place of the summary
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1_048_576))]
        tail: Option<u32>,
    },
    /// Type text at a machine's serial console, followed by Enter
    Type {
        #[arg(value_parser = machine_name)]
        name: String,
        text: String,
        /// Do not send Enter after the text
        #[arg(long)]
        no_enter: bool,
    },
    /// Show what a machine's egress gateway allowed and refused since it booted
    Decisions {
        #[arg(value_parser = machine_name)]
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum DiskCommand {
    /// Create an ext4-formatted disk on the node
    Create {
        #[arg(value_parser = volume_name)]
        name: String,
        /// Size in MiB; the image is sparse
        #[arg(long, value_parser = clap::value_parser!(u64).range(16..=1_048_576))]
        size_mib: u64,
    },
    /// List disks and which VM holds each
    List,
    /// Inspect a disk
    Inspect {
        #[arg(value_parser = volume_name)]
        id: String,
    },
    /// Delete a disk no VM holds, and its contents
    Delete {
        #[arg(value_parser = volume_name)]
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum NetworkCommand {
    /// Create a network on this node
    Create { name: String },
    /// List this node's networks
    List,
    /// Inspect a network's members and their addresses
    Inspect { name: String },
    /// Remove a network (its members are not disconnected first; remove
    /// fails while any remain)
    Delete { name: String },
    /// Join a sandbox to a network under an alias; other members reach it
    /// by that alias, and only members of the same network can
    Connect {
        network: String,
        #[arg(long)]
        sandbox_id: String,
        #[arg(long)]
        alias: String,
    },
    /// Leave a network; the alias and address are freed at once
    Disconnect {
        network: String,
        #[arg(long)]
        sandbox_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum VolumeCommand {
    /// Create a volume directory using IH2_VOLUME_TOKEN
    Mkdir {
        #[arg(value_parser = volume_name)]
        id: String,
        #[arg(long)]
        path: String,
        /// Create missing parents and accept an existing directory
        #[arg(long)]
        force: bool,
    },
    /// List volume directory entries using IH2_VOLUME_TOKEN
    Ls {
        #[arg(value_parser = volume_name)]
        id: String,
        #[arg(long, default_value = "/")]
        path: String,
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=32))]
        depth: u32,
    },
    /// Inspect a volume path using IH2_VOLUME_TOKEN
    Stat {
        #[arg(value_parser = volume_name)]
        id: String,
        #[arg(long)]
        path: String,
    },
    /// Stream a volume file to a new local destination using IH2_VOLUME_TOKEN
    Download {
        #[arg(value_parser = volume_name)]
        id: String,
        destination: std::path::PathBuf,
        #[arg(long)]
        path: String,
    },
    /// Stream a file using IH2_VOLUME_TOKEN; atomic replacement is default
    Upload {
        #[arg(value_parser = volume_name)]
        id: String,
        source: std::path::PathBuf,
        #[arg(long)]
        path: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        in_place: bool,
        #[arg(long)]
        no_clobber: bool,
    },
    /// Create a named volume; returns its content bearer token
    Create {
        #[arg(value_parser = volume_name)]
        name: String,
    },
    /// List volumes visible through this endpoint
    List,
    /// Inspect a volume, including its content bearer token
    Inspect {
        #[arg(value_parser = volume_name)]
        id: String,
    },
    /// Rotate a volume's content token; prints it with the new token, and the old one stops working
    Rotate {
        #[arg(value_parser = volume_name)]
        id: String,
    },
    /// Delete a volume and its contents
    Delete {
        #[arg(value_parser = volume_name)]
        id: String,
    },
}

async fn browse_volume(
    api: &Api,
    id: &str,
    path: &str,
    depth: Option<u32>,
    create: Option<bool>,
) -> Result<Value> {
    if api.base.scheme() != "https"
        && !api.base.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
    {
        bail!("volume content requires HTTPS or loopback HTTP");
    }
    let token = std::env::var("IH2_VOLUME_TOKEN").context("IH2_VOLUME_TOKEN is required")?;
    if token.is_empty() {
        bail!("IH2_VOLUME_TOKEN is required");
    }
    let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| anyhow::anyhow!("invalid volume bearer token"))?;
    bearer.set_sensitive(true);
    let mut url = api.url(&[
        "volumecontent",
        id,
        if depth.is_some() || create.is_some() {
            "dir"
        } else {
            "path"
        },
    ])?;
    url.query_pairs_mut().append_pair("path", path);
    if let Some(depth) = depth {
        url.query_pairs_mut()
            .append_pair("depth", &depth.to_string());
    }
    if let Some(force) = create {
        url.query_pairs_mut()
            .append_pair("force", if force { "true" } else { "false" });
    }
    let mut response = api
        .client
        .request(
            if create.is_some() {
                Method::POST
            } else {
                Method::GET
            },
            url,
        )
        .header(reqwest::header::AUTHORIZATION, bearer)
        .send()
        .await
        .context("volume browse request failed")?;
    let expected = if create.is_some() {
        reqwest::StatusCode::CREATED
    } else {
        reqwest::StatusCode::OK
    };
    if response.status() != expected {
        bail!("volume path operation returned {}", response.status());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > (1024 * 1024usize).saturating_sub(bytes.len()) {
            bail!("volume browse response exceeds byte limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).context("invalid volume browse response")
}

async fn upload_volume(
    api: &Api,
    id: &str,
    source: std::path::PathBuf,
    path: &str,
    force: bool,
    in_place: bool,
    no_clobber: bool,
) -> Result<Value> {
    if api.base.scheme() != "https"
        && !api.base.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
    {
        bail!("volume content requires HTTPS or loopback HTTP");
    }
    let token = std::env::var("IH2_VOLUME_TOKEN").context("IH2_VOLUME_TOKEN is required")?;
    if token.is_empty() {
        bail!("IH2_VOLUME_TOKEN is required");
    }
    let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| anyhow::anyhow!("invalid volume bearer token"))?;
    bearer.set_sensitive(true);
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    // A FIFO must not wait for a writer before we can reject its file type.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options
        .open(source)
        .await
        .context("could not open volume upload source")?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() || metadata.len() > 4 * 1024 * 1024 * 1024 {
        bail!("volume upload source must be a regular file of at most 4 GiB");
    }
    let mut url = api.url(&["volumecontent", id, "file"])?;
    url.query_pairs_mut()
        .append_pair("path", path)
        .append_pair("force", if force { "true" } else { "false" })
        .append_pair("atomic", if in_place { "false" } else { "true" })
        .append_pair("overwrite", if no_clobber { "false" } else { "true" });
    let mut response = api
        .client
        .put(url)
        .header(reqwest::header::AUTHORIZATION, bearer)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::CONTENT_LENGTH, metadata.len())
        .body(reqwest::Body::from(file))
        .send()
        .await
        .context("volume upload request failed")?;
    if response.status() != reqwest::StatusCode::CREATED {
        bail!("volume upload returned {}", response.status());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > 65536usize.saturating_sub(bytes.len()) {
            bail!("volume upload response exceeds byte limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    let result: Value = serde_json::from_slice(&bytes).context("invalid volume upload response")?;
    if result["size"].as_u64() != Some(metadata.len()) {
        bail!("volume upload size differs");
    }
    Ok(result)
}

async fn download_volume(
    api: &Api,
    id: &str,
    destination: std::path::PathBuf,
    path: &str,
) -> Result<Value> {
    use tokio::io::AsyncWriteExt;
    if api.base.scheme() != "https"
        && !api.base.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
    {
        bail!("volume content requires HTTPS or loopback HTTP");
    }
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => bail!("volume download destination already exists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let token = std::env::var("IH2_VOLUME_TOKEN").context("IH2_VOLUME_TOKEN is required")?;
    if token.is_empty() {
        bail!("IH2_VOLUME_TOKEN is required");
    }
    let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| anyhow::anyhow!("invalid volume bearer token"))?;
    bearer.set_sensitive(true);
    let mut url = api.url(&["volumecontent", id, "file"])?;
    url.query_pairs_mut().append_pair("path", path);
    let mut response = api
        .client
        .get(url)
        .header(reqwest::header::AUTHORIZATION, bearer)
        .send()
        .await
        .context("volume download request failed")?;
    if response.status() != reqwest::StatusCode::OK {
        bail!("volume download returned {}", response.status());
    }
    const LIMIT: u64 = 4 * 1024 * 1024 * 1024;
    if response.content_length().is_some_and(|size| size > LIMIT) {
        bail!("volume download exceeds 4 GiB");
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let temporary =
        tempfile::NamedTempFile::new_in(parent).context("could not stage volume download")?;
    let mut file = tokio::fs::File::from_std(temporary.reopen()?);
    let mut size = 0u64;
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() as u64 > LIMIT - size {
            bail!("volume download exceeds 4 GiB");
        }
        file.write_all(&chunk).await?;
        size += chunk.len() as u64;
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    temporary
        .persist_noclobber(&destination)
        .map_err(|error| error.error)
        .context("could not publish volume download without replacing destination")?;
    Ok(json!({"path":destination,"size":size}))
}

/// `NAME:/guest/path`, for `vm create --disk`.
fn disk_mount(value: &str) -> std::result::Result<(String, String), String> {
    let (name, path) = value
        .split_once(':')
        .ok_or_else(|| "expected NAME:/guest/path".to_string())?;
    if !path.starts_with('/') {
        return Err("the guest path must be absolute".into());
    }
    Ok((volume_name(name)?, path.to_string()))
}

fn volume_name(value: &str) -> std::result::Result<String, String> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(
            "volume names and IDs require 1-64 ASCII letters, digits, underscores or hyphens"
                .into(),
        );
    }
    Ok(value.into())
}

#[derive(Debug, Subcommand)]
pub enum AliasCommand {
    /// Reserve a name for an existing sandbox; ownership conflicts are refused
    Bind {
        id: String,
        #[arg(value_parser = sandbox_name)]
        name: String,
    },
    /// Inspect authoritative reserved ownership without metadata fallback
    Inspect {
        #[arg(value_parser = sandbox_name)]
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum DomainCommand {
    /// Claim a hostname or change its port; configure DNS and TLS separately
    Bind {
        id: String,
        domain: String,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Expiry returned by domain challenge after publishing its TXT record
        #[arg(long)]
        challenge_expires_at: Option<u64>,
    },
    /// Obtain a short-lived DNS ownership TXT challenge
    Challenge { id: String, domain: String },
    /// List a VM's hostname bindings
    List { id: String },
    /// Release a hostname owned by this VM
    Unbind { id: String, domain: String },
}

/// File bytes travel through envd, without shell interpretation.
#[derive(Debug, Subcommand)]
pub enum VmFileCommand {
    Upload {
        source: std::path::PathBuf,
        path: String,
    },
    /// Download atomically; refuses to overwrite an existing destination
    Download {
        path: String,
        destination: std::path::PathBuf,
    },
}

/// In-place checkpoints preserve the VM's identity on restore.
#[derive(Debug, Subcommand)]
pub enum CheckpointCommand {
    Save {
        id: String,
        name: String,
    },
    List {
        id: String,
    },
    Restore {
        id: String,
        name: String,
    },
    Delete {
        id: String,
        name: String,
    },
    /// List a directory in a checkpoint, without touching the sandbox
    Ls {
        id: String,
        name: String,
        #[arg(default_value = "/")]
        path: String,
    },
    /// Print a file from a checkpoint, without touching the sandbox
    Cat {
        id: String,
        name: String,
        path: String,
    },
}

#[derive(Clone)]
pub(crate) struct Api {
    client: Client,
    tcp_client: Client,
    base: Url,
}

impl Api {
    fn new(endpoint: &str, timeout: u64, key: Option<String>) -> Result<Self> {
        Self::with_ca(endpoint, timeout, key, None)
    }

    pub(crate) fn with_ca(
        endpoint: &str,
        timeout: u64,
        key: Option<String>,
        ca: Option<&std::path::Path>,
    ) -> Result<Self> {
        Self::with_credentials(endpoint, timeout, key, None, ca)
    }

    /// As [`Self::with_ca`], sending `session` as a bearer token when there
    /// is no key.
    pub(crate) fn with_credentials(
        endpoint: &str,
        timeout: u64,
        key: Option<String>,
        session: Option<String>,
        ca: Option<&std::path::Path>,
    ) -> Result<Self> {
        let base = Url::parse(endpoint).context("invalid sandbox endpoint")?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            bail!("sandbox endpoint must be an HTTP(S) URL without credentials, query or fragment");
        }
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(key) = key.filter(|k| !k.is_empty()) {
            let mut value = reqwest::header::HeaderValue::from_str(&key)
                .map_err(|_| anyhow::anyhow!("IH2_API_KEY is not a valid HTTP header value"))?;
            value.set_sensitive(true);
            headers.insert("x-api-key", value);
        } else if let Some(session) = session.filter(|s| !s.is_empty()) {
            let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {session}"))
                .map_err(|_| anyhow::anyhow!("the stored session is not a valid header value"))?;
            value.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        let ca_pem = ca
            .map(|path| std::fs::read(path).context("could not read API CA certificate"))
            .transpose()?;
        let builder = || -> Result<reqwest::ClientBuilder> {
            Ok(ih2_tls::http_client(ca_pem.as_deref())
                .map_err(|e| anyhow::anyhow!("invalid API CA certificate: {e}"))?
                .default_headers(headers.clone())
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(timeout)))
        };
        let client = builder()?.build()?;
        let tcp_client = builder()?.http1_only().build()?;
        Ok(Self {
            client,
            tcp_client,
            base,
        })
    }

    fn url(&self, path: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid endpoint"))?;
            segments.pop_if_empty();
            for segment in path {
                // Dot segments are special to URLs; don't silently change the route.
                if segment.is_empty() || matches!(*segment, "." | "..") {
                    bail!("sandbox IDs and checkpoint names must not be empty or dot segments");
                }
                segments.push(segment);
            }
        }
        Ok(url)
    }

    async fn tcp(&self, id: &str, port: u16) -> Result<reqwest::Upgraded> {
        self.port_tunnel(id, port, false, false).await
    }

    async fn port_tunnel(
        &self,
        id: &str,
        port: u16,
        udp: bool,
        ipv6: bool,
    ) -> Result<reqwest::Upgraded> {
        let (protocol, kind) = if ipv6 {
            ("ih2-udp6/1", "udp6")
        } else if udp {
            ("ih2-udp/1", "udp")
        } else {
            ("ih2-tcp/1", "tcp")
        };
        let port = port.to_string();
        self.upgrade(&["sandboxes", id, "ports", &port, kind], protocol)
            .await
    }

    /// A connection waiting for a program in the guest to connect to its
    /// `port`, carried here once one does. `owner` is the path of what runs
    /// it: `sandboxes/ID` or `machines/NAME`.
    async fn reverse_at(&self, owner: &[String], port: u16) -> Result<reqwest::Upgraded> {
        let port = port.to_string();
        let mut path: Vec<&str> = owner.iter().map(String::as_str).collect();
        path.extend(["ports", port.as_str(), "reverse"]);
        self.upgrade(&path, "ih2-reverse/1").await
    }

    /// Start a program in `machine`; its streams, as `ih2-exec/1` frames.
    pub(crate) async fn exec_stream(
        &self,
        machine: &str,
        what: &Value,
    ) -> Result<reqwest::Upgraded> {
        const PROTOCOL: &str = "ih2-exec/1";
        let response = self
            .tcp_client
            .post(self.url(&["machines", machine, "exec", "stream"])?)
            .version(reqwest::Version::HTTP_11)
            .header("connection", "upgrade")
            .header("upgrade", PROTOCOL)
            .json(what)
            .send()
            .await
            .context("could not reach the sandbox API")?;
        let status = response.status();
        if status != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            let body = response.text().await.unwrap_or_default();
            let why = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["message"].as_str().map(str::to_string))
                .unwrap_or(body);
            bail!("{status}: {}", why.trim());
        }
        if response
            .headers()
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            != Some(PROTOCOL)
        {
            bail!("the API answered with another protocol than {PROTOCOL}");
        }
        response.upgrade().await.context("the upgrade failed")
    }

    async fn upgrade(&self, path: &[&str], protocol: &str) -> Result<reqwest::Upgraded> {
        let response = self
            .tcp_client
            .get(self.url(path)?)
            .version(reqwest::Version::HTTP_11)
            .header("connection", "upgrade")
            .header("upgrade", protocol)
            .send()
            .await
            .context("TCP tunnel handshake failed")?;
        if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            bail!("TCP tunnel API returned {}", response.status());
        }
        if response
            .headers()
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            != Some(protocol)
        {
            bail!("TCP tunnel API selected an unsupported protocol");
        }
        response
            .upgrade()
            .await
            .context("TCP tunnel upgrade failed")
    }

    async fn resolve_name(&self, name: &str) -> Result<String> {
        sandbox_name(name).map_err(anyhow::Error::msg)?;
        let mut reserved = self
            .client
            .get(self.url(&["sandbox-names", name])?)
            .send()
            .await
            .context("reserved sandbox name lookup failed")?;
        let status = reserved.status();
        if status != reqwest::StatusCode::OK && status != reqwest::StatusCode::NOT_FOUND {
            bail!("reserved sandbox name lookup returned {status}");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = reserved
            .chunk()
            .await
            .context("reserved name response failed")?
        {
            if bytes.len() + chunk.len() > 65536 {
                bail!("reserved name response exceeds 65536 bytes");
            }
            bytes.extend_from_slice(&chunk);
        }
        if status == reqwest::StatusCode::OK {
            let record: Value =
                serde_json::from_slice(&bytes).context("invalid reserved name response")?;
            if record["name"].as_str() != Some(name) {
                bail!("reserved name response mismatches requested name");
            }
            let id = record["sandboxID"]
                .as_str()
                .context("reserved name missing sandboxID")?;
            self.url(&["sandboxes", id])?;
            return Ok(id.to_owned());
        }
        // Empty 404 is the older server's missing route. The new server
        // explicitly distinguishes unreserved names from deleted targets.
        if !bytes.is_empty() {
            let error: Value =
                serde_json::from_slice(&bytes).context("invalid reserved name error response")?;
            if error["message"].as_str() != Some("name is not reserved") {
                bail!("reserved sandbox name lookup returned {status}");
            }
        }
        // v1 listing includes all running and paused matches, without v2's
        // page limit. Refuse ambiguity instead of choosing a first page/row.
        let response = self
            .client
            .get(self.url(&["sandboxes"])?)
            .query(&[("metadata", format!("ih.name={name}"))])
            .send()
            .await
            .context("sandbox name lookup failed")?;
        if !response.status().is_success() {
            bail!("sandbox name lookup returned {}", response.status());
        }
        let records: Value = response
            .json()
            .await
            .context("invalid sandbox name lookup response")?;
        let records = records
            .as_array()
            .context("sandbox name lookup must return an array")?;
        let matches: Vec<_> = records
            .iter()
            .filter(|row| row["metadata"]["ih.name"].as_str() == Some(name))
            .collect();
        match matches.as_slice() {
            [] => bail!("no sandbox named {name:?}"),
            [record] => {
                let id = record["sandboxID"]
                    .as_str()
                    .context("named sandbox missing sandboxID")?;
                // Validate path handling before connecting to the selected ID.
                self.url(&["sandboxes", id])?;
                Ok(id.to_owned())
            }
            _ => bail!("sandbox name {name:?} is ambiguous; use a sandbox ID"),
        }
    }

    pub(crate) async fn request_bounded(
        &self,
        method: Method,
        path: &[&str],
        body: Option<Value>,
        limit: usize,
    ) -> Result<Value> {
        self.request_bounded_query(method, path, body, limit, &[])
            .await
    }
    async fn request_bounded_query(
        &self,
        method: Method,
        path: &[&str],
        body: Option<Value>,
        limit: usize,
        query: &[(&str, &str)],
    ) -> Result<Value> {
        let mut request = self
            .client
            .request(method.clone(), self.url(path)?)
            .query(query);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let mut response = request.send().await.context("sandbox API request failed")?;
        if !response.status().is_success() {
            // The body is deliberately not read or echoed here (it is untrusted).
            return Err(api_error(&method, path, response.status(), ""));
        }
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            bail!("sandbox response exceeds byte limit");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > limit.saturating_sub(bytes.len()) {
                bail!("sandbox response exceeds byte limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
            Ok(Value::Null)
        } else {
            serde_json::from_slice(&bytes).context("sandbox API returned invalid JSON")
        }
    }

    pub(crate) async fn request(
        &self,
        method: Method,
        path: &[&str],
        body: Option<Value>,
    ) -> Result<Value> {
        let mut request = self.client.request(method.clone(), self.url(path)?);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.context("sandbox API request failed")?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(api_error(&method, path, status, &body));
        }
        if body.trim().is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_str(&body).context("sandbox API returned invalid JSON")
        }
    }
}

/// The error for a non-success API reply. A reply with a body keeps the
/// long-standing `returned <status>: <body>` text; one with an empty body would
/// otherwise say only the status, so it names the method and path, and a 404
/// says the route may simply not exist on this daemon.
fn api_error(
    method: &Method,
    path: &[&str],
    status: reqwest::StatusCode,
    body: &str,
) -> anyhow::Error {
    if !body.trim().is_empty() {
        return anyhow::anyhow!("sandbox API returned {status}: {body}");
    }
    let route = format!("{method} /{}", path.join("/"));
    if status == reqwest::StatusCode::NOT_FOUND {
        anyhow::anyhow!(
            "sandbox API returned {status} for {route} with no message: the resource may not exist, or this daemon does not serve that route (reserved aliases, domains, usage and cluster routes need a control plane)"
        )
    } else {
        anyhow::anyhow!("sandbox API returned {status} for {route} with no message")
    }
}

/// What a command that returns no body prints instead: the API's own reply
/// when it has one, else a small confirmation object, so every success is JSON.
fn confirm(reply: Value, confirmation: Value) -> Value {
    if reply.is_null() {
        confirmation
    } else {
        reply
    }
}

/// `{"deleted": <id>, "kind": <kind>}`, the confirmation of every delete.
fn deleted(id: &str, kind: &str) -> Value {
    json!({"deleted": id, "kind": kind})
}

/// Resolve a disk argument that is a diskID or a name given to `disk create`.
/// A known ID wins; otherwise exactly one disk must carry that name.
async fn resolve_disk(api: &Api, given: &str) -> Result<String> {
    let listed = api
        .request_bounded(Method::GET, &["disks"], None, 1024 * 1024)
        .await?;
    pick_disk(&listed, given)
}

fn pick_disk(listed: &Value, given: &str) -> Result<String> {
    let rows = listed.as_array().map(Vec::as_slice).unwrap_or_default();
    if rows.iter().any(|row| row["diskID"].as_str() == Some(given)) {
        return Ok(given.to_owned());
    }
    let ids: Vec<&str> = rows
        .iter()
        .filter(|row| row["name"].as_str() == Some(given))
        .filter_map(|row| row["diskID"].as_str())
        .collect();
    match ids.as_slice() {
        [] => bail!("no disk with ID or name {given:?}"),
        [id] => Ok((*id).to_owned()),
        _ => bail!(
            "disk name {given:?} is ambiguous ({}); use a disk ID",
            ids.join(", ")
        ),
    }
}

/// Execute the operation. API errors fail; guest errors preserve their exit code.
/// A client for `endpoint` with the credentials `ih sandbox vm` would use:
/// IH2_API_KEY when it is set, else the session `login` kept.
pub(crate) fn api_for(endpoint: &str, timeout: u64, ca: Option<&std::path::Path>) -> Result<Api> {
    let key = std::env::var("IH2_API_KEY")
        .ok()
        .filter(|key| !key.is_empty());
    let session = if key.is_some() {
        None
    } else {
        login::stored_token(endpoint)
    };
    Api::with_credentials(endpoint, timeout, key, session, ca)
}

pub async fn run(args: VmArgs) -> Result<i32> {
    let endpoint = args
        .endpoint
        .or_else(|| std::env::var("IH2_SANDBOX_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:3980".into());
    let content_only = matches!(
        &args.command,
        VmCommand::Volume {
            command: VolumeCommand::Upload { .. }
                | VolumeCommand::Download { .. }
                | VolumeCommand::Ls { .. }
                | VolumeCommand::Stat { .. }
                | VolumeCommand::Mkdir { .. }
        }
    );
    // A key, when one is set; otherwise the session `login` kept.
    let key = if content_only {
        None
    } else {
        std::env::var("IH2_API_KEY")
            .ok()
            .filter(|key| !key.is_empty())
    };
    let session = if content_only || key.is_some() {
        None
    } else {
        login::stored_token(&endpoint)
    };
    let api = Api::with_credentials(
        &endpoint,
        args.request_timeout,
        key,
        session,
        args.api_ca_cert.as_deref(),
    )?;
    let value = match args.command {
        VmCommand::Usage { from, to, by } => {
            let by = match by {
                UsageBy::Sandbox => "sandbox",
                UsageBy::Team => "team",
                UsageBy::Template => "template",
                UsageBy::Owner => "owner",
            };
            let mut query = vec![("by", by)];
            if let Some(from) = from.as_deref() {
                query.push(("from", from));
            }
            if let Some(to) = to.as_deref() {
                query.push(("to", to));
            }
            api.request_bounded_query(Method::GET, &["usage"], None, 4 << 20, &query)
                .await?
        }
        VmCommand::PendingRegistrations { node_id, after } => {
            let query = after
                .as_deref()
                .map(|after| vec![("after", after)])
                .unwrap_or_default();
            api.request_bounded_query(
                Method::GET,
                &["cluster", "nodes", &node_id, "registrations", "pending"],
                None,
                16384,
                &query,
            )
            .await?
        }
        VmCommand::ReconcileRegistration { id, node_id } => {
            api.request_bounded(
                Method::POST,
                &[
                    "cluster",
                    "nodes",
                    &node_id,
                    "sandboxes",
                    &id,
                    "registration",
                    "reconcile",
                ],
                Some(json!({})),
                16384,
            )
            .await?
        }
        VmCommand::AdoptOwner { id, principal_id } => {
            api.request_bounded(
                Method::POST,
                &["sandboxes", &id, "owner"],
                Some(json!({"principalId":principal_id})),
                16384,
            )
            .await?
        }
        VmCommand::PublicPorts { command } => public_ports(&api, command).await?,
        VmCommand::WebSharing { command } => web_sharing(&api, command).await?,
        VmCommand::Udp {
            id,
            port,
            listen,
            max_peers,
            guest_ipv6,
        } => {
            udp::run(api, id, port, listen, max_peers, guest_ipv6).await?;
            return Ok(0);
        }
        VmCommand::Volume { command } => match command {
            VolumeCommand::Ls { id, path, depth } => {
                browse_volume(&api, &id, &path, Some(depth), None).await?
            }
            VolumeCommand::Stat { id, path } => browse_volume(&api, &id, &path, None, None).await?,
            VolumeCommand::Mkdir { id, path, force } => {
                browse_volume(&api, &id, &path, None, Some(force)).await?
            }
            VolumeCommand::Download {
                id,
                destination,
                path,
            } => download_volume(&api, &id, destination, &path).await?,
            VolumeCommand::Upload {
                id,
                source,
                path,
                force,
                in_place,
                no_clobber,
            } => upload_volume(&api, &id, source, &path, force, in_place, no_clobber).await?,
            VolumeCommand::Create { name } => {
                api.request_bounded(
                    Method::POST,
                    &["volumes"],
                    Some(json!({"name":name})),
                    65536,
                )
                .await?
            }
            VolumeCommand::List => {
                api.request_bounded(Method::GET, &["volumes"], None, 1024 * 1024)
                    .await?
            }
            VolumeCommand::Inspect { id } => {
                api.request_bounded(Method::GET, &["volumes", &id], None, 65536)
                    .await?
            }
            VolumeCommand::Rotate { id } => {
                api.request_bounded(Method::POST, &["volumes", &id, "token"], None, 65536)
                    .await?
            }
            VolumeCommand::Delete { id } => confirm(
                api.request_bounded(Method::DELETE, &["volumes", &id], None, 65536)
                    .await?,
                deleted(&id, "volume"),
            ),
        },
        VmCommand::Machine { command } => match command {
            MachineCommand::Create {
                name,
                template,
                image,
                user_data,
                guest_agent,
                agents,
                desktop,
                desktop_size,
                cpus,
                memory_mb,
                disk_gib,
                shares,
                gpu,
                node,
                no_autostart,
                restart,
                no_start,
                network,
                allow_out,
                deny_out,
                no_internet,
            } => {
                let mut body = json!({
                    "name": name,
                    "autostart": !no_autostart,
                    "restartPolicy": match restart {
                        MachineRestart::Always => "always",
                        MachineRestart::Never => "never",
                    },
                    "start": !no_start,
                });
                // One or the other; a template unless an image is named.
                match image {
                    Some(image) => body["image"] = json!(image),
                    None => {
                        body["templateID"] = json!(template.unwrap_or_else(|| "base".into()));
                    }
                }
                if let Some(path) = user_data {
                    let data = std::fs::read_to_string(&path)
                        .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
                    body["userData"] = json!(data);
                }
                if guest_agent {
                    body["guestAgent"] = json!(true);
                }
                if !agents.is_empty() {
                    body["agents"] = json!(agents);
                }
                if desktop {
                    body["desktop"] = json!(true);
                }
                if let Some(size) = desktop_size {
                    let (width, height) = size
                        .split_once('x')
                        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                        .with_context(|| format!("--desktop-size is WIDTHxHEIGHT, not {size:?}"))?;
                    body["desktop"] = json!({"width": width, "height": height});
                }
                if let Some(disk_gib) = disk_gib {
                    body["diskGiB"] = json!(disk_gib);
                }
                if let Some(cpus) = cpus {
                    body["cpuCount"] = json!(cpus);
                }
                if let Some(memory_mb) = memory_mb {
                    body["memoryMB"] = json!(memory_mb);
                }
                if !shares.is_empty() {
                    let shares: Result<Vec<Value>> = shares
                        .iter()
                        .map(|share| {
                            let (name, path) = share.split_once('=').with_context(|| {
                                format!("--share is NAME=PATH or NAME=PATH,ro, not {share:?}")
                            })?;
                            let read_only = path.ends_with(",ro");
                            let path = path.strip_suffix(",ro").unwrap_or(path);
                            Ok(json!({"name": name, "path": path, "readOnly": read_only}))
                        })
                        .collect();
                    body["shares"] = json!(shares?);
                }
                if gpu {
                    body["gpu"] = json!(true);
                }
                if let Some(node) = node {
                    body["nodeID"] = json!(node);
                }
                // Any network flag asks for a NIC; none leaves it without one.
                if network || no_internet || !allow_out.is_empty() || !deny_out.is_empty() {
                    let mut rules = json!({ "allowOut": allow_out, "denyOut": deny_out });
                    if no_internet {
                        rules["allowInternetAccess"] = json!(false);
                    }
                    body["network"] = rules;
                }
                api.request_bounded(Method::POST, &["machines"], Some(body), 65536)
                    .await?
            }
            MachineCommand::List => {
                api.request_bounded(Method::GET, &["machines"], None, 1024 * 1024)
                    .await?
            }
            MachineCommand::Inspect { name } => {
                api.request_bounded(Method::GET, &["machines", &name], None, 65536)
                    .await?
            }
            MachineCommand::Start { name } => {
                api.request_bounded(Method::POST, &["machines", &name, "start"], None, 65536)
                    .await?
            }
            MachineCommand::Stop { name } => {
                api.request_bounded(Method::POST, &["machines", &name, "stop"], None, 65536)
                    .await?
            }
            MachineCommand::Restart { name } => {
                api.request_bounded(Method::POST, &["machines", &name, "restart"], None, 65536)
                    .await?
            }
            MachineCommand::Resize {
                name,
                cpus,
                memory_mb,
                disk_gib,
            } => {
                let mut body = json!({});
                if let Some(cpus) = cpus {
                    body["cpuCount"] = json!(cpus);
                }
                if let Some(memory_mb) = memory_mb {
                    body["memoryMB"] = json!(memory_mb);
                }
                if let Some(disk_gib) = disk_gib {
                    body["diskGiB"] = json!(disk_gib);
                }
                if body == json!({}) {
                    bail!("give --cpus, --memory-mb or --disk-gib");
                }
                // The node's reason with a refusal: which size, and why.
                api.request(Method::PATCH, &["machines", &name], Some(body))
                    .await?
            }
            MachineCommand::Delete { name } => confirm(
                api.request_bounded(Method::DELETE, &["machines", &name], None, 65536)
                    .await?,
                deleted(&name, "machine"),
            ),
            MachineCommand::Decisions { name } => {
                api.request_bounded(
                    Method::GET,
                    &["machines", &name, "network", "decisions"],
                    None,
                    1024 * 1024,
                )
                .await?
            }
            MachineCommand::Exec {
                name,
                timeout,
                command,
            } => {
                if timeout >= args.request_timeout {
                    bail!("--request-timeout must exceed the guest command's --timeout");
                }
                let cmd = shell_exec(&command)?;
                let value = api
                    .request(
                        Method::POST,
                        &["machines", &name, "exec"],
                        Some(json!({"cmd": cmd, "timeout_secs": timeout})),
                    )
                    .await?;
                let stdout = value["stdout"]
                    .as_str()
                    .context("exec response missing stdout")?;
                let stderr = value["stderr"]
                    .as_str()
                    .context("exec response missing stderr")?;
                let code = exec_exit_code(&value, false)?;
                use std::io::Write;
                std::io::stdout().write_all(stdout.as_bytes())?;
                std::io::stderr().write_all(stderr.as_bytes())?;
                return Ok(code);
            }
            MachineCommand::Run {
                name,
                cwd,
                user,
                pass_env,
                command,
            } => {
                let mut body = json!({"cmd": shell_exec(&command)?});
                if let Some(cwd) = cwd {
                    body["cwd"] = json!(cwd);
                }
                if let Some(user) = user {
                    body["user"] = json!(user);
                }
                let env = passed_env(&pass_env)?;
                if !env.is_empty() {
                    body["env"] = Value::Object(env);
                }
                api.request(Method::POST, &["machines", &name, "runs"], Some(body))
                    .await?
            }
            MachineCommand::Reverse {
                name,
                port,
                to,
                waiting,
            } => {
                reverse_forward(api, vec!["machines".to_string(), name], port, to, waiting).await?;
                return Ok(0);
            }
            MachineCommand::Ps { name, all } => {
                api.request_bounded_query(
                    Method::GET,
                    &["machines", &name, "processes"],
                    None,
                    8 << 20,
                    &[("all", if all { "true" } else { "false" })],
                )
                .await?
            }
            MachineCommand::Runs { name, id } => match id {
                Some(id) => {
                    api.request_bounded_query(
                        Method::GET,
                        &["machines", &name, "runs", &id.to_string()],
                        None,
                        FOLLOW_LIMIT,
                        &[("stdout", "0"), ("stderr", "0")],
                    )
                    .await?
                }
                None => {
                    api.request_bounded(
                        Method::GET,
                        &["machines", &name, "runs"],
                        None,
                        1024 * 1024,
                    )
                    .await?
                }
            },
            MachineCommand::Prompt {
                name,
                provider,
                model,
                resume,
                unattended,
                command,
                cwd,
                user,
                pass_env,
                detach,
                prompt,
            } => {
                let mut body = json!({"provider": provider, "prompt": prompt});
                for (key, value) in [
                    ("model", model),
                    ("resume", resume),
                    ("command", command),
                    ("cwd", cwd),
                    ("user", user),
                ] {
                    if let Some(value) = value {
                        body[key] = json!(value);
                    }
                }
                if unattended {
                    body["unattended"] = json!(true);
                }
                let env = passed_env(&pass_env)?;
                if !env.is_empty() {
                    body["env"] = Value::Object(env);
                }
                let started = api
                    .request(Method::POST, &["machines", &name, "prompts"], Some(body))
                    .await?;
                if detach {
                    started
                } else {
                    let id = started["promptID"]
                        .as_u64()
                        .context("prompt response missing promptID")?
                        .to_string();
                    return follow_prompt(&api, &name, &id).await;
                }
            }
            MachineCommand::Type {
                name,
                text,
                no_enter,
            } => {
                let mut typed = text.into_bytes();
                if !no_enter {
                    typed.push(b'\n');
                }
                if typed.is_empty() || typed.len() > 4096 {
                    bail!("console input is 1 to 4096 bytes");
                }
                let response = api
                    .client
                    .post(api.url(&["machines", &name, "console"])?)
                    .body(typed)
                    .send()
                    .await
                    .context("sandbox API request failed")?;
                if !response.status().is_success() {
                    bail!("sandbox API returned {}", response.status());
                }
                return Ok(0);
            }
            MachineCommand::Desktop { command } => match command {
                MachineDesktopCommand::Show { name } => {
                    api.request(Method::GET, &["machines", &name, "desktop"], None)
                        .await?
                }
                MachineDesktopCommand::Screenshot { name, output } => {
                    let response = api
                        .client
                        .get(api.url(&["machines", &name, "desktop", "screenshot"])?)
                        .send()
                        .await
                        .context("sandbox API request failed")?;
                    let status = response.status();
                    if !status.is_success() {
                        let why = response.text().await.unwrap_or_default();
                        bail!("sandbox API returned {status}: {why}");
                    }
                    let png = response.bytes().await?;
                    std::fs::write(&output, &png)
                        .with_context(|| format!("writing {}", output.display()))?;
                    json!({"path": output.display().to_string(), "bytes": png.len()})
                }
                MachineDesktopCommand::Act { name, action } => {
                    let action: Value = serde_json::from_str(&action)
                        .context("an action is a JSON object, such as {\"action\":\"click\",\"x\":10,\"y\":20}")?;
                    api.request(
                        Method::POST,
                        &["machines", &name, "desktop", "actions"],
                        Some(action),
                    )
                    .await?
                }
            },
            MachineCommand::Conversation { command } => match command {
                MachineConversationCommand::Create {
                    name,
                    provider,
                    label,
                    model,
                    user,
                    cwd,
                    unattended,
                    from,
                } => {
                    let mut body = json!({"provider": provider});
                    for (key, value) in [
                        ("name", label),
                        ("model", model),
                        ("user", user),
                        ("cwd", cwd),
                        ("from", from),
                    ] {
                        if let Some(value) = value {
                            body[key] = json!(value);
                        }
                    }
                    if unattended {
                        body["unattended"] = json!(true);
                    }
                    api.request(
                        Method::POST,
                        &["machines", &name, "conversations"],
                        Some(body),
                    )
                    .await?
                }
                MachineConversationCommand::List { name } => {
                    api.request_bounded(
                        Method::GET,
                        &["machines", &name, "conversations"],
                        None,
                        1024 * 1024,
                    )
                    .await?
                }
                MachineConversationCommand::Show { name, conversation } => {
                    api.request_bounded(
                        Method::GET,
                        &["machines", &name, "conversations", &conversation],
                        None,
                        FOLLOW_LIMIT,
                    )
                    .await?
                }
                MachineConversationCommand::Say {
                    name,
                    conversation,
                    pass_env,
                    detach,
                    prompt,
                } => {
                    let mut body = json!({"prompt": prompt});
                    let env = passed_env(&pass_env)?;
                    if !env.is_empty() {
                        body["env"] = Value::Object(env);
                    }
                    let sent = api
                        .request(
                            Method::POST,
                            &[
                                "machines",
                                &name,
                                "conversations",
                                &conversation,
                                "messages",
                            ],
                            Some(body),
                        )
                        .await?;
                    // A message that steers a running turn is followed by
                    // whoever started that turn.
                    if detach || sent["steered"].as_bool() == Some(true) {
                        sent
                    } else {
                        let id = sent["promptID"]
                            .as_u64()
                            .context("message response missing promptID")?
                            .to_string();
                        return follow_prompt(&api, &name, &id).await;
                    }
                }
                MachineConversationCommand::Transcript { name, conversation } => {
                    api.request_bounded(
                        Method::GET,
                        &[
                            "machines",
                            &name,
                            "conversations",
                            &conversation,
                            "transcript",
                        ],
                        None,
                        FOLLOW_LIMIT,
                    )
                    .await?
                }
                MachineConversationCommand::Interrupt { name, conversation } => {
                    api.request(
                        Method::POST,
                        &[
                            "machines",
                            &name,
                            "conversations",
                            &conversation,
                            "interrupt",
                        ],
                        Some(json!({})),
                    )
                    .await?
                }
                MachineConversationCommand::Delete { name, conversation } => confirm(
                    api.request(
                        Method::DELETE,
                        &["machines", &name, "conversations", &conversation],
                        None,
                    )
                    .await?,
                    deleted(&conversation, "conversation"),
                ),
            },
            MachineCommand::Snapshot { command } => match command {
                MachineSnapshotCommand::Take { name, label } => {
                    let body = match label {
                        Some(label) => json!({"name": label}),
                        None => json!({}),
                    };
                    api.request(Method::POST, &["machines", &name, "snapshots"], Some(body))
                        .await?
                }
                MachineSnapshotCommand::List { name } => {
                    api.request_bounded(
                        Method::GET,
                        &["machines", &name, "snapshots"],
                        None,
                        1024 * 1024,
                    )
                    .await?
                }
                MachineSnapshotCommand::Restore { name, id } => {
                    api.request(
                        Method::POST,
                        &["machines", &name, "snapshots", &id, "restore"],
                        Some(json!({})),
                    )
                    .await?
                }
                MachineSnapshotCommand::Delete { name, id } => confirm(
                    api.request(Method::DELETE, &["machines", &name, "snapshots", &id], None)
                        .await?,
                    deleted(&id, "snapshot"),
                ),
                MachineSnapshotCommand::Ls {
                    name,
                    id,
                    path,
                    partition,
                } => {
                    let partition = partition.map(|p| p.to_string());
                    let mut query = vec![("path", path.as_str())];
                    if let Some(partition) = partition.as_deref() {
                        query.push(("partition", partition));
                    }
                    api.request_bounded_query(
                        Method::GET,
                        &["machines", &name, "snapshots", &id, "files"],
                        None,
                        8 << 20,
                        &query,
                    )
                    .await?
                }
                MachineSnapshotCommand::Cat {
                    name,
                    id,
                    path,
                    partition,
                } => {
                    let mut request = api
                        .client
                        .get(api.url(&["machines", &name, "snapshots", &id, "file"])?)
                        .query(&[("path", path.as_str())]);
                    if let Some(partition) = partition {
                        request = request.query(&[("partition", partition)]);
                    }
                    let response = request.send().await.context("sandbox API request failed")?;
                    let status = response.status();
                    if !status.is_success() {
                        let why = response.text().await.unwrap_or_default();
                        bail!("sandbox API returned {status}: {why}");
                    }
                    let bytes = response.bytes().await?;
                    use std::io::Write;
                    std::io::stdout().write_all(&bytes)?;
                    return Ok(0);
                }
                MachineSnapshotCommand::Download {
                    name,
                    id,
                    destination,
                } => {
                    download_disk(&api, &name, &id, &destination).await?;
                    return Ok(0);
                }
            },
            MachineCommand::Publish {
                name,
                guest_port,
                host_port,
                proxy,
            } => {
                let mut body = json!({"guestPort": guest_port});
                if let Some(host_port) = host_port {
                    body["hostPort"] = json!(host_port);
                }
                if proxy {
                    body["proxy"] = json!(true);
                }
                api.request(Method::POST, &["machines", &name, "ports"], Some(body))
                    .await?
            }
            MachineCommand::Ports { name } => {
                api.request_bounded(Method::GET, &["machines", &name, "ports"], None, 65536)
                    .await?
            }
            MachineCommand::Unpublish { name, host_port } => {
                api.request(
                    Method::DELETE,
                    &["machines", &name, "ports", &host_port.to_string()],
                    None,
                )
                .await?
            }
            MachineCommand::Upload {
                name,
                source,
                path,
                user,
            } => {
                let bytes = std::fs::read(&source)
                    .with_context(|| format!("reading {}", source.display()))?;
                if bytes.len() > MACHINE_FILE_LIMIT {
                    bail!(
                        "{} is {} bytes; a file into a machine is at most {}",
                        source.display(),
                        bytes.len(),
                        MACHINE_FILE_LIMIT
                    );
                }
                let mut query = vec![("path", path.as_str())];
                if let Some(user) = user.as_deref() {
                    query.push(("user", user));
                }
                let response = api
                    .client
                    .put(api.url(&["machines", &name, "files"])?)
                    .query(&query)
                    .body(bytes)
                    .send()
                    .await
                    .context("sandbox API request failed")?;
                let status = response.status();
                if !status.is_success() {
                    let why = response.text().await.unwrap_or_default();
                    bail!("sandbox API returned {status}: {why}");
                }
                return Ok(0);
            }
            MachineCommand::Download {
                name,
                path,
                destination,
            } => {
                let mut response = api
                    .client
                    .get(api.url(&["machines", &name, "files"])?)
                    .query(&[("path", path.as_str())])
                    .send()
                    .await
                    .context("sandbox API request failed")?;
                let status = response.status();
                if !status.is_success() {
                    let why = response.text().await.unwrap_or_default();
                    bail!("sandbox API returned {status}: {why}");
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    if chunk.len() > MACHINE_FILE_LIMIT.saturating_sub(bytes.len()) {
                        bail!("sandbox response exceeds byte limit");
                    }
                    bytes.extend_from_slice(&chunk);
                }
                use std::io::Write;
                if destination.as_os_str() == "-" {
                    std::io::stdout().write_all(&bytes)?;
                } else {
                    // Never over a file that is there: the name was typed by
                    // hand, and what is under it is not ours to lose.
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&destination)
                        .and_then(|mut file| file.write_all(&bytes))
                        .with_context(|| format!("writing {}", destination.display()))?;
                }
                return Ok(0);
            }
            MachineCommand::Console { name, tail } => {
                // Text, not JSON: the guest's own serial output.
                let mut request = api.client.get(api.url(&["machines", &name, "console"])?);
                if let Some(tail) = tail {
                    request = request.query(&[("tail", tail.to_string())]);
                }
                let mut response = request.send().await.context("sandbox API request failed")?;
                if !response.status().is_success() {
                    bail!("sandbox API returned {}", response.status());
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    if chunk.len() > (1024 * 1024usize).saturating_sub(bytes.len()) {
                        bail!("sandbox response exceeds byte limit");
                    }
                    bytes.extend_from_slice(&chunk);
                }
                use std::io::Write;
                std::io::stdout().write_all(&bytes)?;
                return Ok(0);
            }
        },
        VmCommand::Disk { command } => match command {
            DiskCommand::Create { name, size_mib } => {
                api.request_bounded(
                    Method::POST,
                    &["disks"],
                    Some(json!({"name": name, "sizeMiB": size_mib})),
                    65536,
                )
                .await?
            }
            DiskCommand::List => {
                api.request_bounded(Method::GET, &["disks"], None, 1024 * 1024)
                    .await?
            }
            DiskCommand::Inspect { id } => {
                let id = resolve_disk(&api, &id).await?;
                api.request_bounded(Method::GET, &["disks", &id], None, 65536)
                    .await?
            }
            DiskCommand::Delete { id } => {
                let id = resolve_disk(&api, &id).await?;
                confirm(
                    api.request_bounded(Method::DELETE, &["disks", &id], None, 65536)
                        .await?,
                    deleted(&id, "disk"),
                )
            }
        },
        VmCommand::Network { command } => match command {
            NetworkCommand::Create { name } => {
                api.request_bounded(
                    Method::POST,
                    &["networks"],
                    Some(json!({"name": name})),
                    65536,
                )
                .await?
            }
            NetworkCommand::List => {
                api.request_bounded(Method::GET, &["networks"], None, 1024 * 1024)
                    .await?
            }
            NetworkCommand::Inspect { name } => {
                api.request_bounded(Method::GET, &["networks", &name], None, 65536)
                    .await?
            }
            NetworkCommand::Delete { name } => confirm(
                api.request_bounded(Method::DELETE, &["networks", &name], None, 65536)
                    .await?,
                deleted(&name, "network"),
            ),
            NetworkCommand::Connect {
                network,
                sandbox_id,
                alias,
            } => {
                api.request_bounded(
                    Method::POST,
                    &["networks", &network, "connect"],
                    Some(json!({"sandboxID": sandbox_id, "alias": alias})),
                    65536,
                )
                .await?
            }
            NetworkCommand::Disconnect {
                network,
                sandbox_id,
            } => confirm(
                api.request_bounded(
                    Method::POST,
                    &["networks", &network, "disconnect"],
                    Some(json!({"sandboxID": sandbox_id})),
                    65536,
                )
                .await?,
                json!({"network": network, "sandboxID": sandbox_id, "status": "disconnected"}),
            ),
        },
        VmCommand::TcpStdio { id, name, port } => {
            let id = match id {
                Some(id) => id,
                None => {
                    api.resolve_name(name.as_deref().context("sandbox name required")?)
                        .await?
                }
            };
            tcp_stdio(api.tcp(&id, port).await?).await?;
            return Ok(0);
        }
        VmCommand::Reverse {
            id,
            port,
            to,
            waiting,
        } => {
            reverse_forward(api, vec!["sandboxes".to_string(), id], port, to, waiting).await?;
            return Ok(0);
        }
        VmCommand::Tcp {
            id,
            port,
            listen,
            max_connections,
        } => {
            tcp_forward(api, id, port, listen, max_connections).await?;
            return Ok(0);
        }
        VmCommand::Mcp {
            envd_endpoint,
            envd_domain,
        } => {
            mcp::serve(api, args.request_timeout, envd_endpoint, envd_domain).await?;
            return Ok(0);
        }
        VmCommand::McpHttp {
            listen,
            allow_origin,
            envd_endpoint,
            envd_domain,
            envd_ca_cert,
        } => {
            mcp_http::serve(
                api,
                args.request_timeout,
                listen,
                allow_origin,
                envd_endpoint,
                envd_domain,
                envd_ca_cert,
            )
            .await?;
            return Ok(0);
        }
        VmCommand::Benchmark {
            template,
            samples,
            concurrency,
            environment,
            max_p99_ready_ms,
            require_snapshot,
        } => {
            return benchmark(
                api,
                template,
                samples,
                concurrency,
                environment,
                max_p99_ready_ms,
                require_snapshot,
            )
            .await;
        }
        VmCommand::Create {
            template,
            lifetime,
            name,
            disk,
            auto_checkpoint,
            cpus,
            memory_mb,
        } => {
            let mut body = json!({"templateID": template, "timeout": lifetime});
            if let Some(cpus) = cpus {
                body["cpuCount"] = json!(cpus);
            }
            if let Some(memory_mb) = memory_mb {
                body["memoryMB"] = json!(memory_mb);
            }
            if let Some(secs) = auto_checkpoint {
                body["autoCheckpoint"] = json!(secs);
            }
            if let Some(name) = name {
                body["metadata"] = json!({"ih.name": name});
            }
            if let Some((disk, path)) = disk {
                body["diskMount"] = json!({"name": disk, "path": path});
            }
            api.request(Method::POST, &["v2", "sandboxes"], Some(body))
                .await?
        }
        VmCommand::Alias { command } => match command {
            AliasCommand::Bind { id, name } => {
                api.request_bounded(
                    Method::PUT,
                    &["sandboxes", &id, "names", &name],
                    None,
                    65536,
                )
                .await?
            }
            AliasCommand::Inspect { name } => {
                api.request_bounded(Method::GET, &["sandbox-names", &name], None, 65536)
                    .await?
            }
        },
        VmCommand::List => api.request(Method::GET, &["sandboxes"], None).await?,
        VmCommand::Login { wait, no_browser } => {
            login::login(
                &endpoint,
                args.api_ca_cert.as_deref(),
                Duration::from_secs(wait),
                !no_browser,
            )
            .await?
        }
        VmCommand::Logout => login::logout(&endpoint)?,
        VmCommand::Inspect { id } => api.request(Method::GET, &["sandboxes", &id], None).await?,
        VmCommand::Delete { id } => confirm(
            api.request(Method::DELETE, &["sandboxes", &id], None)
                .await?,
            deleted(&id, "sandbox"),
        ),
        VmCommand::Files {
            id,
            envd_endpoint,
            envd_host,
            command,
        } => {
            transfer_file(
                &api,
                &id,
                &envd_endpoint,
                envd_host.as_deref(),
                args.request_timeout,
                command,
            )
            .await?
        }
        VmCommand::Pause { id } => confirm(
            api.request(Method::POST, &["sandboxes", &id, "pause"], None)
                .await?,
            json!({"sandboxID": id, "status": "paused"}),
        ),
        VmCommand::Standby { id } => {
            api.request(Method::POST, &["sandboxes", &id, "standby"], None)
                .await?
        }
        VmCommand::Resume {
            id,
            lifetime,
            cpus,
            memory_mb,
        } => {
            let mut body = json!({"timeout": lifetime});
            if let Some(cpus) = cpus {
                body["cpuCount"] = json!(cpus);
            }
            if let Some(memory_mb) = memory_mb {
                body["memoryMB"] = json!(memory_mb);
            }
            api.request(Method::POST, &["sandboxes", &id, "resume"], Some(body))
                .await?
        }
        VmCommand::Resize {
            id,
            cpus,
            memory_mb,
        } => {
            if cpus.is_none() && memory_mb.is_none() {
                bail!("give --cpus, --memory-mb or both");
            }
            let mut body = json!({});
            if let Some(cpus) = cpus {
                body["cpuCount"] = json!(cpus);
            }
            if let Some(memory_mb) = memory_mb {
                body["memoryMB"] = json!(memory_mb);
            }
            api.request(Method::POST, &["sandboxes", &id, "resize"], Some(body))
                .await?
        }
        VmCommand::Fork {
            id,
            count,
            lifetime,
            cpus,
            memory_mb,
        } => {
            let mut body = json!({"count": count, "timeout": lifetime});
            if let Some(cpus) = cpus {
                body["cpuCount"] = json!(cpus);
            }
            if let Some(memory_mb) = memory_mb {
                body["memoryMB"] = json!(memory_mb);
            }
            api.request(Method::POST, &["sandboxes", &id, "fork"], Some(body))
                .await?
        }
        VmCommand::History { id, n } => match n {
            Some(n) => {
                api.request(
                    Method::GET,
                    &["sandboxes", &id, "commands", &n.to_string()],
                    None,
                )
                .await?
            }
            None => {
                api.request(Method::GET, &["sandboxes", &id, "commands"], None)
                    .await?
            }
        },
        VmCommand::Ps { id, all } => {
            api.request_bounded_query(
                Method::GET,
                &["sandboxes", &id, "processes"],
                None,
                8 << 20,
                &[("all", if all { "true" } else { "false" })],
            )
            .await?
        }
        VmCommand::Exec {
            id,
            timeout,
            command,
        } => {
            if timeout >= args.request_timeout {
                bail!("--request-timeout must exceed the guest command's --timeout");
            }
            let cmd = shell_exec(&command)?;
            let value = api
                .request(
                    Method::POST,
                    &["sandboxes", &id, "exec"],
                    Some(json!({"cmd": cmd, "timeout_secs": timeout})),
                )
                .await?;
            let stdout = value["stdout"]
                .as_str()
                .context("exec response missing stdout")?;
            let stderr = value["stderr"]
                .as_str()
                .context("exec response missing stderr")?;
            let timed_out = value["timed_out"]
                .as_bool()
                .context("exec response missing timed_out")?;
            let code = exec_exit_code(&value, timed_out)?;
            use std::io::Write;
            std::io::stdout().write_all(stdout.as_bytes())?;
            std::io::stderr().write_all(stderr.as_bytes())?;
            return Ok(code);
        }
        VmCommand::Build {
            context,
            tag,
            file,
            build_arg,
            no_cache,
            cpus,
            memory_mb,
            build_wait,
            registry,
        } => {
            return build_image(
                &api,
                BuildImage {
                    context,
                    tag,
                    file,
                    build_arg,
                    no_cache,
                    cpus,
                    memory_mb,
                    build_wait,
                    registry,
                },
            )
            .await;
        }
        VmCommand::Run {
            image,
            template: named,
            env,
            keep,
            stdin,
            volume,
            network,
            publish,
            lifetime,
            timeout,
            build_wait,
            cpus,
            memory_mb,
            registry,
            command,
        } => {
            if let Some(tag) = &network {
                if !project_is_network_tag(tag) {
                    bail!("--network {tag:?} is not a valid network name");
                }
            }
            if timeout >= args.request_timeout {
                bail!("--request-timeout must exceed the guest command's --timeout");
            }
            let publish = crate::compose::parse_publish(&publish)?;
            let stdin = if stdin {
                if !publish.is_empty() {
                    bail!("--stdin cannot be combined with -p: a detached command has no stdin");
                }
                Some(read_stdin_bounded(std::io::stdin().lock())?)
            } else {
                None
            };
            return run_image(
                &api,
                RunImage {
                    image,
                    named,
                    env,
                    keep,
                    stdin,
                    volumes: volume,
                    network,
                    publish,
                    lifetime,
                    timeout,
                    build_wait,
                    cpus,
                    memory_mb,
                    registry,
                    command,
                },
            )
            .await;
        }
        VmCommand::Compose {
            file,
            project,
            command,
        } => compose(&api, &file, project, command).await?,
        VmCommand::Domain { command } => match command {
            DomainCommand::Bind {
                id,
                domain,
                port,
                challenge_expires_at,
            } => {
                let mut body = json!({"port": port});
                if let Some(expires) = challenge_expires_at {
                    body["challenge_expires_at"] = json!(expires);
                }
                api.request(
                    Method::PUT,
                    &["sandboxes", &id, "domains", &domain],
                    Some(body),
                )
                .await?
            }
            DomainCommand::Challenge { id, domain } => {
                api.request(
                    Method::GET,
                    &["sandboxes", &id, "domains", &domain, "challenge"],
                    None,
                )
                .await?
            }
            DomainCommand::List { id } => {
                api.request(Method::GET, &["sandboxes", &id, "domains"], None)
                    .await?
            }
            DomainCommand::Unbind { id, domain } => {
                api.request(
                    Method::DELETE,
                    &["sandboxes", &id, "domains", &domain],
                    None,
                )
                .await?
            }
        },
        VmCommand::Checkpoint { command } => match command {
            CheckpointCommand::Save { id, name } => {
                api.request(
                    Method::POST,
                    &["sandboxes", &id, "checkpoints"],
                    Some(json!({"name": name})),
                )
                .await?
            }
            CheckpointCommand::List { id } => {
                api.request(Method::GET, &["sandboxes", &id, "checkpoints"], None)
                    .await?
            }
            CheckpointCommand::Restore { id, name } => {
                api.request(
                    Method::POST,
                    &["sandboxes", &id, "checkpoints", &name, "restore"],
                    None,
                )
                .await?
            }
            CheckpointCommand::Delete { id, name } => confirm(
                api.request(
                    Method::DELETE,
                    &["sandboxes", &id, "checkpoints", &name],
                    None,
                )
                .await?,
                json!({"deleted": name, "kind": "checkpoint", "sandboxID": id}),
            ),
            CheckpointCommand::Ls { id, name, path } => {
                api.request_bounded_query(
                    Method::GET,
                    &["sandboxes", &id, "checkpoints", &name, "files"],
                    None,
                    8 << 20,
                    &[("path", path.as_str())],
                )
                .await?
            }
            CheckpointCommand::Cat { id, name, path } => {
                let response = api
                    .client
                    .get(api.url(&["sandboxes", &id, "checkpoints", &name, "file"])?)
                    .query(&[("path", path.as_str())])
                    .send()
                    .await
                    .context("sandbox API request failed")?;
                let status = response.status();
                if !status.is_success() {
                    let why = response.text().await.unwrap_or_default();
                    bail!("sandbox API returned {status}: {why}");
                }
                let bytes = response.bytes().await?;
                use std::io::Write;
                std::io::stdout().write_all(&bytes)?;
                return Ok(0);
            }
        },
    };
    // Every success is one JSON document; a command with nothing else to say
    // prints `{"status":"ok"}` rather than nothing.
    let value = confirm(value, json!({"status": "ok"}));
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(0)
}

fn sandbox_name(value: &str) -> std::result::Result<String, String> {
    if value.is_empty()
        || value.len() > 64
        || matches!(value, "." | "..")
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        return Err(
            "sandbox names require 1–64 ASCII letters, digits, - _ or .; dot segments are refused"
                .into(),
        );
    }
    Ok(value.to_owned())
}

async fn tcp_stdio(tunnel: reqwest::Upgraded) -> Result<()> {
    use std::io::Read;
    use tokio::io::AsyncWriteExt;

    // A plain thread avoids Tokio stdin's uncancellable blocking task, which
    // would keep runtime shutdown waiting after the guest closes its stream.
    // Bound queued input to eight 16 KiB chunks; no unbounded buffering.
    let (sender, mut input) = tokio::sync::mpsc::channel(8);
    std::thread::Builder::new()
        .name("tcp-stdin".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            loop {
                let mut bytes = vec![0; 16 * 1024];
                match stdin.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(count) => {
                        bytes.truncate(count);
                        if sender.blocking_send(Ok(bytes)).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = sender.blocking_send(Err(error));
                        break;
                    }
                }
            }
        })
        .context("could not start stdin reader")?;
    let (mut guest_read, mut guest_write) = tokio::io::split(tunnel);
    let upload = async {
        while let Some(bytes) = input.recv().await {
            guest_write.write_all(&bytes?).await?;
        }
        // stdin EOF closes only the write direction, retaining the reply.
        guest_write.shutdown().await
    };
    let download = async {
        let mut stdout = tokio::io::stdout();
        tokio::io::copy(&mut guest_read, &mut stdout).await?;
        stdout.flush().await
    };
    tokio::pin!(upload, download);
    tokio::select! {
        result = &mut upload => {
            result.context("TCP stdin forwarding failed")?;
            download.await.context("TCP stdout forwarding failed")?;
        }
        result = &mut download => {
            // Guest EOF ends a stdio session even if local stdin remains open.
            result.context("TCP stdout forwarding failed")?;
        }
    }
    Ok(())
}

async fn tcp_forward(
    api: Api,
    id: String,
    port: u16,
    listen: std::net::SocketAddr,
    max_connections: u32,
) -> Result<()> {
    if !listen.ip().is_loopback() {
        bail!("TCP forwarding must listen on a loopback address");
    }
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .context("could not bind TCP listener")?;
    // Fail authentication and unavailable-port errors before reporting ready.
    let mut first = Some(api.tcp(&id, port).await?);
    println!(
        "{}",
        json!({"listen":listener.local_addr()?.to_string(), "sandboxID":id, "port":port})
    );
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(max_connections as usize));
    let mut connections = tokio::task::JoinSet::new();
    // Keep the signal subscription across accept/task-completion iterations.
    // Recreating ctrl_c in each select can lose a signal between receivers.
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    loop {
        tokio::select! {
            signal = &mut interrupt => {
                signal.context("could not listen for interrupt")?;
                connections.abort_all();
                while connections.join_next().await.is_some() {}
                return Ok(());
            }
            completed = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = completed {
                    tracing::debug!(%error, "TCP forwarding task ended");
                }
            }
            accepted = listener.accept() => {
                let (mut client, _) = accepted.context("TCP listener failed")?;
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    drop(client);
                    continue;
                };
                let initial = first.take();
                let api = api.clone();
                let id = id.clone();
                connections.spawn(async move {
                    let _permit = permit;
                    let result: Result<()> = async {
                        let mut tunnel = match initial {
                            Some(tunnel) => tunnel,
                            None => api.tcp(&id, port).await?,
                        };
                        tokio::io::copy_bidirectional(&mut client, &mut tunnel).await?;
                        Ok(())
                    }.await;
                    if let Err(error) = result {
                        eprintln!("TCP connection ended: {error}");
                    }
                });
            }
        }
    }
}

/// Keep `waiting` connections open for programs in the guest to connect to
/// its `port`; each that one does is carried to `to`, and another opened.
async fn reverse_forward(
    api: Api,
    owner: Vec<String>,
    port: u16,
    to: String,
    waiting: u32,
) -> Result<()> {
    use tokio::io::AsyncReadExt as _;
    // Fail authentication and refusals before reporting ready.
    let first = api.reverse_at(&owner, port).await?;
    println!("{}", json!({"owner": owner, "guestPort": port, "to": to}));
    let mut slots = tokio::task::JoinSet::new();
    let mut first = Some(first);
    for _ in 0..waiting {
        let (api, owner, to, initial) = (api.clone(), owner.clone(), to.clone(), first.take());
        slots.spawn(async move {
            let mut initial = initial;
            loop {
                let opened = match initial.take() {
                    Some(tunnel) => Ok(tunnel),
                    None => api.reverse_at(&owner, port).await,
                };
                let mut tunnel = match opened {
                    Ok(tunnel) => tunnel,
                    Err(error) => {
                        eprintln!("reverse connection not opened: {error}");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        continue;
                    }
                };
                let mut marker = [0u8; 1];
                if tunnel.read_exact(&mut marker).await.is_err() || marker[0] != b'+' {
                    continue;
                }
                // Carried on its own, so this slot waits again at once.
                let to = to.clone();
                tokio::spawn(async move {
                    match tokio::net::TcpStream::connect(&to).await {
                        Ok(mut local) => {
                            let _ = tokio::io::copy_bidirectional(&mut tunnel, &mut local).await;
                        }
                        Err(error) => eprintln!("could not reach {to}: {error}"),
                    }
                });
            }
        });
    }
    tokio::signal::ctrl_c()
        .await
        .context("could not listen for interrupt")?;
    slots.abort_all();
    Ok(())
}

const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

async fn transfer_file(
    api: &Api,
    id: &str,
    endpoint: &str,
    host: Option<&str>,
    timeout: u64,
    command: VmFileCommand,
) -> Result<Value> {
    use std::io::{Read, Write};
    let envd = Api::new(endpoint, timeout, None)?;
    let virtual_host = host
        .map(reqwest::header::HeaderValue::from_str)
        .transpose()
        .map_err(|_| anyhow::anyhow!("invalid envd virtual host"))?;
    let path = match &command {
        VmFileCommand::Upload { path, .. } | VmFileCommand::Download { path, .. } => path,
    };
    if path.is_empty() || path.contains('\0') {
        bail!("guest file path must be nonempty and cannot contain NUL");
    }
    let mut url = envd.base.clone();
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid envd endpoint"))?
        .pop_if_empty()
        .push("files");
    url.query_pairs_mut().append_pair("path", path);
    // Check local inputs before extending or resuming the remote sandbox.
    let upload = if let VmFileCommand::Upload { source, .. } = &command {
        let file =
            std::fs::File::open(source).with_context(|| format!("opening {}", source.display()))?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            bail!("upload source must be a regular file");
        }
        if metadata.len() > MAX_FILE_BYTES {
            bail!("file exceeds envd's 512 MiB limit");
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            bail!("file exceeds envd's 512 MiB limit");
        }
        Some(bytes)
    } else {
        None
    };
    if let VmFileCommand::Download { destination, .. } = &command {
        if destination.try_exists()? {
            bail!(
                "download destination already exists: {}",
                destination.display()
            );
        }
    }
    let descriptor = api
        .request(
            Method::POST,
            &["sandboxes", id, "connect"],
            Some(json!({"timeout": 300})),
        )
        .await?;
    let token = descriptor["envdAccessToken"]
        .as_str()
        .filter(|token| !token.is_empty())
        .context("connect response missing envdAccessToken")?;
    let mut token = reqwest::header::HeaderValue::from_str(token)
        .map_err(|_| anyhow::anyhow!("invalid sandbox access token"))?;
    token.set_sensitive(true);
    // This is a separate client: never forward the platform's x-api-key to envd.
    let mut request = if let Some(bytes) = upload {
        envd.client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes)
    } else {
        envd.client.get(url)
    };
    if let Some(host) = virtual_host {
        request = request.header(reqwest::header::HOST, host);
    }
    let mut response = request
        .header("x-access-token", token)
        .send()
        .await
        .context("envd file request failed")?;
    if !response.status().is_success() {
        let status = response.status();
        bail!("envd returned {status}: {}", response.text().await?);
    }
    match command {
        VmFileCommand::Upload { .. } => response
            .json()
            .await
            .context("invalid envd upload response"),
        VmFileCommand::Download { path, destination } => {
            if response
                .content_length()
                .is_some_and(|size| size > MAX_FILE_BYTES)
            {
                bail!("file exceeds envd's 512 MiB limit");
            }
            let parent = destination
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            let mut size = 0u64;
            while let Some(chunk) = response.chunk().await? {
                size += chunk.len() as u64;
                if size > MAX_FILE_BYTES {
                    bail!("file exceeds envd's 512 MiB limit");
                }
                file.write_all(&chunk)?;
            }
            file.flush()?;
            file.persist_noclobber(&destination)
                .map_err(|error| error.error)
                .with_context(|| format!("saving {} without overwriting", destination.display()))?;
            Ok(json!({"path": path, "destination": destination, "bytes": size}))
        }
    }
}

fn exec_exit_code(value: &Value, timed_out: bool) -> Result<i32> {
    if timed_out {
        return Ok(124);
    }
    match value["exit_code"].as_i64() {
        Some(code @ 0..=255) => Ok(code as i32),
        None if value["exit_code"].is_null() => Ok(1),
        _ => bail!("exec response has an invalid exit code"),
    }
}

// sandboxd's /exec always invokes /bin/sh -c cmd. Quote argv here so callers
// cannot accidentally turn a literal argument into shell syntax.
async fn public_ports(api: &Api, command: PublicPortCommand) -> Result<Value> {
    match command {
        PublicPortCommand::Expose { id, port, protocol } => {
            let port = port.to_string();
            api.request_bounded(
                Method::PUT,
                &["sandboxes", &id, "public-ports", &port],
                Some(json!({"protocol":protocol.as_str()})),
                16384,
            )
            .await
        }
        PublicPortCommand::List { id } => {
            api.request_bounded(
                Method::GET,
                &["sandboxes", &id, "public-ports"],
                None,
                16384,
            )
            .await
        }
        PublicPortCommand::Remove { id, port } => {
            let port = port.to_string();
            api.request_bounded(
                Method::DELETE,
                &["sandboxes", &id, "public-ports", &port],
                None,
                16384,
            )
            .await
        }
    }
}

/// A machine's desktop.
#[derive(Debug, Subcommand)]
pub enum MachineDesktopCommand {
    /// Its size, whether it is up, and the guest port noVNC serves it on
    Show {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Save a PNG of the whole screen
    Screenshot {
        #[arg(value_parser = machine_name)]
        name: String,
        #[arg(short, long, value_name = "FILE")]
        output: std::path::PathBuf,
    },
    /// One action, as JSON: {"action":"click","x":10,"y":20}, or move, drag,
    /// type, key, scroll, cursor
    Act {
        #[arg(value_parser = machine_name)]
        name: String,
        action: String,
    },
}

/// Conversations with a machine's coding agents.
#[derive(Debug, Subcommand)]
pub enum MachineConversationCommand {
    /// Start one; nothing runs until it is said something
    Create {
        #[arg(value_parser = machine_name)]
        name: String,
        /// claude or codex
        #[arg(long)]
        provider: String,
        /// A name for it, to use in place of its number
        #[arg(long = "name", value_name = "LABEL")]
        label: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// The guest user its agent runs as; root unless given
        #[arg(long)]
        user: Option<String>,
        /// The directory its agent works in
        #[arg(long)]
        cwd: Option<String>,
        /// Let the agent act without asking for approval
        #[arg(long)]
        unattended: bool,
        /// Another of the machine's conversations to carry on from, with
        /// what was said in it
        #[arg(long)]
        from: Option<String>,
    },
    /// List a machine's conversations
    List {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Show one: its turns, messages and session
    Show {
        #[arg(value_parser = machine_name)]
        name: String,
        /// Its number or name
        conversation: String,
    },
    /// Say something: a new turn, followed to its end, or into the turn
    /// running, which steers it
    Say {
        #[arg(value_parser = machine_name)]
        name: String,
        /// Its number or name
        conversation: String,
        /// Give the agent this variable of your own environment: its key
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// Print what the node answered and do not follow the turn
        #[arg(long)]
        detach: bool,
        prompt: String,
    },
    /// Who said what, in order
    Transcript {
        #[arg(value_parser = machine_name)]
        name: String,
        conversation: String,
    },
    /// Interrupt the turn running
    Interrupt {
        #[arg(value_parser = machine_name)]
        name: String,
        conversation: String,
    },
    /// Forget one that has no turn running
    Delete {
        #[arg(value_parser = machine_name)]
        name: String,
        conversation: String,
    },
}

/// Snapshots of a machine's disk.
#[derive(Debug, Subcommand)]
pub enum MachineSnapshotCommand {
    /// Copy a stopped machine's disk, to restore later
    Take {
        #[arg(value_parser = machine_name)]
        name: String,
        /// A name for it; when it was taken unless given
        #[arg(long = "name", value_name = "LABEL")]
        label: Option<String>,
    },
    /// List a machine's snapshots, oldest first
    List {
        #[arg(value_parser = machine_name)]
        name: String,
    },
    /// Put a snapshot's disk back in place of a stopped machine's
    Restore {
        #[arg(value_parser = machine_name)]
        name: String,
        id: String,
    },
    /// Delete a snapshot
    Delete {
        #[arg(value_parser = machine_name)]
        name: String,
        id: String,
    },
    /// List a directory in a snapshot's disk, without booting it
    Ls {
        #[arg(value_parser = machine_name)]
        name: String,
        id: String,
        #[arg(default_value = "/")]
        path: String,
        /// The disk's partition, counted from 1; the largest ext one unless given
        #[arg(long)]
        partition: Option<u32>,
    },
    /// Print a file from a snapshot's disk, without booting it
    Cat {
        #[arg(value_parser = machine_name)]
        name: String,
        id: String,
        path: String,
        #[arg(long)]
        partition: Option<u32>,
    },
    /// Download a snapshot's disk as a raw image; refuses to overwrite
    Download {
        #[arg(value_parser = machine_name)]
        name: String,
        id: String,
        destination: std::path::PathBuf,
    },
}

/// A snapshot's disk into `destination`, which must not be there, a piece at
/// a time and with its holes left as holes. A download that fails part way
/// leaves no file.
async fn download_disk(
    api: &Api,
    name: &str,
    id: &str,
    destination: &std::path::Path,
) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut response = api
        .client
        .get(api.url(&["machines", name, "snapshots", id, "disk"])?)
        .send()
        .await
        .context("sandbox API request failed")?;
    let status = response.status();
    if !status.is_success() {
        let why = response.text().await.unwrap_or_default();
        bail!("sandbox API returned {status}: {why}");
    }
    // Read before the body is: what is left of it is all it says after.
    let expected = response.content_length();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .with_context(|| format!("creating {}", destination.display()))?;
    let written = async {
        let mut length = 0u64;
        while let Some(chunk) = response.chunk().await? {
            if chunk.iter().all(|byte| *byte == 0) {
                file.seek(SeekFrom::Current(chunk.len() as i64))?;
            } else {
                file.write_all(&chunk)?;
            }
            length += chunk.len() as u64;
        }
        file.set_len(length)?;
        file.sync_all()?;
        if let Some(expected) = expected {
            if expected != length {
                bail!("the disk was cut short: {length} of {expected} bytes");
            }
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if written.is_err() {
        let _ = std::fs::remove_file(destination);
    }
    written
}

/// How `usage` groups what it adds up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum UsageBy {
    Sandbox,
    Team,
    Template,
    Owner,
}

/// The most a file into or out of a machine may be: the node's own limit.
const MACHINE_FILE_LIMIT: usize = 64 << 20;

/// The most one read of a run or a prompt may be: what a node keeps of a
/// stream, with room for how it is wrapped.
const FOLLOW_LIMIT: usize = 32 << 20;

/// The caller's own variables named by `--pass-env`, for a guest command.
fn passed_env(names: &[String]) -> Result<serde_json::Map<String, Value>> {
    names
        .iter()
        .map(|name| {
            let value = std::env::var(name)
                .with_context(|| format!("--pass-env {name}: not set here, or not text"))?;
            Ok((name.clone(), Value::String(value)))
        })
        .collect()
}

/// Print a prompt's events as its agent prints them, one to a line, until
/// the agent ends; its exit code is the answer.
async fn follow_prompt(api: &Api, name: &str, id: &str) -> Result<i32> {
    let mut after = 0u64;
    loop {
        let from = after.to_string();
        let read = api
            .request_bounded_query(
                Method::GET,
                &["machines", name, "prompts", id],
                None,
                FOLLOW_LIMIT,
                &[("after", &from)],
            )
            .await?;
        {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            for entry in read["events"].as_array().into_iter().flatten() {
                match (entry.get("event"), entry["text"].as_str()) {
                    (Some(event), _) => writeln!(out, "{event}")?,
                    (None, Some(text)) => writeln!(out, "{text}")?,
                    (None, None) => {}
                }
            }
            out.flush()?;
        }
        after = read["next"]
            .as_u64()
            .context("prompt response missing next")?;
        let state = read["state"]
            .as_str()
            .context("prompt response missing state")?;
        if state == "running" {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        return Ok(match read["exitCode"].as_i64() {
            Some(code) => i32::try_from(code).unwrap_or(1),
            None => {
                let why = match (read["signal"].as_i64(), read["reason"].as_str()) {
                    (Some(signal), _) => format!("signal {signal}"),
                    (None, Some(reason)) => reason.to_string(),
                    (None, None) => "no exit code".to_string(),
                };
                eprintln!("prompt {id} {state}: {why}");
                1
            }
        });
    }
}

/// What `ih sandbox vm build` was asked.
struct BuildImage {
    context: std::path::PathBuf,
    tag: String,
    file: Option<std::path::PathBuf>,
    build_arg: Vec<String>,
    no_cache: bool,
    cpus: Option<u32>,
    memory_mb: Option<u64>,
    build_wait: u64,
    registry: RegistryArgs,
}

/// Where to log in to a private registry. The password is never an argument:
/// it is read from the environment variable `--registry-password-env` names,
/// so it stays out of the process list and the shell history.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct RegistryArgs {
    /// A username for the image's registry (needs --registry-password-env)
    #[arg(long, value_name = "USER")]
    registry_user: Option<String>,
    /// The environment variable holding that user's password or token
    #[arg(long, value_name = "VAR")]
    registry_password_env: Option<String>,
}

impl RegistryArgs {
    /// The login to send the node, or none. Both flags or neither; the
    /// variable must be set and non-empty. `lookup` reads the environment.
    fn login(
        &self,
        lookup: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Option<(String, String)>> {
        match (&self.registry_user, &self.registry_password_env) {
            (None, None) => Ok(None),
            (Some(_), None) | (None, Some(_)) => {
                bail!("--registry-user and --registry-password-env go together")
            }
            (Some(user), Some(variable)) => {
                let mut chars = variable.bytes();
                if !chars
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
                    || !chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    bail!(
                        "--registry-password-env: {variable:?} is not an environment variable name"
                    );
                }
                if user.is_empty() {
                    bail!("--registry-user is empty");
                }
                let password = lookup(variable)
                    .filter(|v| !v.is_empty())
                    .with_context(|| format!("${variable} is unset or empty"))?;
                Ok(Some((user.clone(), password)))
            }
        }
    }
}

/// Parse the Dockerfile, upload the context its COPYs read, run the build on
/// the node and follow its log. Exits 0 when the template is ready.
async fn build_image(api: &Api, build: BuildImage) -> Result<i32> {
    Ok(match build_template(api, build).await? {
        Some(template) => {
            println!("{template}");
            0
        }
        None => 1,
    })
}

/// The build itself: the template's ID once it is ready, or `None` after
/// the failure has been reported on stderr.
async fn build_template(api: &Api, build: BuildImage) -> Result<Option<String>> {
    let dockerfile = build
        .file
        .clone()
        .unwrap_or_else(|| build.context.join("Dockerfile"));
    let text = std::fs::read_to_string(&dockerfile)
        .with_context(|| format!("reading {}", dockerfile.display()))?;
    let mut args = std::collections::BTreeMap::new();
    for pair in &build.build_arg {
        let (name, value) = pair
            .split_once('=')
            .with_context(|| format!("--build-arg {pair}: expected NAME=VALUE"))?;
        args.insert(name.to_string(), value.to_string());
    }
    let login = build.registry.login(|v| std::env::var(v).ok())?;
    let plans = crate::dockerfile::parse_stages(&text, &args)?;
    for plan in &plans {
        for warning in &plan.warnings {
            eprintln!("warning: {warning}");
        }
    }
    let packed = if plans.iter().any(|p| p.copies_from_context()) {
        Some(crate::build_context::pack(&build.context)?)
    } else {
        None
    };

    // Which earlier stage each `COPY --from` reads; only the stages the last
    // one needs (directly or through another) are built.
    let last = plans.len() - 1;
    let mut reads: Vec<Vec<Option<usize>>> = Vec::new();
    for (index, plan) in plans.iter().enumerate() {
        let mut row = Vec::new();
        for step in &plan.steps {
            row.push(match &step.from_stage {
                Some(name) => Some(stage_named(&plans, index, name)?),
                None => None,
            });
        }
        reads.push(row);
    }
    // The earlier stage a stage's `FROM` names, which it is built on.
    let bases: Vec<Option<usize>> = plans
        .iter()
        .enumerate()
        .map(|(index, plan)| {
            plans[..index].iter().rposition(|p| {
                p.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&plan.image))
            })
        })
        .collect();
    let mut needed = vec![false; plans.len()];
    needed[last] = true;
    for index in (0..plans.len()).rev() {
        if needed[index] {
            for source in reads[index].iter().flatten() {
                needed[*source] = true;
            }
            if let Some(base) = bases[index] {
                needed[base] = true;
            }
        }
    }

    let mut built: Vec<Option<String>> = vec![None; plans.len()];
    let mut hidden: Vec<String> = Vec::new();
    let result: Result<Option<String>> = async {
        for (index, plan) in plans.iter().enumerate() {
            if !needed[index] {
                continue;
            }
            let tag = if index == last {
                build.tag.clone()
            } else {
                format!("{}-stage{index}", build.tag)
            };
            let mut from_stages: Vec<Option<(Vec<u8>, String)>> = Vec::new();
            for (step, source) in plan.steps.iter().zip(&reads[index]) {
                from_stages.push(match source {
                    Some(stage) => {
                        let template = built[*stage].as_deref().context("a stage was not built")?;
                        let path = step.args.first().map(String::as_str).unwrap_or("");
                        eprintln!("copying {path} out of stage {stage} ...");
                        Some(files_from_stage(api, template, path).await?)
                    }
                    None => None,
                });
            }
            let base_template = match bases[index] {
                Some(base) => Some(built[base].as_deref().context("a stage was not built")?),
                None => None,
            };
            let made = build_plan(
                api,
                &build,
                &tag,
                plan,
                base_template,
                login.as_ref(),
                packed.as_ref(),
                &from_stages,
            )
            .await?;
            match made {
                Some(template) => {
                    if index != last {
                        hidden.push(template.clone());
                    }
                    built[index] = Some(template);
                }
                None => return Ok(None),
            }
        }
        Ok(built[last].clone())
    }
    .await;
    // The stages only fed `COPY --from`; the image does not need them.
    for template in hidden {
        let _ = api
            .request(Method::DELETE, &["templates", &template], None)
            .await;
    }
    result
}

/// The earlier stage `name` means in stage `index`: its `AS` name or its number.
fn stage_named(plans: &[crate::dockerfile::Plan], index: usize, name: &str) -> Result<usize> {
    let found = plans[..index]
        .iter()
        .position(|p| {
            p.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .or_else(|| name.parse::<usize>().ok().filter(|n| *n < index));
    found.with_context(|| {
        format!("COPY --from={name}: not an earlier stage (copying from an image is not supported)")
    })
}

/// The files `path` names in a built stage, as a plain tar with its entries
/// at paths below `/`, and the tar's SHA-256 as hex. They are read out of a
/// sandbox of the stage's template with the guest's busybox, a piece of the
/// base64 of the tar at a time (the guest holds only so much output).
async fn files_from_stage(api: &Api, template: &str, path: &str) -> Result<(Vec<u8>, String)> {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    const MOST_BYTES: usize = 64 << 20;
    let made = api
        .request(
            Method::POST,
            &["v2", "sandboxes"],
            Some(json!({"templateID": template, "timeout": 600})),
        )
        .await?;
    let id = made["sandboxID"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("the node's answer had no sandboxID")?
        .to_string();
    let result: Result<Vec<u8>> = async {
        let word = path.trim_start_matches('/').trim_start_matches("./");
        let quoted = if word.contains(['*', '?', '[']) {
            word.to_string()
        } else {
            format!("'{}'", word.replace('\'', "'\\''"))
        };
        let script = format!(
            "cd / && /bin/busybox tar -cf /tmp/.ih-from.tar {quoted} && /bin/busybox base64 /tmp/.ih-from.tar > /tmp/.ih-from.b64"
        );
        let done = guest_exec(api, &id, &script, 300, Some("root")).await?;
        if done["exit_code"].as_i64() != Some(0) {
            bail!(
                "COPY --from: nothing at {path} in the stage: {}",
                done["stderr"].as_str().unwrap_or("").trim()
            );
        }
        let mut text = String::new();
        let mut chunk = 0usize;
        loop {
            let read = guest_exec(
                api,
                &id,
                &format!(
                    "/bin/busybox dd if=/tmp/.ih-from.b64 bs=65536 skip={} count=4 2>/dev/null",
                    chunk * 4
                ),
                60,
                Some("root"),
            )
            .await?;
            let piece = read["stdout"].as_str().unwrap_or("");
            if piece.is_empty() {
                break;
            }
            text.extend(piece.chars().filter(|c| !c.is_whitespace()));
            chunk += 1;
            if text.len() > MOST_BYTES * 4 / 3 {
                bail!("COPY --from {path}: over {} MiB", MOST_BYTES >> 20);
            }
        }
        base64::engine::general_purpose::STANDARD
            .decode(text.as_bytes())
            .context("the files out of the stage did not decode")
    }
    .await;
    let _ = api.request(Method::DELETE, &["sandboxes", &id], None).await;
    let bytes = reproducible(&result?)?;
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((bytes, hash))
}

/// `tar` again with its entries in path order and no times or owners, so the
/// same files make the same bytes, and the same hash, whenever they are read.
fn reproducible(tar_bytes: &[u8]) -> Result<Vec<u8>> {
    let mut entries: Vec<(String, tar::Header, Vec<u8>)> = Vec::new();
    let mut archive = tar::Archive::new(tar_bytes);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry
            .path()?
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data)?;
        let mut header = entry.header().clone();
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        entries.push((path, header, data));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = tar::Builder::new(Vec::new());
    for (path, mut header, data) in entries {
        let is_dir = header.entry_type().is_dir();
        let name = if is_dir { format!("{path}/") } else { path };
        out.append_data(&mut header, name, &data[..])?;
    }
    Ok(out.into_inner()?)
}

/// One stage's build on the node: the template `tag`, once it is ready, or
/// `None` after the failure has been reported on stderr. `context` is the
/// packed build context for the `COPY`s that read it, and `from_stages` has
/// one entry per step: the files a `COPY --from` reads.
async fn build_plan(
    api: &Api,
    build: &BuildImage,
    tag: &str,
    plan: &crate::dockerfile::Plan,
    base_template: Option<&str>,
    login: Option<&(String, String)>,
    context: Option<&(Vec<u8>, String)>,
    from_stages: &[Option<(Vec<u8>, String)>],
) -> Result<Option<String>> {
    let hash = context.map(|(_, hash)| hash.clone());
    let packed = context
        .filter(|_| plan.copies_from_context())
        .map(|(bytes, hash)| (bytes.clone(), hash.clone()));

    let mut body = json!({"name": tag});
    if let Some(cpus) = build.cpus {
        body["cpuCount"] = json!(cpus);
    }
    if let Some(memory_mb) = build.memory_mb {
        body["memoryMB"] = json!(memory_mb);
    }
    let made = api
        .request(Method::POST, &["v3", "templates"], Some(body))
        .await?;
    let template = made["templateID"]
        .as_str()
        .context("the node's answer had no templateID")?
        .to_string();
    let build_id = made["buildID"]
        .as_str()
        .context("the node's answer had no buildID")?
        .to_string();

    let mut uploads: Vec<(&str, Vec<u8>, String)> = Vec::new();
    if let Some((bytes, hash)) = packed {
        uploads.push(("the build context", bytes, hash));
    }
    for (bytes, hash) in from_stages.iter().flatten() {
        uploads.push(("files from a stage", bytes.clone(), hash.clone()));
    }
    for (what, bytes, hash) in uploads {
        let link = api
            .request(Method::GET, &["templates", &template, "files", &hash], None)
            .await?;
        if link["present"].as_bool() != Some(true) {
            // Only the path and token of the link are used: the upload goes
            // to the node this command was pointed at.
            let given = Url::parse(link["url"].as_str().context("no upload url")?)?;
            let mut target = api.base.clone();
            target.set_path(given.path());
            target.set_query(given.query());
            eprintln!("uploading {what} ({} KiB) ...", bytes.len() >> 10);
            let sent = api.client.put(target).body(bytes).send().await?;
            if !sent.status().is_success() {
                bail!("uploading {what}: {}", sent.status());
            }
        }
    }

    let steps: Vec<Value> = plan
        .steps
        .iter()
        .zip(from_stages)
        .map(|(s, staged)| {
            let mut step = s.to_json(hash.as_deref());
            if let Some((_, staged_hash)) = staged {
                step["filesHash"] = json!(staged_hash);
                // The tar's entries are the stage's paths below `/`.
                if let Some(source) = s.args.first() {
                    step["args"][0] = json!(source.trim_start_matches('/'));
                }
            }
            step
        })
        .collect();
    let mut start = match base_template {
        // `FROM <earlier stage>`: build on that stage's template.
        Some(base) => json!({"fromTemplate": base, "steps": steps, "force": build.no_cache}),
        None => json!({"fromImage": plan.image, "steps": steps, "force": build.no_cache}),
    };
    if let Some((username, password)) = login.filter(|_| base_template.is_none()) {
        start["fromImageRegistry"] =
            json!({"type": "registry", "username": username, "password": password});
    }
    api.request(
        Method::POST,
        &["v2", "templates", &template, "builds", &build_id],
        Some(start),
    )
    .await?;

    let deadline = std::time::Instant::now() + Duration::from_secs(build.build_wait);
    let mut offset = 0usize;
    loop {
        let status = api
            .request_bounded_query(
                Method::GET,
                &["templates", &template, "builds", &build_id, "status"],
                None,
                4 << 20,
                &[("logsOffset", &offset.to_string())],
            )
            .await?;
        if let Some(entries) = status["logEntries"].as_array() {
            for entry in entries {
                if let Some(message) = entry["message"].as_str() {
                    eprintln!("{message}");
                }
            }
            offset += entries.len();
        }
        match status["status"].as_str() {
            Some("ready") => {
                return Ok(Some(template));
            }
            Some("error") => {
                let why = status["reason"]["message"].as_str().unwrap_or("it failed");
                let at = status["reason"]["step"].as_str().unwrap_or("?");
                eprintln!("build failed at step {at}: {why}");
                return Ok(None);
            }
            _ => {}
        }
        if std::time::Instant::now() >= deadline {
            bail!("the build was not done after {} s", build.build_wait);
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
}

/// What `ih sandbox vm run` was asked.
struct RunImage {
    image: String,
    /// `image` is a template's name.
    named: bool,
    env: Vec<String>,
    keep: bool,
    /// Container ports to publish (`-p`); not empty means detached and kept.
    publish: std::collections::BTreeMap<u16, &'static str>,
    /// Bytes to feed the command's standard input.
    stdin: Option<Vec<u8>>,
    /// Named volumes to mount (`-v`): name and guest path.
    volumes: Vec<(String, String)>,
    /// A compose project's private network to join (`--network`).
    network: Option<String>,
    /// How long a detached sandbox lives.
    lifetime: u64,
    timeout: u64,
    build_wait: u64,
    cpus: Option<u32>,
    memory_mb: Option<u64>,
    registry: RegistryArgs,
    command: Vec<String>,
}

/// The template an image is kept as: its reference, made into a name the node
/// accepts, and a hash of the whole reference so two never share one.
fn image_template(image: &str) -> String {
    let readable: String = image
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in image.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("oci-{readable}-{:08x}", hash as u32)
}

/// What to run: the image's ENTRYPOINT, then `given` or else its CMD.
fn launch_command(launch: &Value, given: &[String]) -> Result<Vec<String>> {
    let words = |key: &str| -> Vec<String> {
        launch[key]
            .as_array()
            .map(|all| {
                all.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut command = words("entrypoint");
    command.extend(if given.is_empty() {
        words("cmd")
    } else {
        given.to_vec()
    });
    if command.is_empty() {
        bail!("the image has no ENTRYPOINT or CMD; give a command after the image");
    }
    Ok(command)
}

/// Pull `image` into a template if the node has none and wait until it is
/// ready; returns the template's name.
async fn ensure_template(api: &Api, run: &RunImage) -> Result<String> {
    let template = if run.named {
        run.image.clone()
    } else {
        image_template(&run.image)
    };
    let status_of = |listed: &Value| -> Option<(String, String)> {
        listed.as_array()?.iter().find_map(|t| {
            (t["templateID"] == template.as_str()).then(|| {
                (
                    t["buildStatus"].as_str().unwrap_or("").to_string(),
                    t["detail"].as_str().unwrap_or("").to_string(),
                )
            })
        })
    };
    let login = run.registry.login(|v| std::env::var(v).ok())?;
    let listed = api.request(Method::GET, &["templates"], None).await?;
    let mut status = status_of(&listed);
    if !run.named && !matches!(&status, Some((s, _)) if s == "ready" || s == "building") {
        eprintln!("pulling {} ...", run.image);
        let mut body = json!({"templateID": template, "image": run.image,
                              "cpuCount": run.cpus, "memoryMB": run.memory_mb});
        if let Some((username, password)) = &login {
            body["username"] = json!(username);
            body["password"] = json!(password);
        }
        api.request(Method::POST, &["templates"], Some(body))
            .await?;
        status = None;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(run.build_wait);
    // A named template is used as it is: a template built from a Dockerfile is
    // a snapshot the list does not show, and the node's create says if it is
    // not there.
    if !run.named {
        loop {
            match &status {
                Some((s, _)) if s == "ready" => break,
                Some((s, detail)) if s == "error" => bail!("building {}: {detail}", run.image),
                _ => {}
            }
            if std::time::Instant::now() >= deadline {
                bail!("{} was not ready after {} s", run.image, run.build_wait);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            status = status_of(&api.request(Method::GET, &["templates"], None).await?);
        }
    }
    Ok(template)
}

/// Pull `image` into a template if the node has none, run it, clean up.
async fn run_image(api: &Api, run: RunImage) -> Result<i32> {
    let template = ensure_template(api, &run).await?;
    let mut envs = serde_json::Map::new();
    for pair in &run.env {
        let (name, value) = pair
            .split_once('=')
            .with_context(|| format!("-e {pair}: expected NAME=VALUE"))?;
        envs.insert(name.to_string(), json!(value));
    }
    let detached = !run.publish.is_empty();
    let lifetime = if detached {
        run.lifetime
    } else {
        run.timeout + 120
    };
    let mut body = json!({"templateID": template, "timeout": lifetime, "envVars": envs});
    if let Some(cpus) = run.cpus {
        body["cpuCount"] = json!(cpus);
    }
    if let Some(memory_mb) = run.memory_mb {
        body["memoryMB"] = json!(memory_mb);
    }
    if !run.volumes.is_empty() {
        let names: Vec<String> = run.volumes.iter().map(|(n, _)| n.clone()).collect();
        ensure_volume_names(api, &names).await?;
        body["volumeMounts"] = run
            .volumes
            .iter()
            .map(|(name, path)| json!({"name": name, "path": path}))
            .collect();
    }
    let created = api
        .request(Method::POST, &["v2", "sandboxes"], Some(body))
        .await?;
    let id = created["sandboxID"]
        .as_str()
        .context("the node's answer had no sandboxID")?
        .to_string();
    if let Some(tag) = &run.network {
        let joined = async {
            put_private_network(api, &id, tag)
                .await
                .with_context(|| format!("joining {id} to the private network {tag}"))?;
            set_search_domain(api, &id, tag).await
        }
        .await;
        if let Err(e) = joined {
            let _ = api.request(Method::DELETE, &["sandboxes", &id], None).await;
            return Err(e);
        }
    }
    if detached {
        // A published port is only reachable while the command runs, so it
        // starts detached and the sandbox is kept (its lifetime is the limit).
        let started = async {
            start_detached(api, &id, &run.command).await?;
            expose_ports(api, &id, &run.image, &run.publish).await
        }
        .await;
        if let Err(e) = started {
            let _ = api.request(Method::DELETE, &["sandboxes", &id], None).await;
            return Err(e);
        }
        println!("{}", json!({"sandboxID": id, "lifetimeSeconds": lifetime}));
        return Ok(0);
    }
    let outcome = run_in(api, &id, &run).await;
    if run.keep {
        eprintln!("kept sandbox {id}");
    } else if let Err(e) = api.request(Method::DELETE, &["sandboxes", &id], None).await {
        eprintln!("could not delete sandbox {id}: {e}");
    }
    outcome
}

const COMPOSE_PROJECT: &str = "ih.compose.project";
const COMPOSE_SERVICE: &str = "ih.compose.service";

/// The project a compose command acts on: `-p`, else the compose file's
/// directory.
fn compose_project(file: &std::path::Path, given: Option<&str>) -> Result<String> {
    if let Some(name) = given {
        return crate::compose::sanitize_project(name);
    }
    let dir = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let dir = std::fs::canonicalize(dir)
        .with_context(|| format!("finding the directory of {}", file.display()))?;
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("the compose file's directory has no name; give one with -p")?;
    crate::compose::sanitize_project(name)
}

/// The project's sandboxes, as the node lists them: `(sandbox ID, service)`.
async fn compose_members(api: &Api, project: &str) -> Result<Vec<(String, String)>> {
    let response = api
        .client
        .get(api.url(&["sandboxes"])?)
        .query(&[("metadata", format!("{COMPOSE_PROJECT}={project}"))])
        .send()
        .await
        .context("listing the project's sandboxes failed")?;
    if !response.status().is_success() {
        bail!(
            "listing the project's sandboxes returned {}",
            response.status()
        );
    }
    let rows: Value = response
        .json()
        .await
        .context("invalid sandbox listing response")?;
    let rows = rows
        .as_array()
        .context("the sandbox listing is not an array")?;
    // The filter is the node's; check it again here so a node that ignores
    // it can never have another project's sandboxes deleted.
    Ok(rows
        .iter()
        .filter(|row| row["metadata"][COMPOSE_PROJECT].as_str() == Some(project))
        .filter_map(|row| {
            Some((
                row["sandboxID"].as_str()?.to_string(),
                row["metadata"][COMPOSE_SERVICE]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            ))
        })
        .collect())
}

async fn compose(
    api: &Api,
    file: &std::path::Path,
    project: Option<String>,
    command: ComposeCommand,
) -> Result<Value> {
    let project = compose_project(file, project.as_deref())?;
    match command {
        ComposeCommand::Logs { service, tail } => {
            let members = compose_members(api, &project).await?;
            if let Some(wanted) = &service {
                if !members.iter().any(|(_, s)| s == wanted) {
                    bail!("project {project} has no running service {wanted:?}");
                }
            }
            let mut logs = Vec::new();
            for (id, name) in members {
                if service.as_ref().is_some_and(|wanted| *wanted != name) {
                    continue;
                }
                let cmd = format!("tail -n {tail} /tmp/ih-compose.log");
                let out = guest_exec(api, &id, &cmd, 30, None).await?;
                logs.push(json!({"service": name, "sandboxID": id,
                                 "log": out["stdout"], "error": out["stderr"]}));
            }
            Ok(json!({"project": project, "logs": logs}))
        }
        ComposeCommand::Down => {
            let mut deleted = Vec::new();
            let mut failed = Vec::new();
            for (id, service) in compose_members(api, &project).await? {
                match api.request(Method::DELETE, &["sandboxes", &id], None).await {
                    Ok(_) => deleted.push(json!({"service": service, "sandboxID": id})),
                    Err(e) => failed.push(json!({"service": service, "sandboxID": id,
                                                 "error": format!("{e:#}")})),
                }
            }
            if !failed.is_empty() {
                bail!(
                    "could not delete every sandbox of project {project}: {}",
                    Value::Array(failed)
                );
            }
            Ok(json!({"project": project, "deleted": deleted}))
        }
        ComposeCommand::Up {
            lifetime,
            build_wait,
            cpus,
            memory_mb,
            registry,
        } => {
            let text = std::fs::read_to_string(file)
                .with_context(|| format!("reading {}", file.display()))?;
            let parsed = crate::compose::parse(&text)?;
            parsed.check_names(&project)?;
            let order = parsed.start_order()?;
            let existing = compose_members(api, &project).await?;
            if !existing.is_empty() {
                bail!(
                    "project {project} already has {} sandbox(es); run `compose down` first",
                    existing.len()
                );
            }
            ensure_volumes(api, &project, &parsed).await?;
            let base = file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let mut started: Vec<Value> = Vec::new();
            let mut ids: Vec<String> = Vec::new();
            let mut id_of: std::collections::BTreeMap<String, String> = Default::default();
            for service in order {
                let svc = &parsed.services[&service];
                let mut gate: Result<()> = Ok(());
                for dep in &svc.wait_healthy {
                    // Checked at parse time: a dependency waited for has a
                    // health check and was started before this service.
                    if let (Some(dep_id), Some(health)) =
                        (id_of.get(dep), parsed.services[dep].health.as_ref())
                    {
                        gate = wait_healthy(api, dep_id, dep, health).await;
                        if gate.is_err() {
                            break;
                        }
                    }
                }
                let step = match gate {
                    Ok(()) => {
                        compose_start(
                            api, base, &project, svc, lifetime, build_wait, cpus, memory_mb,
                            &registry,
                        )
                        .await
                    }
                    Err(e) => Err(e),
                };
                match step {
                    Ok((id, template)) => {
                        ids.push(id.clone());
                        id_of.insert(service.clone(), id.clone());
                        started.push(json!({"service": service, "sandboxID": id,
                                            "name": crate::compose::vm_name(&project, &service),
                                            "template": template}));
                    }
                    Err(e) => {
                        // Half a project is worse than none: take back what
                        // this call started (a sandbox that was created but
                        // whose command did not start is among them).
                        for id in &ids {
                            let _ = api.request(Method::DELETE, &["sandboxes", id], None).await;
                        }
                        return Err(e.context(format!(
                            "starting service {service:?}; the {} already started were deleted",
                            ids.len()
                        )));
                    }
                }
            }
            Ok(json!({"project": project, "services": started}))
        }
    }
}

/// Run a service's health check in its sandbox until it exits 0. Each
/// failed run (a non-zero exit, a timeout, or an exec error) counts; after
/// `retries` of them in a row the service is unhealthy and this fails. The
/// runs are `interval_secs` apart.
async fn wait_healthy(
    api: &Api,
    id: &str,
    service: &str,
    health: &crate::compose::Health,
) -> Result<()> {
    let line = shell_exec(&health.test)?;
    let mut last = String::new();
    for attempt in 0..health.retries {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(health.interval_secs)).await;
        }
        match guest_exec(api, id, &line, health.interval_secs.max(10), None).await {
            Ok(value) => {
                let timed_out = value["timed_out"].as_bool().unwrap_or(false);
                let code = exec_exit_code(&value, timed_out)?;
                if code == 0 {
                    return Ok(());
                }
                last = format!(
                    "exit {code}: {}",
                    value["stderr"].as_str().unwrap_or("").trim()
                );
            }
            Err(e) => last = format!("{e:#}"),
        }
    }
    bail!(
        "service {service:?} is unhealthy after {} failed health checks ({last})",
        health.retries
    )
}

/// Make the service's template, create its sandbox and start its command
/// detached. Returns the sandbox ID and the template. A sandbox created
/// before a later step fails is deleted here.
#[allow(clippy::too_many_arguments)]
async fn compose_start(
    api: &Api,
    base: &std::path::Path,
    project: &str,
    svc: &crate::compose::Service,
    lifetime: u64,
    build_wait: u64,
    cpus: Option<u32>,
    memory_mb: Option<u64>,
    registry: &RegistryArgs,
) -> Result<(String, String)> {
    let name = crate::compose::vm_name(project, &svc.name);
    let template = match &svc.source {
        crate::compose::Source::Image(image) => {
            let run = RunImage {
                image: image.clone(),
                named: false,
                env: Vec::new(),
                keep: true,
                publish: std::collections::BTreeMap::new(),
                stdin: None,
                volumes: Vec::new(),
                network: None,
                lifetime: 0,
                timeout: 1,
                build_wait,
                cpus,
                memory_mb,
                registry: registry.clone(),
                command: Vec::new(),
            };
            ensure_template(api, &run).await?
        }
        crate::compose::Source::Build {
            context,
            dockerfile,
        } => {
            let context = base.join(context);
            let file = dockerfile.as_ref().map(|d| context.join(d));
            eprintln!("building {name} ...");
            build_template(
                api,
                BuildImage {
                    context,
                    tag: name.clone(),
                    file,
                    build_arg: Vec::new(),
                    no_cache: false,
                    cpus,
                    memory_mb,
                    build_wait,
                    registry: registry.clone(),
                },
            )
            .await?
            .with_context(|| format!("building the image of service {:?} failed", svc.name))?
        }
    };

    let mut envs = serde_json::Map::new();
    for pair in &svc.env {
        // The parser guarantees NAME=VALUE.
        if let Some((k, v)) = pair.split_once('=') {
            envs.insert(k.to_string(), json!(v));
        }
    }
    let mut body = json!({
        "templateID": template, "timeout": lifetime, "envVars": envs,
        "metadata": {"ih.name": name, COMPOSE_PROJECT: project, COMPOSE_SERVICE: svc.name},
    });
    if !svc.mounts.is_empty() {
        body["volumeMounts"] = svc
            .mounts
            .iter()
            .map(|(volume, path)| {
                json!({"name": crate::compose::volume_name(project, volume), "path": path})
            })
            .collect();
    }
    if let Some(cpus) = cpus {
        body["cpuCount"] = json!(cpus);
    }
    if let Some(memory_mb) = memory_mb {
        body["memoryMB"] = json!(memory_mb);
    }
    let created = api
        .request(Method::POST, &["v2", "sandboxes"], Some(body))
        .await?;
    let id = created["sandboxID"]
        .as_str()
        .context("the node's answer had no sandboxID")?
        .to_string();
    if let Err(e) = join_project_network(api, &id, project).await {
        let _ = api.request(Method::DELETE, &["sandboxes", &id], None).await;
        return Err(e);
    }
    if let Err(e) = start_detached(api, &id, &svc.command).await {
        let _ = api.request(Method::DELETE, &["sandboxes", &id], None).await;
        return Err(e);
    }
    if let Err(e) = expose_service_ports(api, &id, svc).await {
        let _ = api.request(Method::DELETE, &["sandboxes", &id], None).await;
        return Err(e);
    }
    Ok((id, template))
}

/// Whether `project` can be a private-network tag: 1 to 63 lower-case DNS-label
/// characters, no leading or trailing hyphen (a project may carry `_`).
fn project_is_network_tag(project: &str) -> bool {
    !project.is_empty()
        && project.len() <= 63
        && !project.starts_with('-')
        && !project.ends_with('-')
        && project
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The guest's resolv.conf: the kernel's own lines, then the search domain.
fn search_domain_line(project: &str) -> String {
    format!(
        "{{ cat /proc/net/pnp; echo 'search {project}.ih2.internal'; }} >/etc/resolv.conf.ih \
         && mv -f /etc/resolv.conf.ih /etc/resolv.conf"
    )
}

/// Put the service's sandbox in the private network named after its project,
/// so a sibling's service name resolves (`web` for `web.<project>.ih2.internal`).
/// A node that is not part of a cluster has no such route (404); the project
/// then runs without a network and says so. Any other failure fails the `up`.
async fn join_project_network(api: &Api, id: &str, project: &str) -> Result<()> {
    if !project_is_network_tag(project) {
        eprintln!(
            "project {project:?} is not a valid network tag; its services get no private network"
        );
        return Ok(());
    }
    let joined = put_private_network(api, id, project).await;
    if let Err(e) = joined {
        let text = format!("{e:#}");
        if text.contains("404") {
            eprintln!("this node has no private networks; the services of {project} get none");
            return Ok(());
        }
        // A key with no principal owns nothing a network could be scoped to.
        if text.contains("403") && text.contains("creator identity required") {
            eprintln!(
                "this key has no principal; the services of {project} get no private network"
            );
            return Ok(());
        }
        return Err(e.context(format!("joining {id} to the private network {project}")));
    }
    set_search_domain(api, id, project).await
}

/// Tag the sandbox into the private network `tag`.
async fn put_private_network(api: &Api, id: &str, tag: &str) -> Result<Value> {
    let revision = uuid::Uuid::new_v4().to_string();
    api.request(
        Method::PUT,
        &["sandboxes", id, "private-networks"],
        Some(json!({"expectedRevision": null, "revision": revision, "tags": [tag]})),
    )
    .await
}

/// Make the network's names resolve bare inside the guest.
async fn set_search_domain(api: &Api, id: &str, tag: &str) -> Result<()> {
    let set = guest_exec(api, id, &search_domain_line(tag), 10, None).await?;
    let timed_out = set["timed_out"].as_bool().unwrap_or(false);
    let code = exec_exit_code(&set, timed_out)?;
    if code != 0 {
        bail!(
            "setting the search domain in {id} exited {code}: {}",
            set["stderr"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

/// Create the project's declared volumes that do not exist yet. A volume
/// outlives `down` (it holds data), and is reused by the next `up`.
async fn ensure_volumes(api: &Api, project: &str, parsed: &crate::compose::Compose) -> Result<()> {
    let names: Vec<String> = parsed
        .volumes
        .iter()
        .map(|v| crate::compose::volume_name(project, v))
        .collect();
    ensure_volume_names(api, &names).await
}

/// Create the volumes among `names` that the node does not have yet.
async fn ensure_volume_names(api: &Api, names: &[String]) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let listed = api
        .request_bounded(Method::GET, &["volumes"], None, 1024 * 1024)
        .await?;
    let mut have: std::collections::BTreeSet<String> = listed
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    for name in names {
        if !have.insert(name.clone()) {
            continue;
        }
        api.request_bounded(
            Method::POST,
            &["volumes"],
            Some(json!({"name": name})),
            65536,
        )
        .await
        .with_context(|| format!("creating volume {name:?}"))?;
        eprintln!("created volume {name}");
    }
    Ok(())
}

/// Reserve a public port for each of the service's `ports:`. The gateway
/// picks the public number, so it is reported rather than chosen.
async fn expose_service_ports(api: &Api, id: &str, svc: &crate::compose::Service) -> Result<()> {
    expose_ports(api, id, &svc.name, &svc.ports).await
}

/// Reserve a public port for each container port; `label` names the service
/// or image in the messages.
async fn expose_ports(
    api: &Api,
    id: &str,
    label: &str,
    ports: &std::collections::BTreeMap<u16, &'static str>,
) -> Result<()> {
    for (&port, &protocol) in ports {
        let protocol = match protocol {
            "udp" => PublicPortProtocol::Udp,
            "both" => PublicPortProtocol::Both,
            _ => PublicPortProtocol::Tcp,
        };
        let reserved = public_ports(
            api,
            PublicPortCommand::Expose {
                id: id.to_string(),
                port,
                protocol,
            },
        )
        .await
        .with_context(|| {
            format!(
                "publishing port {port} of service {label:?} (public ports need the control \
                 plane's --native-port-range and an API key with a principal_id)"
            )
        })?;
        eprintln!(
            "{label}: container port {port}/{} is public port {}",
            protocol.as_str(),
            reserved["publicPort"]
        );
    }
    Ok(())
}

/// `cmd` as a shell line that starts it in the background and returns at
/// once: its output goes to a log file, so the exec request has no pipe of
/// the command's to wait on.
fn detached_line(words: &[String]) -> Result<String> {
    let inner = shell_exec(words)?;
    Ok(format!(
        "nohup sh -c '{}' >/tmp/ih-compose.log 2>&1 </dev/null &",
        inner.replace('\'', "'\\''")
    ))
}

/// Run the image's ENTRYPOINT and `given` (or its CMD) in the guest without
/// waiting for it to end.
async fn start_detached(api: &Api, id: &str, given: &[String]) -> Result<()> {
    let launch = guest_exec(api, id, "cat /etc/ih2/image.json", 10, None).await?;
    // A template with no launch settings (a build, say) has no ENTRYPOINT or
    // CMD; the service's own command is then all there is.
    let stdout = launch["stdout"].as_str().filter(|s| !s.trim().is_empty());
    let launch: Value = serde_json::from_str(stdout.unwrap_or("{}"))
        .context("the image's launch settings did not parse")?;
    let command = launch_command(&launch, given)?;
    let value = guest_exec(
        api,
        id,
        &detached_line(&command)?,
        10,
        launch["user"].as_str(),
    )
    .await?;
    let timed_out = value["timed_out"].as_bool().unwrap_or(false);
    let code = exec_exit_code(&value, timed_out)?;
    if code != 0 {
        bail!(
            "starting the command in {id} exited {code}: {}",
            value["stderr"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

async fn guest_exec(
    api: &Api,
    id: &str,
    cmd: &str,
    timeout: u64,
    user: Option<&str>,
) -> Result<Value> {
    api.request(
        Method::POST,
        &["sandboxes", id, "exec"],
        Some(json!({"cmd": cmd, "timeout_secs": timeout, "user": user})),
    )
    .await
}

async fn run_in(api: &Api, id: &str, run: &RunImage) -> Result<i32> {
    let launch = guest_exec(api, id, "cat /etc/ih2/image.json", 10, None).await?;
    let launch: Value = serde_json::from_str(launch["stdout"].as_str().unwrap_or("{}"))
        .context("the image's launch settings did not parse")?;
    let command = launch_command(&launch, &run.command)?;
    let line = with_stdin(&shell_exec(&command)?, run.stdin.as_deref());
    let value = guest_exec(api, id, &line, run.timeout, launch["user"].as_str()).await?;
    let timed_out = value["timed_out"].as_bool().unwrap_or(false);
    let code = exec_exit_code(&value, timed_out)?;
    use std::io::Write;
    std::io::stdout().write_all(value["stdout"].as_str().unwrap_or("").as_bytes())?;
    std::io::stderr().write_all(value["stderr"].as_str().unwrap_or("").as_bytes())?;
    Ok(code)
}

/// The most standard input `run --stdin` sends: it travels in the exec
/// request's command line.
const MAX_STDIN: usize = 256 * 1024;

/// All of `input`, or an error if it is longer than [`MAX_STDIN`].
fn read_stdin_bounded(input: impl std::io::Read) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    input
        .take(MAX_STDIN as u64 + 1)
        .read_to_end(&mut data)
        .context("reading standard input")?;
    if data.len() > MAX_STDIN {
        bail!("standard input is longer than {MAX_STDIN} bytes, which is the most `run --stdin` sends");
    }
    Ok(data)
}

/// `line` with `input` piped into it: the guest decodes it with its busybox
/// (the exec API has no stdin of its own).
fn with_stdin(line: &str, input: Option<&[u8]>) -> String {
    use base64::Engine;
    match input {
        None => line.to_string(),
        Some(bytes) => format!(
            "echo '{}' | /bin/busybox base64 -d | {line}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ),
    }
}

pub(crate) fn shell_exec(command: &[String]) -> Result<String> {
    if command.is_empty() {
        bail!("a guest command is required");
    }
    if command.iter().any(|arg| arg.contains('\0')) {
        bail!("guest arguments cannot contain NUL");
    }
    Ok(format!(
        "exec {}",
        command
            .iter()
            .map(|arg| format!("'{}'", arg.replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join(" ")
    ))
}

/// One sample owns and destroys its sandbox even when its readiness check fails.
async fn benchmark_sample(api: Api, template: String, index: u32) -> Value {
    let started = std::time::Instant::now();
    let created = match api
        .request(
            Method::POST,
            &["v2", "sandboxes"],
            Some(json!({
                "templateID": template, "timeout": 300,
            })),
        )
        .await
    {
        Ok(created) => created,
        Err(error) => {
            return json!({"index": index, "success": false, "phase": "create", "error": format!("{error:#}")})
        }
    };
    let create_ms = started.elapsed().as_secs_f64() * 1000.0;
    let Some(id) = created["sandboxID"].as_str().filter(|id| !id.is_empty()) else {
        return json!({"index": index, "success": false, "phase": "create", "error": "response missing sandboxID"});
    };
    // A successful API response is not proof the guest can execute. Assert the effect.
    let marker = format!("ih-benchmark-ready-{index}");
    let exec_started = std::time::Instant::now();
    let ready = api
        .request(
            Method::POST,
            &["sandboxes", id, "exec"],
            Some(json!({
                    "cmd": format!("printf '%s' '{marker}'"), "timeout_secs": 30,
            })),
        )
        .await
        .and_then(|value| {
            if value["exit_code"] != 0 || value["timed_out"] != false || value["stdout"] != marker {
                bail!("guest readiness command did not produce the expected output");
            }
            Ok(())
        });
    let exec_ms = exec_started.elapsed().as_secs_f64() * 1000.0;
    let ready_ms = started.elapsed().as_secs_f64() * 1000.0;
    let cleanup = api.request(Method::DELETE, &["sandboxes", id], None).await;
    match (ready, cleanup) {
        (Ok(()), Ok(_)) => {
            json!({"index": index, "sandbox_id": id, "success": true, "create_ms": create_ms, "exec_ms": exec_ms, "ready_ms": ready_ms})
        }
        (ready, cleanup) => {
            json!({"index": index, "sandbox_id": id, "success": false, "phase": "ready_or_cleanup", "create_ms": create_ms,
            "ready_error": ready.err().map(|e| format!("{e:#}")), "cleanup_error": cleanup.err().map(|e| format!("{e:#}"))})
        }
    }
}

fn latency_summary(mut values: Vec<f64>) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    values.sort_by(f64::total_cmp);
    // Nearest-rank percentiles: a small sample set cannot invent extra tail data.
    let percentile = |q: f64| values[((q * values.len() as f64).ceil() as usize).saturating_sub(1)];
    json!({"n": values.len(), "min": values[0], "p50": percentile(0.50), "p95": percentile(0.95),
        "p99": percentile(0.99), "max": values[values.len()-1], "mean": values.iter().sum::<f64>() / values.len() as f64})
}

async fn benchmark(
    api: Api,
    template: String,
    samples: u32,
    concurrency: u32,
    environment: String,
    max_p99_ready_ms: Option<u64>,
    require_snapshot: bool,
) -> Result<i32> {
    if environment.trim().is_empty() {
        bail!("--environment must describe the test environment");
    }
    // Preparation is outside the timed lifecycle, but its state is evidence:
    // a node can fall back to cold boot when building its template fails.
    let (template_metadata, template_metadata_error) =
        match api.request(Method::GET, &["templates"], None).await {
            Ok(list) => (
                list.as_array()
                    .and_then(|entries| {
                        entries.iter().find(|entry| {
                            entry["templateID"] == template
                                || entry["aliases"].as_array().is_some_and(|aliases| {
                                    aliases.iter().any(|alias| alias == &template)
                                })
                        })
                    })
                    .cloned(),
                None,
            ),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
    if require_snapshot
        && !template_metadata
            .as_ref()
            .is_some_and(|entry| entry["snapshot"] == true)
    {
        bail!("--require-snapshot needs server confirmation of a prepared template; metadata: {template_metadata:?}; error: {template_metadata_error:?}");
    }
    let mut pending = tokio::task::JoinSet::new();
    let mut records = Vec::new();
    let started = std::time::Instant::now();
    for index in 0..samples {
        if pending.len() >= concurrency as usize {
            records.push(
                pending
                    .join_next()
                    .await
                    .context("benchmark task missing")??,
            );
        }
        pending.spawn(benchmark_sample(api.clone(), template.clone(), index));
    }
    while let Some(record) = pending.join_next().await {
        records.push(record?);
    }
    records.sort_by_key(|r| r["index"].as_u64());
    let elapsed = started.elapsed().as_secs_f64();
    let success = records.iter().filter(|r| r["success"] == true).count();
    let summarize = |name: &str| {
        latency_summary(
            records
                .iter()
                .filter(|r| r["success"] == true)
                .filter_map(|r| r[name].as_f64())
                .collect(),
        )
    };
    let ready = summarize("ready_ms");
    let threshold_passed =
        max_p99_ready_ms.map(|max| ready["p99"].as_f64().is_some_and(|p99| p99 <= max as f64));
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
        "schema_version": 1, "client_version": env!("CARGO_PKG_VERSION"), "environment": environment,
        "client_os": std::env::consts::OS, "client_arch": std::env::consts::ARCH,
        "client_debug_assertions": cfg!(debug_assertions), "finished_at": chrono::Utc::now().to_rfc3339(),
            "template": template, "requested_samples": samples, "concurrency": concurrency,
            "template_metadata": template_metadata, "template_metadata_error": template_metadata_error,
            "require_snapshot": require_snapshot,
            "successful_samples": success, "failed_samples": samples as usize - success,
            "elapsed_seconds": elapsed, "completed_lifecycles_per_second": success as f64 / elapsed,
            "readiness": "creation followed by /bin/sh producing a checked unique marker",
            "create_ms": summarize("create_ms"), "exec_ms": summarize("exec_ms"), "ready_ms": ready,
            "max_p99_ready_ms": max_p99_ready_ms, "threshold_passed": threshold_passed,
            "samples": records,
        }))?
    );
    Ok(
        if success == samples as usize && threshold_passed != Some(false) {
            0
        } else {
            1
        },
    )
}

#[cfg(test)]
mod tests {
    /// A tar of `(path, mtime, data)`, in the order given.
    fn tar_of(files: &[(&str, u64, &[u8])]) -> Vec<u8> {
        let mut out = tar::Builder::new(Vec::new());
        for (path, mtime, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_mtime(*mtime);
            header.set_uid(1000);
            header.set_mode(0o755);
            header.set_size(data.len() as u64);
            out.append_data(&mut header, path, &data[..]).unwrap();
        }
        out.into_inner().unwrap()
    }

    #[test]
    fn the_same_files_make_the_same_tar_whatever_their_times_and_order() {
        let a = reproducible(&tar_of(&[("app/b", 5, b"two"), ("app/a", 9, b"one")])).unwrap();
        let b = reproducible(&tar_of(&[("app/a", 1, b"one"), ("app/b", 2, b"two")])).unwrap();
        assert_eq!(a, b);
        let paths: Vec<String> = tar::Archive::new(&a[..])
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(paths, ["app/a", "app/b"]);
        let changed = reproducible(&tar_of(&[("app/a", 1, b"ONE"), ("app/b", 2, b"two")])).unwrap();
        assert_ne!(a, changed);
    }

    #[test]
    fn run_volume_takes_a_name_and_refuses_a_host_path() {
        assert_eq!(
            disk_mount("data:/var/lib/app").unwrap(),
            ("data".to_string(), "/var/lib/app".to_string())
        );
        for bad in [
            "/srv/data:/data",
            "./data:/data",
            "C:\\data:/data",
            "data",
            "data:relative",
        ] {
            assert!(disk_mount(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stdin_is_bounded_and_piped_through_base64() {
        assert_eq!(with_stdin("exec 'cat'", None), "exec 'cat'");
        assert_eq!(
            with_stdin("exec 'cat'", Some(b"hi\n")),
            "echo 'aGkK' | /bin/busybox base64 -d | exec 'cat'"
        );
        assert!(read_stdin_bounded(std::io::Cursor::new(vec![0u8; MAX_STDIN])).is_ok());
        assert!(read_stdin_bounded(std::io::Cursor::new(vec![0u8; MAX_STDIN + 1])).is_err());
    }

    #[test]
    fn a_project_joins_a_network_only_when_its_name_is_a_tag() {
        assert!(project_is_network_tag("team-1"));
        assert!(!project_is_network_tag("my_app"));
        assert!(!project_is_network_tag("-x"));
        assert!(!project_is_network_tag(&"a".repeat(64)));
        let line = search_domain_line("team");
        assert!(line.contains("search team.ih2.internal"));
        assert!(line.contains("/proc/net/pnp"));
    }

    #[test]
    fn copy_from_names_an_earlier_stage_by_name_or_number_only() {
        let plans = crate::dockerfile::parse_stages(
            "FROM a AS Build\nRUN x\nFROM b\nRUN y\nFROM c\n",
            &Default::default(),
        )
        .unwrap();
        assert_eq!(stage_named(&plans, 2, "build").unwrap(), 0);
        assert_eq!(stage_named(&plans, 2, "1").unwrap(), 1);
        assert!(stage_named(&plans, 2, "2").is_err());
        assert!(stage_named(&plans, 1, "nginx:latest").is_err());
    }

    #[test]
    fn a_detached_line_backgrounds_and_quotes_the_command() {
        let line = detached_line(&["sh".into(), "-c".into(), "echo 'hi'".into()]).unwrap();
        assert!(line.starts_with("nohup sh -c 'exec "), "{line}");
        assert!(
            line.ends_with(">/tmp/ih-compose.log 2>&1 </dev/null &"),
            "{line}"
        );
        assert!(line.contains(r"'\''hi'\''"), "{line}");
        assert!(detached_line(&[]).is_err());
    }

    #[test]
    fn a_registry_login_needs_both_flags_and_a_set_variable() {
        let args = |user: Option<&str>, var: Option<&str>| RegistryArgs {
            registry_user: user.map(String::from),
            registry_password_env: var.map(String::from),
        };
        let set = |_: &str| Some("s3cret".to_string());
        assert_eq!(args(None, None).login(set).unwrap(), None);
        assert_eq!(
            args(Some("bob"), Some("REG_PW")).login(set).unwrap(),
            Some(("bob".to_string(), "s3cret".to_string()))
        );
        assert!(args(Some("bob"), None).login(set).is_err());
        assert!(args(None, Some("REG_PW")).login(set).is_err());
        assert!(args(Some("bob"), Some("1BAD")).login(set).is_err());
        assert!(args(Some("bob"), Some("A-B")).login(set).is_err());
        assert!(args(Some(""), Some("REG_PW")).login(set).is_err());
        let unset = args(Some("bob"), Some("REG_PW"))
            .login(|_| None)
            .unwrap_err();
        let empty = args(Some("bob"), Some("REG_PW"))
            .login(|_| Some(String::new()))
            .unwrap_err();
        assert!(unset.to_string().contains("unset or empty"), "{unset}");
        assert!(empty.to_string().contains("unset or empty"), "{empty}");
        // The password is never in an error.
        for e in [unset, empty] {
            assert!(!format!("{e:#}").contains("s3cret"));
        }
    }

    #[test]
    fn an_images_template_name_is_valid_and_distinct() {
        let a = image_template("python:3.12-slim");
        let b = image_template("python:3.12_slim");
        assert!(a.starts_with("oci-python-3.12-slim-"), "{a}");
        assert_ne!(a, b, "the hash keeps look-alikes apart");
        for name in [&a, &image_template("ghcr.io/org/app@sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")] {
            assert!(name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)), "{name}");
        }
    }

    #[test]
    fn a_command_replaces_cmd_and_keeps_the_entrypoint() {
        let words = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let launch = json!({"entrypoint": ["python", "-m"], "cmd": ["http.server"]});
        assert_eq!(
            launch_command(&launch, &[]).unwrap(),
            words(&["python", "-m", "http.server"])
        );
        assert_eq!(
            launch_command(&launch, &words(&["pip"])).unwrap(),
            words(&["python", "-m", "pip"])
        );
        let cmd_only = json!({"entrypoint": [], "cmd": ["sh"]});
        assert_eq!(
            launch_command(&cmd_only, &words(&["echo", "hi"])).unwrap(),
            words(&["echo", "hi"])
        );
        assert!(launch_command(&json!({"entrypoint": [], "cmd": []}), &[]).is_err());
    }

    use super::*;
    #[test]
    fn pending_discovery_cli_requires_node_and_accepts_cursor() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            vm: VmArgs,
        }
        assert!(Command::try_parse_from(["ih", "pending-registrations"]).is_err());
        let parsed = Command::try_parse_from([
            "ih",
            "pending-registrations",
            "--node-id",
            "node-a",
            "--after",
            "sbx-001",
        ])
        .unwrap();
        assert!(
            matches!(parsed.vm.command,VmCommand::PendingRegistrations { node_id,after } if node_id=="node-a" && after.as_deref()==Some("sbx-001"))
        );
    }

    #[test]
    fn volume_rotate_cli_takes_a_valid_volume_id() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            vm: VmArgs,
        }
        let parsed = Command::try_parse_from(["ih", "volume", "rotate", "vol-owned"]).unwrap();
        assert!(
            matches!(parsed.vm.command, VmCommand::Volume { command: VolumeCommand::Rotate { ref id } } if id == "vol-owned")
        );
        assert!(Command::try_parse_from(["ih", "volume", "rotate"]).is_err());
        assert!(Command::try_parse_from(["ih", "volume", "rotate", "../escape"]).is_err());
    }

    #[test]
    fn reconciliation_cli_requires_explicit_node() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            vm: VmArgs,
        }
        assert!(Command::try_parse_from(["ih", "reconcile-registration", "sandbox-a"]).is_err());
        let parsed = Command::try_parse_from([
            "ih",
            "reconcile-registration",
            "sandbox-a",
            "--node-id",
            "node-a",
        ])
        .unwrap();
        assert!(
            matches!(parsed.vm.command,VmCommand::ReconcileRegistration { id,node_id } if id=="sandbox-a" && node_id=="node-a")
        );
    }

    #[test]
    fn owner_adoption_cli_requires_valid_explicit_principal() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            vm: VmArgs,
        }
        let parsed = Command::try_parse_from([
            "ih",
            "adopt-owner",
            "sandbox-a",
            "--principal-id",
            "team.user-1_2",
        ])
        .unwrap();
        assert!(
            matches!(parsed.vm.command,VmCommand::AdoptOwner { principal_id,.. } if principal_id=="team.user-1_2")
        );
        assert!(Command::try_parse_from(["ih", "adopt-owner", "sandbox-a"]).is_err());
        for value in ["", "a/b", "a b", "alice@example.com", "é"] {
            assert!(Command::try_parse_from([
                "ih",
                "adopt-owner",
                "sandbox-a",
                "--principal-id",
                value
            ])
            .is_err());
        }
        assert!(parse_owner_label(&"a".repeat(129)).is_err());
        assert!(parse_owner_label(&"a".repeat(128)).is_ok());
    }

    #[test]
    fn web_sharing_cli_validates_revision_grants_and_no_owner_override() {
        use clap::Parser;
        #[derive(clap::Parser)]
        struct Command {
            #[command(flatten)]
            vm: VmArgs,
        }
        let revision = "12345678-1234-4234-8234-123456789abc";
        assert!(Command::try_parse_from(["ih", "web-sharing", "show", "guest"]).is_ok());
        assert!(Command::try_parse_from([
            "ih",
            "web-sharing",
            "replace",
            "guest",
            "--request",
            "sharing.json"
        ])
        .is_ok());
        assert!(Command::try_parse_from([
            "ih",
            "web-sharing",
            "revoke",
            "guest",
            "--revision",
            revision
        ])
        .is_ok());
        for args in [
            vec!["ih", "web-sharing", "revoke", "guest", "--revision", "bad"],
            vec![
                "ih",
                "web-sharing",
                "revoke",
                "guest",
                "--revision",
                revision,
                "--owner-id",
                "other",
            ],
        ] {
            assert!(Command::try_parse_from(args).is_err());
        }
        let body = json!({"expectedRevision":null,"revision":revision,"grants":[{"subject":"alice","expires_at":100}]});
        assert_eq!(
            validate_sharing_request(&serde_json::to_vec(&body).unwrap()).unwrap(),
            body
        );
        for grant in [
            json!({"subject":"*","expires_at":100}),
            json!({"subject":"alice","expires_at":0}),
            json!({"subject":"alice","expires_at":100,"owner":"other"}),
        ] {
            let mut bad = body.clone();
            bad["grants"] = json!([grant]);
            assert!(validate_sharing_request(&serde_json::to_vec(&bad).unwrap()).is_err());
        }
        let mut bad = body.clone();
        bad["grants"] = json!([body["grants"][0], body["grants"][0]]);
        assert!(validate_sharing_request(&serde_json::to_vec(&bad).unwrap()).is_err());
        assert!(validate_sharing_request(&vec![b' '; 65537]).is_err());
    }
    #[tokio::test]
    async fn web_sharing_cli_sends_exact_retry_payload_and_hides_server_errors() {
        use axum::{extract::Json, http::HeaderMap, routing::put, Router};
        struct Owned(tokio::task::JoinHandle<()>);
        impl Drop for Owned {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let revision = "12345678-1234-4234-8234-123456789abc";
        let expected = json!({"expectedRevision":null,"revision":revision,"grants":[{"subject":"alice","expires_at":100}]});
        let stored = expected.clone();
        let app = Router::new().route(
            "/sandboxes/guest/web-sharing",
            put(move |headers: HeaderMap, Json(body): Json<Value>| {
                let expected = stored.clone();
                async move {
                    assert_eq!(headers["x-api-key"], "cli-secret");
                    assert!(!headers.contains_key("x-ih2-sandbox-owner"));
                    if body["grants"].as_array().unwrap().is_empty() {
                        (
                            axum::http::StatusCode::FORBIDDEN,
                            Json(json!({"error":"cli-secret reflected"})),
                        )
                    } else {
                        assert_eq!(body, expected);
                        (axum::http::StatusCode::OK, Json(body))
                    }
                }
            })
            .get(|| async { Json(json!({"padding":"x".repeat(65536)})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut server = Owned(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        let api = Api::new(&format!("http://{address}"), 5, Some("cli-secret".into())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let request = dir.path().join("request.json");
        std::fs::write(&request, serde_json::to_vec(&expected).unwrap()).unwrap();
        for _ in 0..2 {
            assert_eq!(
                web_sharing(
                    &api,
                    WebSharingCommand::Replace {
                        id: "guest".into(),
                        request: request.clone()
                    }
                )
                .await
                .unwrap(),
                expected
            );
        }
        let error = web_sharing(
            &api,
            WebSharingCommand::Revoke {
                id: "guest".into(),
                expected_revision: None,
                revision: revision.into(),
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("403"));
        assert!(!error.contains("cli-secret"));
        let error = web_sharing(&api, WebSharingCommand::Show { id: "guest".into() })
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("byte limit"));
        server.0.abort();
        let _ = (&mut server.0).await;
    }

    #[test]
    fn public_port_cli_validates_destination_and_protocol_without_owner_override() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            vm: VmArgs,
        }
        let parsed = Command::try_parse_from([
            "ih",
            "public-ports",
            "expose",
            "sandbox-a",
            "--port",
            "18082",
        ])
        .unwrap();
        assert!(matches!(
            parsed.vm.command,
            VmCommand::PublicPorts {
                command: PublicPortCommand::Expose {
                    port: 18082,
                    protocol: PublicPortProtocol::Tcp,
                    ..
                }
            }
        ));
        for protocol in ["tcp", "udp", "both"] {
            assert!(Command::try_parse_from([
                "ih",
                "public-ports",
                "expose",
                "sandbox-a",
                "--port",
                "65535",
                "--protocol",
                protocol
            ])
            .is_ok());
        }
        for arguments in [
            vec!["ih", "public-ports", "expose", "sandbox-a", "--port", "0"],
            vec![
                "ih",
                "public-ports",
                "remove",
                "sandbox-a",
                "--port",
                "65536",
            ],
            vec![
                "ih",
                "public-ports",
                "expose",
                "sandbox-a",
                "--port",
                "1",
                "--protocol",
                "udp6",
            ],
            vec![
                "ih",
                "public-ports",
                "expose",
                "sandbox-a",
                "--port",
                "1",
                "--owner-id",
                "other",
            ],
        ] {
            assert!(Command::try_parse_from(arguments).is_err());
        }
        assert!(Command::try_parse_from(["ih", "public-ports", "list", "sandbox-a"]).is_ok());
    }

    #[tokio::test]
    async fn public_port_cli_uses_bounded_json_and_does_not_echo_server_error_bodies() {
        use axum::{extract::Json, http::HeaderMap, routing::put, Router};
        struct Owned(tokio::task::JoinHandle<()>);
        impl Drop for Owned {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let app = Router::new()
            .route(
                "/sandboxes/sandbox-a/public-ports/18082",
                put(|headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(headers["x-api-key"], "owned-cli-secret");
                    assert!(!headers.contains_key("x-ih2-sandbox-owner"));
                    assert_eq!(body, json!({"protocol":"both"}));
                    (
                        axum::http::StatusCode::FORBIDDEN,
                        "owned-cli-secret reflected by server",
                    )
                }),
            )
            .route(
                "/sandboxes/sandbox-a/public-ports",
                axum::routing::get(|| async { Json(json!({"padding":"x".repeat(16384)})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut server = Owned(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        let api = Api::new(
            &format!("http://{address}"),
            5,
            Some("owned-cli-secret".into()),
        )
        .unwrap();
        let error = public_ports(
            &api,
            PublicPortCommand::Expose {
                id: "sandbox-a".into(),
                port: 18082,
                protocol: PublicPortProtocol::Both,
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("403"));
        assert!(!error.contains("owned-cli-secret"));
        let oversized = public_ports(
            &api,
            PublicPortCommand::List {
                id: "sandbox-a".into(),
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(oversized.contains("byte limit"));
        assert!(!oversized.contains("owned-cli-secret"));
        server.0.abort();
        let _ = (&mut server.0).await;
    }

    #[test]
    fn domain_ownership_cli_accepts_challenge_and_expiry_workflow() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            vm: VmArgs,
        }
        let challenge =
            Command::try_parse_from(["ih", "domain", "challenge", "sandbox-a", "app.example.com"])
                .unwrap();
        assert!(matches!(
            challenge.vm.command,
            VmCommand::Domain {
                command: DomainCommand::Challenge { .. }
            }
        ));
        let bind = Command::try_parse_from([
            "ih",
            "domain",
            "bind",
            "sandbox-a",
            "app.example.com",
            "--port",
            "8080",
            "--challenge-expires-at",
            "1700000600",
        ])
        .unwrap();
        assert!(matches!(
            bind.vm.command,
            VmCommand::Domain {
                command: DomainCommand::Bind {
                    challenge_expires_at: Some(1700000600),
                    port: 8080,
                    ..
                }
            }
        ));
    }

    #[test]
    fn shell_arguments_keep_quotes_empty_values_and_shell_syntax_literal() {
        let args = ["printf", "%s", "a'b", "", "$(touch /tmp/escape); `id`"].map(String::from);
        assert_eq!(
            shell_exec(&args).unwrap(),
            "exec 'printf' '%s' 'a'\\''b' '' '$(touch /tmp/escape); `id`'"
        );
        assert!(shell_exec(&["bad\0argument".into()]).is_err());
    }

    #[test]
    fn percentiles_keep_the_tail_and_empty_samples_are_not_zero() {
        assert!(latency_summary(vec![]).is_null());
        let summary = latency_summary(vec![1.0, 2.0, 100.0]);
        assert_eq!(summary["p50"], 2.0);
        assert_eq!(summary["p99"], 100.0);
    }

    #[tokio::test]
    async fn failed_readiness_still_deletes_the_sandbox() {
        use axum::{
            extract::State,
            routing::{delete, post},
            Router,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let deleted = Arc::new(AtomicBool::new(false));
        let app = Router::new()
            .route(
                "/v2/sandboxes",
                post(|| async { axum::Json(json!({"sandboxID": "test-vm"})) }),
            )
            .route(
                "/sandboxes/test-vm/exec",
                post(|| async {
                    axum::Json(
                        json!({"exit_code": 0, "timed_out": false, "stdout": "wrong marker"}),
                    )
                }),
            )
            .route(
                "/sandboxes/test-vm",
                delete(|State(deleted): State<Arc<AtomicBool>>| async move {
                    deleted.store(true, Ordering::SeqCst);
                    axum::http::StatusCode::NO_CONTENT
                }),
            )
            .with_state(deleted.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let api = Api::new(&format!("http://{addr}"), 5, None).unwrap();
        let record = benchmark_sample(api, "base".into(), 0).await;
        assert_eq!(record["success"], false);
        assert!(deleted.load(Ordering::SeqCst));
        server.abort();
    }

    #[test]
    fn guest_failure_and_timeout_are_not_success() {
        assert_eq!(exec_exit_code(&json!({"exit_code": 7}), false).unwrap(), 7);
        assert_eq!(
            exec_exit_code(&json!({"exit_code": null}), false).unwrap(),
            1
        );
        assert_eq!(exec_exit_code(&json!({"exit_code": 0}), true).unwrap(), 124);
        assert!(exec_exit_code(&json!({"exit_code": 999}), false).is_err());
    }

    #[tokio::test]
    async fn sends_api_key_and_body_and_reports_server_errors() {
        use axum::{extract::Json, http::HeaderMap, routing::post, Router};
        let app = Router::new().route(
            "/v2/sandboxes",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["x-api-key"], "test-key");
                assert_eq!(body["templateID"], "python");
                (axum::http::StatusCode::CONFLICT, "template is not ready")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let api = Api::new(&format!("http://{addr}"), 5, Some("test-key".into())).unwrap();
        let error = api
            .request(
                Method::POST,
                &["v2", "sandboxes"],
                Some(json!({"templateID": "python"})),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("409"));
        assert!(error.contains("template is not ready"));
        server.abort();
    }
}
