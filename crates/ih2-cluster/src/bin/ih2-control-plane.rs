//! A stateless control plane for a cluster of `ih2-sandboxd` nodes.
//!
//! ```text
//! ih2-control-plane --store redis://127.0.0.1:6379 --port 5980 --proxy-port 5981 \
//!     --api-key "$E2B_API_KEY" --cluster-token "$IH2_CLUSTER_TOKEN"
//! ```
//!
//! Run as many as you like against one store. Point the E2B SDK at any of
//! them: `E2B_API_URL=http://host:5980 E2B_SANDBOX_URL=http://host:5981`.

use std::sync::Arc;
use std::time::Duration;

use ih2_cluster::control::{self, ClusterRoutes, ControlConfig, ControlPlane};
use ih2_cluster::store;

struct Options {
    store: String,
    namespace: String,
    port: u16,
    proxy_port: u16,
    api_key: Option<String>,
    api_keys_file: Option<String>,
    native_port_range: Option<ih2_cluster::ports::PublicPortRange>,
    /// `--admission-wait SECS`: creates that find no room wait in line up to
    /// this long; see `ih2_cluster::admission`. Off without it.
    admission_wait: Option<Duration>,
    /// `--admission-queue-max N`: tickets the line holds at once.
    admission_queue_max: Option<usize>,
    /// `--admission-ticket-ttl SECS`: how long a ticket keeps its place.
    admission_ticket_ttl: Option<Duration>,
    web_access_file: Option<String>,
    domain_verification_file: Option<String>,
    cluster_token: Option<String>,
    reap_interval: Duration,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    tls_bundle_file: Option<String>,
    api_tls_cert: Option<String>,
    api_tls_key: Option<String>,
    /// Mutual TLS to nodes: the CA, this instance's client certificate and
    /// key, and the name nodes' certificates carry.
    mtls_ca: Option<String>,
    mtls_cert: Option<String>,
    mtls_key: Option<String>,
    mtls_node_name: String,
    /// Prefixes teams' own telemetry may be sent under; see `team_telemetry`.
    team_otlp_endpoints: Vec<String>,
    identity_issuer: Option<String>,
    /// The longest a key made with `POST /keys` may live, in seconds.
    managed_key_max_ttl_secs: Option<u64>,
    /// The secret managed keys are sealed with; without it they are off.
    managed_key_secret_file: Option<String>,
    /// Refuse to start unless this is the FIPS build and IronCrypto passes its
    /// self-tests and enters approved mode: TLS then offers only FIPS 140-3
    /// approved algorithms. IronCrypto holds no CMVP certificate.
    fips: bool,
    /// `--allow-unauthenticated`: start with no API key and no sign-on, every
    /// caller an administrator.
    allow_unauthenticated: bool,
    /// Single sign-on through an OpenID Connect provider; see `sso_login`.
    sso: SsoOptions,
}

#[derive(Default)]
struct SsoOptions {
    issuer: Option<String>,
    client_id: Option<String>,
    client_secret_file: Option<String>,
    redirect_url: Option<String>,
    members_file: Option<String>,
    session_key_file: Option<String>,
    provider_ca: Option<String>,
    session_hours: Option<u64>,
    /// Sign people in on private guest URLs too; see `sso_guest`.
    guest_urls: bool,
    /// The domains guest URLs are under (`{port}-{sandbox}.{domain}`).
    guest_domains: Vec<String>,
}

fn parse() -> Result<Options, String> {
    let mut opts = Options {
        store: "memory:".to_string(),
        namespace: "default".to_string(),
        port: 5980,
        proxy_port: 5981,
        // From the environment by default, so a key need not sit in `ps`.
        api_key: std::env::var("IH2_API_KEY").ok().filter(|k| !k.is_empty()),
        api_keys_file: None,
        native_port_range: None,
        admission_wait: None,
        admission_queue_max: None,
        admission_ticket_ttl: None,
        web_access_file: None,
        domain_verification_file: None,
        cluster_token: std::env::var("IH2_CLUSTER_TOKEN")
            .ok()
            .filter(|k| !k.is_empty()),
        reap_interval: Duration::from_secs(5),
        tls_cert: None,
        tls_key: None,
        tls_bundle_file: None,
        api_tls_cert: None,
        api_tls_key: None,
        mtls_ca: None,
        mtls_cert: None,
        mtls_key: None,
        mtls_node_name: ih2_cluster::mtls::DEFAULT_NODE_NAME.to_string(),
        team_otlp_endpoints: Vec::new(),
        identity_issuer: None,
        managed_key_max_ttl_secs: None,
        managed_key_secret_file: None,
        fips: false,
        allow_unauthenticated: false,
        sso: SsoOptions::default(),
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut value = || {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--store" => opts.store = value()?,
            "--namespace" => opts.namespace = value()?,
            "--port" => opts.port = value()?.parse().map_err(|e| format!("--port: {e}"))?,
            "--proxy-port" => {
                opts.proxy_port = value()?.parse().map_err(|e| format!("--proxy-port: {e}"))?;
            }
            "--api-key" => opts.api_key = Some(value()?),
            "--api-keys-file" => opts.api_keys_file = Some(value()?),
            "--native-port-range" => {
                let raw = value()?;
                let (first, last) = raw
                    .split_once('-')
                    .ok_or("--native-port-range requires FIRST-LAST")?;
                let first = first
                    .parse::<u16>()
                    .map_err(|_| "invalid native port range")?;
                let last = last
                    .parse::<u16>()
                    .map_err(|_| "invalid native port range")?;
                opts.native_port_range = Some(
                    ih2_cluster::ports::PublicPortRange::new(first, last)
                        .map_err(|_| "invalid native port range")?,
                );
            }
            "--admission-wait" => {
                opts.admission_wait = Some(Duration::from_secs(
                    value()?
                        .parse()
                        .map_err(|e| format!("--admission-wait: {e}"))?,
                ));
            }
            "--admission-queue-max" => {
                opts.admission_queue_max = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("--admission-queue-max: {e}"))?,
                );
            }
            "--admission-ticket-ttl" => {
                opts.admission_ticket_ttl = Some(Duration::from_secs(
                    value()?
                        .parse()
                        .map_err(|e| format!("--admission-ticket-ttl: {e}"))?,
                ));
            }
            "--web-access-file" => opts.web_access_file = Some(value()?),
            "--domain-verification-file" => opts.domain_verification_file = Some(value()?),
            "--cluster-token" => opts.cluster_token = Some(value()?),
            "--reap-interval" => {
                opts.reap_interval = Duration::from_secs(
                    value()?
                        .parse()
                        .map_err(|e| format!("--reap-interval: {e}"))?,
                );
            }
            "--tls-cert" => opts.tls_cert = Some(value()?),
            "--tls-key" => opts.tls_key = Some(value()?),
            "--tls-bundle-file" => opts.tls_bundle_file = Some(value()?),
            "--api-tls-cert" => opts.api_tls_cert = Some(value()?),
            "--api-tls-key" => opts.api_tls_key = Some(value()?),
            "--mtls-ca" => opts.mtls_ca = Some(value()?),
            "--mtls-cert" => opts.mtls_cert = Some(value()?),
            "--mtls-key" => opts.mtls_key = Some(value()?),
            "--mtls-node-name" => opts.mtls_node_name = value()?,
            "--team-otlp-endpoint" => {
                let prefix = value()?;
                let parsed = reqwest::Url::parse(&prefix)
                    .map_err(|e| format!("--team-otlp-endpoint {prefix}: {e}"))?;
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                    return Err(format!(
                        "--team-otlp-endpoint {prefix}: an http or https URL with a host"
                    ));
                }
                opts.team_otlp_endpoints.push(prefix);
            }
            "--identity-issuer" => opts.identity_issuer = Some(value()?),
            "--managed-key-max-ttl-secs" => {
                opts.managed_key_max_ttl_secs = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("--managed-key-max-ttl-secs: {e}"))?,
                );
            }
            "--managed-key-secret-file" => opts.managed_key_secret_file = Some(value()?),
            "--fips" => opts.fips = true,
            "--allow-unauthenticated" => opts.allow_unauthenticated = true,
            "--sso-issuer" => opts.sso.issuer = Some(value()?),
            "--sso-client-id" => opts.sso.client_id = Some(value()?),
            "--sso-client-secret-file" => opts.sso.client_secret_file = Some(value()?),
            "--sso-redirect-url" => opts.sso.redirect_url = Some(value()?),
            "--sso-members-file" => opts.sso.members_file = Some(value()?),
            "--sso-session-key-file" => opts.sso.session_key_file = Some(value()?),
            "--sso-provider-ca" => opts.sso.provider_ca = Some(value()?),
            "--sso-guest-urls" => opts.sso.guest_urls = true,
            "--guest-domain" => opts.sso.guest_domains.push(value()?),
            "--sso-session-hours" => {
                opts.sso.session_hours = Some(
                    value()?
                        .parse()
                        .ok()
                        .filter(|h| (1..=168).contains(h))
                        .ok_or("--sso-session-hours: 1 to 168")?,
                );
            }
            "--help" | "-h" => {
                println!(
                    "usage: ih2-control-plane [--store memory:|redis://host:port] [--namespace N] \
                     [--port N] [--proxy-port N] [--api-key K] [--cluster-token T] \
                     [--api-keys-file F] [--native-port-range FIRST-LAST] [--reap-interval SECS] [--tls-cert F --tls-key F] \
                     [--admission-wait SECS [--admission-queue-max N] [--admission-ticket-ttl SECS]] \
                     [--tls-bundle-file F] [--api-tls-cert F --api-tls-key F] \
                     [--mtls-ca F --mtls-cert F --mtls-key F [--mtls-node-name N]] \
                     [--identity-issuer URL] [--managed-key-max-ttl-secs N] [--managed-key-secret-file F] [--web-access-file F] [--domain-verification-file F] \
                     [--team-otlp-endpoint URL]... \
                     [--sso-issuer URL --sso-client-id ID --sso-redirect-url URL \
                     --sso-members-file F --sso-session-key-file F [--sso-client-secret-file F] \
                     [--sso-provider-ca F] [--sso-session-hours N] \
                     [--sso-guest-urls --guest-domain DOMAIN [--guest-domain DOMAIN]...]]\n\
                     [--allow-unauthenticated]\n\
                     Without an API key, an --api-keys-file or --sso-*, it refuses to start unless \
                     --allow-unauthenticated is given.\n\
                     IH2_API_KEY and IH2_CLUSTER_TOKEN are read from the environment too."
                );
                std::process::exit(0);
            }
            other => return Err(format!("unrecognised argument {other}")),
        }
        i += 1;
    }
    if opts.tls_bundle_file.is_some() && (opts.tls_cert.is_some() || opts.tls_key.is_some()) {
        return Err("--tls-bundle-file cannot be combined with --tls-cert or --tls-key".into());
    }
    Ok(opts)
}

/// The provider, from the `--sso-*` options: discovered, with its members and
/// the session key read from their files.
async fn sso(
    issuer: String,
    opts: &SsoOptions,
) -> Result<ih2_cluster::sso_login::SsoLogin, String> {
    let need = |value: &Option<String>, flag: &str| {
        value
            .clone()
            .ok_or_else(|| format!("--sso-issuer needs {flag}"))
    };
    let client_id = need(&opts.client_id, "--sso-client-id")?;
    let redirect_url = need(&opts.redirect_url, "--sso-redirect-url")?;
    let members_file = need(&opts.members_file, "--sso-members-file")?;
    let key_file = need(&opts.session_key_file, "--sso-session-key-file")?;
    let members =
        ih2_cluster::sso::Members::from_json(&ih2_cluster::keys::read_policy_file(&members_file)?)?;
    let key = std::fs::read(&key_file)
        .map_err(|_| "could not read the SSO session key file".to_string())?;
    let key = ih2_cluster::sso::SessionKey::new(key).map_err(|e| e.to_string())?;
    let client_secret = match &opts.client_secret_file {
        Some(path) => Some(zeroize::Zeroizing::new(
            std::fs::read_to_string(path)
                .map_err(|_| "could not read the SSO client secret file".to_string())?
                .trim_end()
                .to_string(),
        )),
        None => None,
    };
    let provider_ca_pem = match &opts.provider_ca {
        Some(path) => Some(std::fs::read(path).map_err(|e| format!("{path}: {e}"))?),
        None => None,
    };
    ih2_cluster::sso_login::SsoLogin::discover(
        ih2_cluster::sso_login::SsoConfig {
            issuer,
            client_id,
            client_secret,
            redirect_url,
            session_ttl: Duration::from_secs(opts.session_hours.unwrap_or(12) * 3600),
            provider_ca_pem,
        },
        members,
        key,
    )
    .await
}

/// Whether the control plane may start. With no way to tell callers apart (no
/// `--api-key`/`IH2_API_KEY`, no non-empty `--api-keys-file`, no `--sso-*`)
/// every caller is an administrator, so it starts that way only when asked
/// for in as many words. Managed keys do not count: they are minted by an
/// administrator, so on their own they authenticate nobody.
fn startup_authentication(authenticates: bool, allow_unauthenticated: bool) -> Result<(), String> {
    if authenticates || allow_unauthenticated {
        return Ok(());
    }
    Err(
        "no API key is configured, so every caller who can reach this control plane would be an \
         administrator: they could create, read and delete every sandbox, machine, volume and \
         key. Give it an --api-key (or IH2_API_KEY), an --api-keys-file, or single sign-on \
         (--sso-issuer), or pass --allow-unauthenticated if that is what you mean"
            .to_string(),
    )
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let opts = match parse() {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("ih2-control-plane: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    // FIPS mode: refuse to run a build that only claims it.
    if opts.fips || std::env::var("IH2_FIPS").is_ok_and(|v| v == "1") {
        if let Err(e) = ih2_tls::require_fips() {
            eprintln!("ih2-control-plane: {e}");
            return std::process::ExitCode::FAILURE;
        }
        eprintln!("ih2-control-plane: FIPS mode: IronCrypto in approved mode, TLS with approved algorithms only (not a validated module)");
    }
    let api_keys = match opts
        .api_keys_file
        .as_ref()
        .map(|path| {
            ih2_cluster::keys::read_policy_file(path)
                .and_then(|json| ih2_cluster::keys::ApiKeyPolicy::from_json(&json))
        })
        .transpose()
    {
        Ok(keys) => keys.unwrap_or_default(),
        Err(error) => {
            eprintln!("ih2-control-plane: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Err(error) =
        ih2_cluster::keys::ApiKeyPolicy::validate_legacy_admin(&api_keys, opts.api_key.as_deref())
    {
        eprintln!("ih2-control-plane: {error}");
        return std::process::ExitCode::FAILURE;
    }
    let access_audit = match ih2_cluster::audit::AccessAudit::from_env() {
        Ok(audit) => audit,
        Err(error) => {
            eprintln!("ih2-control-plane: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let store = match store::open(&opts.store, &opts.namespace).await {
        Ok(store) => store,
        Err(e) => {
            eprintln!("ih2-control-plane: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let authenticates = opts.api_key.is_some() || !api_keys.is_empty() || opts.sso.issuer.is_some();
    if let Err(error) = startup_authentication(authenticates, opts.allow_unauthenticated) {
        eprintln!("ih2-control-plane: {error}");
        return std::process::ExitCode::FAILURE;
    }
    if !authenticates {
        // `startup_authentication` refused this unless it was asked for; say
        // so, every time it starts, where it will be read.
        tracing::warn!(
            "--allow-unauthenticated: this control plane has no API key and no sign-on, so \
             everyone who can reach port {} (and the envd proxy on {}) is an administrator: \
             they can create, read and delete every sandbox, machine, volume and key",
            opts.port,
            opts.proxy_port
        );
    }

    let domain_verification = match opts.domain_verification_file.as_deref() {
        None => None,
        Some(path) => match ih2_cluster::domain_verification::DomainVerification::load(
            std::path::Path::new(path),
        ) {
            Ok(policy) if policy.namespace() == opts.namespace => Some(policy),
            Ok(_) => {
                eprintln!("ih2-control-plane: DNS verification namespace must match --namespace");
                return std::process::ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("ih2-control-plane: DNS verification: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
    };

    // Mutual TLS to nodes, all three files or none: half a configuration
    // is a mistake, and falling back to plaintext is the wrong way to say so.
    let mtls = match (&opts.mtls_ca, &opts.mtls_cert, &opts.mtls_key) {
        (None, None, None) => None,
        (Some(ca), Some(cert), Some(key)) => match ih2_cluster::mtls::Mtls::load(
            std::path::Path::new(ca),
            std::path::Path::new(cert),
            std::path::Path::new(key),
            &opts.mtls_node_name,
        ) {
            Ok(mtls) => Some(mtls),
            Err(e) => {
                eprintln!("ih2-control-plane: mTLS: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
        _ => {
            eprintln!("ih2-control-plane: --mtls-ca, --mtls-cert and --mtls-key go together");
            return std::process::ExitCode::FAILURE;
        }
    };
    if mtls.is_none() {
        tracing::warn!(
            "no --mtls-*: nodes are reached in plaintext, the cluster token and envd \
             traffic with them"
        );
    }

    // Envd traffic, routed to whichever node holds the sandbox.
    let web_access = match &opts.web_access_file {
        None => None,
        Some(path) => {
            if opts.tls_cert.is_none() || opts.tls_key.is_none() || mtls.is_none() {
                eprintln!("ih2-control-plane: --web-access-file requires proxy TLS and node mTLS");
                return std::process::ExitCode::FAILURE;
            }
            let policy = ih2_cluster::keys::read_policy_file(path)
                .and_then(|json| ih2_cluster::web_access::WebAccessPolicy::from_json(&json));
            match policy {
                Ok(policy) => Some(Arc::new(policy)),
                Err(error) => {
                    eprintln!("ih2-control-plane: web access policy: {error}");
                    return std::process::ExitCode::FAILURE;
                }
            }
        }
    };
    // Discovered before the proxy starts: guest URLs and the API share it.
    let sso_login = match opts.sso.issuer.clone() {
        Some(issuer) => match sso(issuer, &opts.sso).await {
            Ok(sso) => {
                if let Err(e) = sso.set_guest_domains(&opts.sso.guest_domains) {
                    eprintln!("ih2-control-plane: {e}");
                    return std::process::ExitCode::FAILURE;
                }
                Some(Arc::new(sso))
            }
            Err(e) => {
                eprintln!("ih2-control-plane: SSO: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
        None if opts.sso.client_id.is_some()
            || opts.sso.members_file.is_some()
            || opts.sso.guest_urls =>
        {
            eprintln!("ih2-control-plane: the --sso-* options need --sso-issuer");
            return std::process::ExitCode::FAILURE;
        }
        None => None,
    };
    // A guest URL is named by its first label alone, so which domains those
    // are is the operator's to say: without it a member could be sent to, and
    // a pass believed from, any domain at all.
    if opts.sso.guest_urls && opts.sso.guest_domains.is_empty() {
        eprintln!("ih2-control-plane: --sso-guest-urls needs at least one --guest-domain");
        return std::process::ExitCode::FAILURE;
    }
    if !opts.sso.guest_urls && !opts.sso.guest_domains.is_empty() {
        eprintln!("ih2-control-plane: --guest-domain needs --sso-guest-urls");
        return std::process::ExitCode::FAILURE;
    }
    // `__Host-` cookies are Secure: guest URLs must be served over TLS.
    if opts.sso.guest_urls && opts.tls_cert.is_none() && opts.tls_bundle_file.is_none() {
        eprintln!(
            "ih2-control-plane: --sso-guest-urls needs proxy TLS (--tls-cert or --tls-bundle-file)"
        );
        return std::process::ExitCode::FAILURE;
    }
    // Nodes that hold the cluster token want it proved on their proxy port too.
    let routes = ClusterRoutes::new(Arc::clone(&store), Duration::from_secs(2))
        .with_proxy_token(opts.cluster_token.clone());
    // A machine's proxied port, through this proxy and its logins: nodes are
    // asked who has the machine, over the client the control plane uses.
    let machine_http = match &mtls {
        Some(mtls) => mtls.http_client(),
        None => ih2_tls::http_client_builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| std::io::Error::other(e.to_string())),
    };
    let routes = match machine_http {
        Ok(http) => routes.with_machines(http, opts.cluster_token.clone()),
        Err(e) => {
            eprintln!("ih2-control-plane: a client for machines: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let routes = match &web_access {
        Some(policy) => routes.with_web_access(Arc::clone(policy)),
        None => routes,
    };
    let routes = match (&sso_login, opts.sso.guest_urls) {
        (Some(sso), true) => routes.with_guest_sso(Arc::clone(sso)),
        _ => routes,
    };
    let routes = match &mtls {
        None => Arc::new(routes),
        Some(mtls) => match routes.with_mtls(mtls) {
            Ok(routes) => Arc::new(routes),
            Err(e) => {
                eprintln!("ih2-control-plane: mTLS: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
    };
    let proxy_addr = std::net::SocketAddr::from(([0, 0, 0, 0], opts.proxy_port));
    let tls_bundle = match opts.tls_bundle_file.as_deref() {
        None => None,
        Some(path) => match ih2_api::tls_bundle::TlsBundle::load(std::path::Path::new(path)) {
            Ok(bundle) => Some(bundle),
            Err(e) => {
                eprintln!("ih2-control-plane: TLS bundle: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
    };
    let tls = if let Some(bundle) = &tls_bundle {
        Some(bundle.server_config())
    } else {
        match (&opts.tls_cert, &opts.tls_key) {
            (Some(cert), Some(key)) => match ih2_api::sandbox_proxy::tls_config(
                std::path::Path::new(cert),
                std::path::Path::new(key),
            ) {
                Ok(config) => Some(config),
                Err(e) => {
                    eprintln!("ih2-control-plane: TLS: {e}");
                    return std::process::ExitCode::FAILURE;
                }
            },
            (None, None) => None,
            _ => {
                eprintln!("ih2-control-plane: --tls-cert and --tls-key go together");
                return std::process::ExitCode::FAILURE;
            }
        }
    };
    #[cfg(unix)]
    if let (Some(bundle), Some(path)) = (tls_bundle, opts.tls_bundle_file.clone()) {
        let mut reload = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        {
            Ok(signal) => signal,
            Err(_) => {
                eprintln!("ih2-control-plane: TLS bundle reload signal unavailable");
                return std::process::ExitCode::FAILURE;
            }
        };
        tokio::spawn(async move {
            while reload.recv().await.is_some() {
                let (bundle, path) = (bundle.clone(), path.clone());
                match tokio::task::spawn_blocking(move || {
                    bundle.replace_from_file(std::path::Path::new(&path))
                })
                .await
                {
                    Ok(Ok(())) => tracing::info!("TLS certificate bundle reloaded"),
                    Ok(Err(error)) => {
                        tracing::warn!(%error,"TLS certificate bundle reload rejected; active certificates retained");
                    }
                    Err(_) => tracing::error!(
                        "TLS certificate bundle reload task failed; active certificates retained"
                    ),
                }
            }
        });
    }
    let (_proxy_shutdown, proxy_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let result = match tls {
            Some(config) => {
                ih2_api::sandbox_proxy::serve_tls(proxy_addr, routes, config, proxy_rx).await
            }
            None => ih2_api::sandbox_proxy::serve(proxy_addr, routes, proxy_rx).await,
        };
        if let Err(e) = result {
            tracing::error!("envd proxy on {proxy_addr} stopped: {e}");
        }
    });

    let config = ControlConfig {
        api_key: opts.api_key,
        api_keys,
        access_audit,
        cluster_token: opts.cluster_token,
        proxy_port: opts.proxy_port,
        create_timeout: Duration::from_secs(60),
        identity_issuer: opts.identity_issuer,
    };
    let control = match &mtls {
        None => ControlPlane::new(store, config),
        Some(mtls) => match mtls
            .http_client()
            .and_then(|http| Ok((http, mtls.tcp_http_client()?)))
        {
            Ok((http, tcp_http)) => ControlPlane::with_clients(store, config, http, tcp_http),
            Err(e) => {
                eprintln!("ih2-control-plane: mTLS: {e}");
                return std::process::ExitCode::FAILURE;
            }
        },
    };
    if let Some(secs) = opts.managed_key_max_ttl_secs {
        if let Err(error) = control.set_managed_key_max_ttl(Duration::from_secs(secs)) {
            eprintln!("ih2-control-plane: {error}");
            return std::process::ExitCode::FAILURE;
        }
    }
    // Managed keys live in a store nodes can write to; this secret, which
    // nodes never hold, is what tells a key a control plane made from one a
    // node did. The file's bytes, all of them, are the secret: give every
    // control plane sharing a store the same file.
    match opts.managed_key_secret_file.as_deref() {
        Some(path) => {
            let secret = match std::fs::read(path) {
                Ok(bytes) => zeroize::Zeroizing::new(bytes),
                Err(_) => {
                    eprintln!("ih2-control-plane: could not read the managed key secret file");
                    return std::process::ExitCode::FAILURE;
                }
            };
            if let Err(error) = control.set_managed_key_secret(secret.to_vec()) {
                eprintln!("ih2-control-plane: --managed-key-secret-file: {error}");
                return std::process::ExitCode::FAILURE;
            }
        }
        None => tracing::warn!(
            "no --managed-key-secret-file: managed API keys (/keys) are off, and none authenticates"
        ),
    }
    if let Some(range) = opts.native_port_range {
        if let Err(error) = control.configure_public_ports(range) {
            eprintln!("ih2-control-plane: {error}");
            return std::process::ExitCode::FAILURE;
        }
    }
    match opts.admission_wait {
        Some(wait) => {
            let mut admission = ih2_cluster::admission::AdmissionConfig::waiting(wait);
            if let Some(max) = opts.admission_queue_max {
                admission.max_queued = max;
            }
            if let Some(ttl) = opts.admission_ticket_ttl {
                admission.ticket_ttl = ttl;
            }
            if let Err(error) = control.enable_admission_queue(admission) {
                eprintln!("ih2-control-plane: --admission-wait: {error}");
                return std::process::ExitCode::FAILURE;
            }
        }
        None if opts.admission_queue_max.is_some() || opts.admission_ticket_ttl.is_some() => {
            eprintln!(
                "ih2-control-plane: --admission-queue-max and --admission-ticket-ttl need --admission-wait"
            );
            return std::process::ExitCode::FAILURE;
        }
        None => {}
    }
    if let Some(policy) = domain_verification {
        if let Err(e) = control.require_domain_verification(policy) {
            eprintln!("ih2-control-plane: DNS verification: {e}");
            return std::process::ExitCode::FAILURE;
        }
    }
    #[cfg(unix)]
    if let (Some(path), Some(policy)) = (opts.web_access_file.clone(), web_access) {
        let mut reload = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        {
            Ok(signal) => signal,
            Err(_) => {
                eprintln!("ih2-control-plane: web access reload signal unavailable");
                return std::process::ExitCode::FAILURE;
            }
        };
        tokio::spawn(async move {
            while reload.recv().await.is_some() {
                let path = path.clone();
                let policy = Arc::clone(&policy);
                let result = tokio::task::spawn_blocking(move || {
                    let json = ih2_cluster::keys::read_policy_file(path)?;
                    policy.replace(&json)
                })
                .await;
                match result {
                    Ok(Ok(())) => eprintln!("ih2-control-plane: web access policies reloaded"),
                    Ok(Err(error)) => {
                        eprintln!("ih2-control-plane: web access reload rejected: {error}");
                    }
                    Err(_) => eprintln!("ih2-control-plane: web access reload task failed"),
                }
            }
        });
    }
    #[cfg(unix)]
    if let Some(path) = opts.api_keys_file.clone() {
        let mut reload = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        {
            Ok(signal) => signal,
            Err(error) => {
                eprintln!("ih2-control-plane: policy reload signal: {error}");
                return std::process::ExitCode::FAILURE;
            }
        };
        let policy_control = Arc::clone(&control);
        tokio::spawn(async move {
            while reload.recv().await.is_some() {
                let path = path.clone();
                let control = Arc::clone(&policy_control);
                let result = tokio::task::spawn_blocking(move || {
                    let json = ih2_cluster::keys::read_policy_file(path)?;
                    control.replace_api_key_policies(&json)
                })
                .await;
                match result {
                    Ok(Ok(())) => eprintln!("ih2-control-plane: API key policies reloaded"),
                    Ok(Err(error)) => {
                        eprintln!("ih2-control-plane: API key reload rejected: {error}");
                    }
                    Err(_) => eprintln!("ih2-control-plane: API key reload task failed"),
                }
            }
        });
    }
    if let Some(sso) = sso_login {
        if let Err(e) = control.enable_sso(Arc::clone(&sso)) {
            eprintln!("ih2-control-plane: SSO: {e}");
            return std::process::ExitCode::FAILURE;
        }
        #[cfg(unix)]
        if let Some(path) = opts.sso.members_file.clone() {
            let Ok(mut reload) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            else {
                eprintln!("ih2-control-plane: SSO members reload signal unavailable");
                return std::process::ExitCode::FAILURE;
            };
            tokio::spawn(async move {
                while reload.recv().await.is_some() {
                    let path = path.clone();
                    let sso = Arc::clone(&sso);
                    let result = tokio::task::spawn_blocking(move || {
                        let json = ih2_cluster::keys::read_policy_file(path)?;
                        sso.replace_members(&json)
                    })
                    .await;
                    match result {
                        Ok(Ok(())) => eprintln!("ih2-control-plane: SSO members reloaded"),
                        Ok(Err(e)) => {
                            eprintln!("ih2-control-plane: SSO members reload rejected: {e}");
                        }
                        Err(_) => {
                            eprintln!("ih2-control-plane: SSO members reload task failed");
                        }
                    }
                }
            });
        }
    }
    tokio::spawn(control::reaper(Arc::clone(&control), opts.reap_interval));
    if !opts.team_otlp_endpoints.is_empty() {
        control.allow_team_telemetry(opts.team_otlp_endpoints.clone());
        tokio::spawn(control::push_team_telemetry(Arc::clone(&control)));
    }
    let addr = format!("0.0.0.0:{}", opts.port);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("ih2-control-plane: could not bind {addr}: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    println!(
        "ih2-control-plane: E2B API on {addr}, envd proxy on {proxy_addr}, store {}",
        store::redacted(&opts.store)
    );
    let api_tls = match (&opts.api_tls_cert, &opts.api_tls_key) {
        (None, None) => None,
        (Some(cert), Some(key)) => {
            match ih2_api::tls::build_rustls_config(&ih2_api::tls::TlsConfig {
                cert_path: cert.clone(),
                key_path: key.clone(),
            }) {
                Ok(config) => Some(config),
                Err(error) => {
                    eprintln!("ih2-control-plane: API TLS: {error}");
                    return std::process::ExitCode::FAILURE;
                }
            }
        }
        _ => {
            eprintln!("ih2-control-plane: --api-tls-cert and --api-tls-key go together");
            return std::process::ExitCode::FAILURE;
        }
    };
    let result = match api_tls {
        None => axum::serve(
            axum::serve::ListenerExt::tap_io(listener, ih2_api::tls::configure_api_socket),
            control::router(control),
        )
        .await
        .map_err(|e| e.to_string()),
        Some(config) => ih2_api::tls::serve_tls(
            listener,
            control::router(control),
            tokio_rustls::TlsAcceptor::from(config),
            async {
                let _ = tokio::signal::ctrl_c().await;
            },
        )
        .await
        .map_err(|e| e.to_string()),
    };
    if let Err(e) = result {
        eprintln!("ih2-control-plane: {e}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::startup_authentication;

    #[test]
    fn refuses_to_start_open_unless_asked() {
        // No key source and no flag: refused, naming the flag.
        let error = startup_authentication(false, false).unwrap_err();
        assert!(error.contains("--allow-unauthenticated"), "{error}");
        assert!(error.contains("--api-keys-file"), "{error}");
        // The flag opts in.
        assert!(startup_authentication(false, true).is_ok());
        // A key source starts it, with or without the flag.
        assert!(startup_authentication(true, false).is_ok());
        assert!(startup_authentication(true, true).is_ok());
    }
}
