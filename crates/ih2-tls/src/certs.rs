//! Certificate keys on IronCrypto, for rcgen.
//!
//! rcgen builds the certificate (it is ASN.1 and nothing else, compiled here
//! without a crypto backend); the key that signs it is an ECDSA P-256 key from
//! `ic_ec`. [`KeyPair`] keeps the names rcgen's own key type has, so code that
//! minted certificates with `rcgen::KeyPair` changes only the type it names,
//! and a key rcgen saved as PKCS#8 PEM loads here unchanged.

use ic_core::traits::SignatureScheme as _;
use ic_core::Zeroize;
use ic_ec::p256::EcdsaP256Sha256;

const SCALAR_LEN: usize = 32;
const POINT_LEN: usize = 65;
const PEM_LABEL: &str = "PRIVATE KEY";

/// An ECDSA P-256 key pair that signs certificates for rcgen.
pub struct KeyPair {
    secret: [u8; SCALAR_LEN],
    /// SEC1 uncompressed point, as rcgen's `der_bytes` wants it.
    public: [u8; POINT_LEN],
    pkcs8: Vec<u8>,
}

impl Drop for KeyPair {
    fn drop(&mut self) {
        self.secret.zeroize();
        self.pkcs8.zeroize();
    }
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyPair { ECDSA P-256, secret: [redacted] }")
    }
}

/// Why a key could not be made or loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyError(String);

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeyError {}

fn err(what: &str, e: impl std::fmt::Display) -> KeyError {
    KeyError(format!("{what}: {e}"))
}

impl KeyPair {
    /// A new P-256 key from IronCrypto's OS-seeded DRBG.
    ///
    /// # Errors
    /// The DRBG could not be seeded, or the key failed its pairwise
    /// consistency test (IronCrypto is then in its error state).
    pub fn generate() -> Result<Self, KeyError> {
        let mut rng = ic_drbg::Rng::from_os().map_err(|e| err("seeding the DRBG", e))?;
        let mut secret = [0u8; SCALAR_LEN];
        let mut public = [0u8; POINT_LEN];
        EcdsaP256Sha256::generate(&mut rng, &mut secret, &mut public)
            .map_err(|e| err("generating a P-256 key", e))?;
        let key = Self::from_parts(secret, public);
        secret.zeroize();
        key
    }

    fn from_parts(secret: [u8; SCALAR_LEN], public: [u8; POINT_LEN]) -> Result<Self, KeyError> {
        let mut der = [0u8; 256];
        let n = ic_pkix::PrivateKeyInfo::Ec {
            algorithm: ic_pkix::KeyAlgorithm::EcP256,
            private_key: &secret,
            public_key: Some(&public),
        }
        .to_der(&mut der)
        .map_err(|e| err("encoding PKCS#8", e))?;
        let pkcs8 = der[..n].to_vec();
        der.zeroize();
        Ok(Self {
            secret,
            public,
            pkcs8,
        })
    }

    /// Load a PKCS#8 P-256 private key from DER.
    ///
    /// # Errors
    /// Not PKCS#8, or not a P-256 key.
    pub fn from_pkcs8_der(der: &[u8]) -> Result<Self, KeyError> {
        let info = ic_pkix::PrivateKeyInfo::from_der(der).map_err(|e| err("PKCS#8", e))?;
        let ic_pkix::PrivateKeyInfo::Ec {
            algorithm: ic_pkix::KeyAlgorithm::EcP256,
            private_key,
            ..
        } = info
        else {
            return Err(KeyError(
                "only ECDSA P-256 keys sign certificates here".into(),
            ));
        };
        let mut secret = [0u8; SCALAR_LEN];
        if private_key.len() != SCALAR_LEN {
            return Err(KeyError("a P-256 private key is 32 bytes".into()));
        }
        secret.copy_from_slice(private_key);
        // Derive the point rather than trust the one the file carries, so a
        // file whose halves disagree cannot name a key it does not hold.
        let mut public = [0u8; POINT_LEN];
        EcdsaP256Sha256::public_key(&secret, &mut public)
            .map_err(|e| err("deriving the public key", e))?;
        let key = Self::from_parts(secret, public);
        secret.zeroize();
        key
    }

    /// Load a PKCS#8 key from PEM (a `PRIVATE KEY` block), as rcgen saves them.
    ///
    /// # Errors
    /// Not a PKCS#8 PEM block, or not a P-256 key.
    pub fn from_pem(pem: &str) -> Result<Self, KeyError> {
        let mut der = vec![0u8; pem.len()];
        let n =
            ic_pkix::pem::decode(PEM_LABEL, pem.as_bytes(), &mut der).map_err(|e| err("PEM", e))?;
        let key = Self::from_pkcs8_der(&der[..n]);
        der.zeroize();
        key
    }

    /// The private key as PKCS#8 DER.
    #[must_use]
    pub fn serialize_der(&self) -> Vec<u8> {
        self.pkcs8.clone()
    }

    /// The private key as PKCS#8 PEM.
    ///
    /// # Panics
    /// Never in practice: the output buffer is sized for the encoding.
    #[must_use]
    pub fn serialize_pem(&self) -> String {
        let mut out = vec![0u8; self.pkcs8.len() * 2 + 128];
        let n = ic_pkix::pem::encode(PEM_LABEL, &self.pkcs8, &mut out)
            .expect("the buffer holds a PEM encoding of this length");
        out.truncate(n);
        String::from_utf8(out).expect("PEM is ASCII")
    }

    /// The public key, SEC1 uncompressed: `0x04 || x || y`.
    #[must_use]
    pub fn public_point(&self) -> &[u8; POINT_LEN] {
        &self.public
    }

    /// ES256 as JWS carries it: ECDSA over SHA-256 of `msg`, fixed-width
    /// `r || s`.
    ///
    /// # Errors
    /// IronCrypto is in its error state.
    pub fn sign_fixed(&self, msg: &[u8]) -> Result<[u8; 64], KeyError> {
        let mut fixed = [0u8; 64];
        EcdsaP256Sha256::sign(&self.secret, msg, &mut fixed).map_err(|e| err("signing", e))?;
        Ok(fixed)
    }

    /// The private key as rustls takes it.
    #[must_use]
    pub fn private_key_der(&self) -> rustls::pki_types::PrivateKeyDer<'static> {
        rustls::pki_types::PrivateKeyDer::Pkcs8(self.serialize_der().into())
    }
}

impl rcgen::PublicKeyData for KeyPair {
    fn der_bytes(&self) -> &[u8] {
        &self.public
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for KeyPair {
    /// An X.509 `Ecdsa-Sig-Value`: `ic_ec` signs fixed-width `r || s` over
    /// SHA-256 of `msg`, and `ic_pkix` encodes it as certificates carry it.
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let mut fixed = [0u8; 64];
        EcdsaP256Sha256::sign(&self.secret, msg, &mut fixed)
            .map_err(|_| rcgen::Error::RemoteKeyError)?;
        let mut der = [0u8; ic_pkix::ecdsa_signature::max_der_len(64)];
        let n = ic_pkix::ecdsa_signature::to_der(&fixed, &mut der)
            .map_err(|_| rcgen::Error::RemoteKeyError)?;
        Ok(der[..n].to_vec())
    }
}

/// Whether `signature` (fixed-width `r || s`) is ES256 over `msg` by the
/// P-256 key at `point` (SEC1 uncompressed).
#[must_use]
pub fn verify_fixed(point: &[u8], msg: &[u8], signature: &[u8]) -> bool {
    EcdsaP256Sha256::verify(point, msg, signature).is_ok()
}

/// A random positive 127-bit serial number from IronCrypto's DRBG.
///
/// rcgen chooses one itself only when built with a crypto backend; this one
/// has none, so every certificate minted here takes its serial from this.
///
/// # Errors
/// The DRBG could not be seeded.
pub fn random_serial() -> Result<rcgen::SerialNumber, KeyError> {
    let mut rng = ic_drbg::Rng::from_os().map_err(|e| err("seeding the DRBG", e))?;
    let mut serial = [0u8; 16];
    rng.fill(&mut serial)
        .map_err(|e| err("drawing a serial", e))?;
    // Positive, and never a leading zero byte DER would have to strip.
    serial[0] = (serial[0] & 0x7f) | 0x40;
    Ok(rcgen::SerialNumber::from_slice(&serial))
}

/// `rcgen::CertificateParams::new(names)` with a [`random_serial`].
///
/// # Errors
/// A name rcgen will not encode, or a DRBG that could not be seeded.
pub fn params(names: impl Into<Vec<String>>) -> Result<rcgen::CertificateParams, KeyError> {
    let mut params =
        rcgen::CertificateParams::new(names).map_err(|e| err("certificate names", e))?;
    params.serial_number = Some(random_serial()?);
    Ok(params)
}

/// A self-signed certificate for `names` and the key that signed it, as
/// `rcgen::generate_simple_self_signed` returned.
pub struct CertifiedKey {
    /// The certificate.
    pub cert: rcgen::Certificate,
    /// Its key.
    pub signing_key: KeyPair,
}

/// What `rcgen::generate_simple_self_signed` did, on an IronCrypto key.
///
/// # Errors
/// A name rcgen will not encode, or a key that could not be made.
pub fn generate_simple_self_signed(
    names: impl Into<Vec<String>>,
) -> Result<CertifiedKey, KeyError> {
    let signing_key = KeyPair::generate()?;
    let cert = params(names)?
        .self_signed(&signing_key)
        .map_err(|e| err("signing the certificate", e))?;
    Ok(CertifiedKey { cert, signing_key })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::CertificateDer;

    #[test]
    fn a_key_round_trips_through_pem_and_der() {
        let key = KeyPair::generate().unwrap();
        let pem = key.serialize_pem();
        // The label is spliced in so this source is not itself a PEM header
        // to a secret scanner.
        let label = "PRIVATE KEY";
        assert!(
            pem.starts_with(&format!("-----BEGIN {label}-----")),
            "{pem}"
        );
        let again = KeyPair::from_pem(&pem).unwrap();
        assert_eq!(again.serialize_der(), key.serialize_der());
        assert_eq!(rcgen::PublicKeyData::der_bytes(&again), &key.public[..]);
    }

    #[test]
    fn only_p256_pkcs8_loads() {
        assert!(KeyPair::from_pkcs8_der(b"not der").is_err());
        assert!(KeyPair::from_pem(
            "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n"
        )
        .is_err());
    }

    /// The certificate rcgen builds over this key is one rustls, on this
    /// crate's provider, accepts as a server identity and verifies against
    /// itself as a root: the signature and the key encoding are both right.
    #[test]
    fn a_minted_certificate_serves_and_verifies() {
        let minted = generate_simple_self_signed(vec!["node.example.test".to_string()]).unwrap();
        let cert = CertificateDer::from(minted.cert.der().to_vec());

        let server = crate::server_config_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], minted.signing_key.private_key_der())
            .expect("the provider loads the key and it matches the certificate");

        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let client = crate::client_config_builder()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let name = rustls::pki_types::ServerName::try_from("node.example.test").unwrap();
        let mut c = rustls::ClientConnection::new(std::sync::Arc::new(client), name).unwrap();
        let mut s = rustls::ServerConnection::new(std::sync::Arc::new(server)).unwrap();
        for _ in 0..10 {
            let mut buf = Vec::new();
            c.write_tls(&mut buf).unwrap();
            if !buf.is_empty() {
                s.read_tls(&mut buf.as_slice()).unwrap();
                s.process_new_packets().unwrap();
            }
            let mut buf = Vec::new();
            s.write_tls(&mut buf).unwrap();
            if !buf.is_empty() {
                c.read_tls(&mut buf.as_slice()).unwrap();
                c.process_new_packets().unwrap();
            }
            if !c.is_handshaking() && !s.is_handshaking() {
                break;
            }
        }
        assert!(!c.is_handshaking() && !s.is_handshaking());
        assert_eq!(c.protocol_version(), Some(rustls::ProtocolVersion::TLSv1_3));
        let group = c.negotiated_key_exchange_group().unwrap().name();
        assert!(format!("{group:?}").contains("MLKEM"), "{group:?}");
    }

    /// rustls cannot tell whether an IronCrypto key is a certificate's, so
    /// `keys_match` signs and verifies: the certificate's own key passes,
    /// and any other key, of the same kind, fails.
    #[test]
    fn keys_match_tells_the_certificates_key_from_another() {
        let minted = generate_simple_self_signed(vec!["a.example.test".to_string()]).unwrap();
        let other = KeyPair::generate().unwrap();
        let provider = crate::provider();
        let certified = |key: &KeyPair| {
            rustls::sign::CertifiedKey::from_der(
                vec![CertificateDer::from(minted.cert.der().to_vec())],
                key.private_key_der(),
                &provider,
            )
            .unwrap()
        };
        assert!(crate::keys_match(&certified(&minted.signing_key)).is_ok());
        let err = crate::keys_match(&certified(&other)).unwrap_err();
        assert!(err.contains("does not match"), "{err}");
    }
}
