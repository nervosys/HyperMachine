//! The one place IronHypervisor chooses its TLS.
//!
//! Every TLS endpoint (the API, the sandbox proxy, node mTLS, the egress
//! interception relay, the Redis store) and every outbound HTTPS client asks
//! here. The protocol is rustls; every algorithm under it is IronCrypto's,
//! through [`ic_rustls`]. There is no `ring` and no AWS-LC in the build.
//!
//! - **TLS 1.3 only.** A peer that speaks only TLS 1.2 is refused.
//! - **Post-quantum key exchange first.** SecP384r1MLKEM1024, X25519MLKEM768
//!   and SecP256r1MLKEM768 are offered ahead of the classical groups (P-384,
//!   X25519, P-256), so a peer that has a hybrid gets one. A TLS 1.3 peer with
//!   only classical groups still connects, with classical key exchange: the
//!   Python and Node SDKs on OpenSSL before 3.5 are such peers.
//! - **With the `fips` feature**, only FIPS 140-3 approved suites and groups
//!   are offered: no ChaCha20-Poly1305, no X25519, no X25519MLKEM768.
//!   [`require_fips`] then runs IronCrypto's self-tests and puts it in
//!   approved mode. IronCrypto holds no CMVP certificate, so this is
//!   FIPS-approved algorithms, not a validated module; `docs/FIPS.md` says
//!   what that does and does not give.

use std::sync::{Arc, OnceLock};

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;

#[cfg(feature = "certs")]
pub mod certs;

/// Whether this is the FIPS build.
pub const FIPS_BUILD: bool = cfg!(feature = "fips");

/// The only protocol version any configuration here speaks.
pub static PROTOCOL_VERSIONS: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

fn build_provider() -> CryptoProvider {
    let mut provider =
        ic_rustls::hybrid_preferred_provider::<ic_mlkem::MlKem1024, ic_mlkem::MlKem768>();
    provider
        .cipher_suites
        .retain(|suite| suite.version() == &rustls::version::TLS13);
    if FIPS_BUILD {
        provider
            .cipher_suites
            .retain(|suite| suite.suite() != rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
        provider.kx_groups.retain(|group| {
            !matches!(
                group.name(),
                rustls::NamedGroup::X25519 | rustls::NamedGroup::X25519MLKEM768
            )
        });
    }
    provider
}

/// The crypto provider every TLS configuration in this build uses.
#[must_use]
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(build_provider())))
}

/// Make [`provider`] the process default, for code that builds a TLS
/// configuration without naming one: reqwest and the Redis client do.
/// Idempotent; the first install wins.
pub fn install_default() {
    let _ = CryptoProvider::clone(&provider()).install_default();
}

/// Whether IronCrypto is running in FIPS approved mode in the FIPS build.
#[must_use]
pub fn fips_active() -> bool {
    FIPS_BUILD && ic_fips::state() == ic_fips::State::Operational(ic_fips::Mode::Approved)
}

/// For a binary's `--fips`: refuse unless this is the FIPS build, then run
/// IronCrypto's pre-operational self-tests and put it in approved mode.
///
/// # Errors
/// A build without the `fips` feature, a failed self-test (IronCrypto then
/// refuses every service until the process restarts), or a module that would
/// not enter approved mode.
pub fn require_fips() -> Result<(), String> {
    if !FIPS_BUILD {
        return Err(
            "--fips needs the FIPS build (compiled with --features fips), which offers only \
             FIPS 140-3 approved TLS suites and groups"
                .into(),
        );
    }
    ic_fips::initialize().map_err(|e| format!("IronCrypto's self-tests failed: {e}"))?;
    ic_fips::set_mode(ic_fips::Mode::Approved)
        .map_err(|e| format!("IronCrypto would not enter approved mode: {e}"))?;
    if !fips_active() {
        return Err("IronCrypto is not in approved mode".into());
    }
    install_default();
    Ok(())
}

/// A server configuration builder on [`provider`], TLS 1.3 only.
#[must_use]
pub fn server_config_builder() -> rustls::ConfigBuilder<rustls::ServerConfig, rustls::WantsVerifier>
{
    rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(PROTOCOL_VERSIONS)
        .expect("the provider offers TLS 1.3 suites")
}

/// A client configuration builder on [`provider`], TLS 1.3 only.
#[must_use]
pub fn client_config_builder() -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>
{
    rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(PROTOCOL_VERSIONS)
        .expect("the provider offers TLS 1.3 suites")
}

/// The bundled Web PKI roots, plus any PEM roots in `extra_roots_pem`.
///
/// # Errors
/// Unparseable extra roots.
pub fn root_store(extra_roots_pem: Option<&[u8]>) -> Result<rustls::RootCertStore, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = extra_roots_pem {
        for certificate in CertificateDer::pem_slice_iter(pem) {
            let certificate = certificate.map_err(|e| format!("extra root: {e}"))?;
            roots
                .add(certificate)
                .map_err(|e| format!("extra root: {e}"))?;
        }
    }
    Ok(roots)
}

/// A client configuration on [`provider`]: the bundled Web PKI roots, plus
/// any PEM roots in `extra_roots_pem`.
///
/// # Errors
/// Unparseable extra roots.
pub fn client_config(extra_roots_pem: Option<&[u8]>) -> Result<rustls::ClientConfig, String> {
    Ok(client_config_builder()
        .with_root_certificates(root_store(extra_roots_pem)?)
        .with_no_client_auth())
}

/// `reqwest::Client::builder()`, on [`provider`] and TLS 1.3 only.
///
/// reqwest is built without a crypto provider of its own, so it uses the
/// process default; this installs [`provider`] as that default first. Every
/// reqwest client in the workspace starts here, or reqwest would find no
/// provider and fail to build.
#[cfg(feature = "http-client")]
pub fn http_client_builder() -> reqwest::ClientBuilder {
    install_default();
    reqwest::Client::builder().min_tls_version(reqwest::tls::Version::TLS_1_3)
}

/// `reqwest::Client::new()`, on [`provider`] and TLS 1.3 only.
///
/// # Panics
/// As `reqwest::Client::new` does, if the client cannot be built.
#[cfg(feature = "http-client")]
#[must_use]
pub fn http_client_new() -> reqwest::Client {
    http_client_builder()
        .build()
        .expect("a reqwest client with default settings builds")
}

/// [`http_client_builder`], also trusting the PEM roots in `extra_roots_pem`.
///
/// # Errors
/// Unparseable extra roots.
#[cfg(feature = "http-client")]
pub fn http_client(extra_roots_pem: Option<&[u8]>) -> Result<reqwest::ClientBuilder, String> {
    let mut builder = http_client_builder();
    if let Some(pem) = extra_roots_pem {
        for certificate in
            reqwest::Certificate::from_pem_bundle(pem).map_err(|e| format!("extra root: {e}"))?
        {
            builder = builder.add_root_certificate(certificate);
        }
    }
    Ok(builder)
}

/// Whether `certified`'s private key is the one its end-entity certificate
/// names.
///
/// rustls' own [`rustls::sign::CertifiedKey::keys_match`] compares the key's
/// SubjectPublicKeyInfo with the certificate's, and IronCrypto's signing keys
/// do not report one, so it can only answer "unknown". When it does, this
/// signs a fixed challenge with the key and verifies the signature against
/// the certificate's public key: a key that is not the certificate's cannot
/// make a signature that verifies.
///
/// # Errors
/// The key does not match, the certificate does not parse, or the key offers
/// no signature scheme this build verifies.
pub fn keys_match(certified: &rustls::sign::CertifiedKey) -> Result<(), String> {
    use rustls::{Error, InconsistentKeys};
    match certified.keys_match() {
        Ok(()) => return Ok(()),
        Err(Error::InconsistentKeys(InconsistentKeys::Unknown)) => {}
        Err(e) => return Err(e.to_string()),
    }
    const CHALLENGE: &[u8] = b"ih2-tls: does this key belong to this certificate?";
    let algorithms = provider().signature_verification_algorithms;
    let signer = certified
        .key
        .choose_scheme(&algorithms.supported_schemes())
        .ok_or("the key offers no signature scheme this build verifies")?;
    let signature = signer
        .sign(CHALLENGE)
        .map_err(|e| format!("signing: {e}"))?;
    let end_entity = certified.end_entity_cert().map_err(|e| e.to_string())?;
    let cert = webpki::EndEntityCert::try_from(end_entity)
        .map_err(|e| format!("the certificate does not parse: {e}"))?;
    let verifies = algorithms
        .mapping
        .iter()
        .filter(|(scheme, _)| *scheme == signer.scheme())
        .flat_map(|(_, algs)| algs.iter())
        .any(|alg| cert.verify_signature(*alg, CHALLENGE, &signature).is_ok());
    if verifies {
        Ok(())
    } else {
        Err("the private key does not match the certificate".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(provider: &CryptoProvider) -> (Vec<String>, Vec<String>) {
        let suites = provider
            .cipher_suites
            .iter()
            .map(|s| format!("{:?}", s.suite()))
            .collect();
        let groups = provider
            .kx_groups
            .iter()
            .map(|g| format!("{:?}", g.name()))
            .collect();
        (suites, groups)
    }

    #[test]
    fn the_builders_are_on_this_builds_provider() {
        let client = client_config_builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        assert!(Arc::ptr_eq(client.crypto_provider(), &provider()));
        let _ = server_config_builder().with_no_client_auth();
    }

    /// Only TLS 1.3 suites, and post-quantum hybrids offered before any
    /// classical group.
    #[test]
    fn tls13_only_and_hybrids_first() {
        let provider = provider();
        assert!(provider
            .cipher_suites
            .iter()
            .all(|s| s.version() == &rustls::version::TLS13));
        let (suites, groups) = names(&provider);
        assert!(!suites.is_empty(), "{suites:?}");
        assert!(groups[0].contains("MLKEM"), "{groups:?}");
        let first_classical = groups.iter().position(|g| !g.contains("MLKEM"));
        let last_hybrid = groups.iter().rposition(|g| g.contains("MLKEM"));
        assert!(first_classical > last_hybrid, "{groups:?}");
    }

    /// The FIPS build offers nothing outside FIPS 140-3: no ChaCha20, no
    /// X25519 alone or in a hybrid. The default build keeps both.
    #[test]
    fn the_fips_build_offers_only_approved_suites_and_groups() {
        let (suites, groups) = names(&provider());
        if FIPS_BUILD {
            assert!(suites.iter().all(|s| s.contains("AES")), "{suites:?}");
            assert!(!groups.iter().any(|g| g.contains("X25519")), "{groups:?}");
        } else {
            assert!(suites.iter().any(|s| s.contains("CHACHA20")), "{suites:?}");
            assert!(groups.iter().any(|g| g == "X25519MLKEM768"), "{groups:?}");
        }
    }

    #[test]
    fn the_build_and_fips_agree() {
        assert_eq!(require_fips().is_ok(), FIPS_BUILD);
        assert_eq!(fips_active(), FIPS_BUILD);
    }

    #[test]
    fn a_client_config_takes_extra_roots_and_refuses_garbage() {
        assert!(client_config(None).is_ok());
        assert!(http_client(None).is_ok());
        assert!(client_config(Some(
            b"-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----\n"
        ))
        .is_err());
    }
}
