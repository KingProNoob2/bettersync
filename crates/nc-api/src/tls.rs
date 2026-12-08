//! TLS configuration shared by HTTP and WebSocket connections.
//!
//! rustls with the aws-lc-rs provider (its defaults include post-quantum
//! key exchange), and certificates checked by the OS
//! verifier (Keychain on macOS, CryptoAPI on Windows, the system store on
//! Linux), so a server trusted by the user's browser is trusted here.
//!
//! **Trusted certificates.** A server with a self-signed certificate (or one
//! the OS doesn't trust for another reason) can be trusted by the exact
//! certificate: [`trust_certificate`] with its SHA-256 [`Fingerprint`].
//! Only that certificate is accepted for that host, whatever its issuer,
//! names or dates; any other certificate the OS refuses is still refused,
//! and the handshake must still be signed by its key. When a certificate is
//! refused, [`refused_certificate`] tells which one, so it can be shown to
//! the user to compare and trust.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

/// A client config advertising the given ALPN protocols.
pub(crate) fn client_config(alpn: &[&[u8]]) -> Result<ClientConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let platform = rustls_platform_verifier::Verifier::new(provider.clone())
        .map_err(|e| Error::Tls(e.to_string()))?;
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinning {
            platform: Arc::new(platform),
        }))
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(config)
}

/// A certificate's SHA-256 fingerprint (of its DER encoding), as browsers
/// and `openssl x509 -fingerprint -sha256` show it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// The fingerprint of a DER-encoded certificate.
    pub fn of(der: &[u8]) -> Self {
        Self(Sha256::digest(der).into())
    }
}

impl fmt::Display for Fingerprint {
    /// Upper-case hex pairs joined by `:`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(":")?;
            }
            write!(f, "{b:02X}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

/// A fingerprint that isn't 64 hex digits.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a SHA-256 fingerprint is 64 hex digits (pairs may be separated by `:`)")]
pub struct BadFingerprint;

impl FromStr for Fingerprint {
    type Err = BadFingerprint;

    /// 64 hex digits, any case, optionally with `:`, spaces or `-` between
    /// them, and optionally starting with `sha256:` or `SHA256 Fingerprint=`.
    fn from_str(s: &str) -> std::result::Result<Self, BadFingerprint> {
        let s = s.trim();
        let s = s.rsplit_once('=').map_or(s, |(_, v)| v);
        let s = s
            .strip_prefix("sha256:")
            .or_else(|| s.strip_prefix("SHA256:"))
            .unwrap_or(s);
        let digits: String = s
            .chars()
            .filter(|c| !matches!(c, ':' | ' ' | '-'))
            .collect();
        let mut out = [0u8; 32];
        hex::decode_to_slice(&digits, &mut out).map_err(|_| BadFingerprint)?;
        Ok(Self(out))
    }
}

impl serde::Serialize for Fingerprint {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Fingerprint {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Trusted and refused certificates, by host.
#[derive(Default)]
struct Trust {
    trusted: HashMap<String, Vec<Fingerprint>>,
    refused: HashMap<String, Fingerprint>,
}

static TRUST: LazyLock<Mutex<Trust>> = LazyLock::new(Mutex::default);

fn trust() -> std::sync::MutexGuard<'static, Trust> {
    TRUST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `host` as the TLS layer names it: lower-case, IPv6 without brackets.
fn host_key(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

/// Accept the certificate with fingerprint `fp` from `host` (a host name or
/// IP address, as in the server's URL) even though the OS doesn't trust it.
/// For the whole process, every connection made after this call.
pub fn trust_certificate(host: &str, fp: Fingerprint) {
    let mut t = trust();
    let host = host_key(host);
    t.refused.remove(&host);
    let list = t.trusted.entry(host).or_default();
    if !list.contains(&fp) {
        list.push(fp);
    }
}

/// The certificate `host` presented last time it was refused as untrusted,
/// if any. Cleared when a certificate is trusted for the host.
pub fn refused_certificate(host: &str) -> Option<Fingerprint> {
    trust().refused.get(&host_key(host)).copied()
}

/// The OS verifier, plus the certificates trusted by fingerprint.
#[derive(Debug)]
struct Pinning {
    platform: Arc<dyn ServerCertVerifier>,
}

impl ServerCertVerifier for Pinning {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        match self.platform.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Err(e @ rustls::Error::InvalidCertificate(_)) => {
                let fp = Fingerprint::of(end_entity);
                let host = host_key(&server_name.to_str());
                let mut t = trust();
                if t.trusted.get(&host).is_some_and(|l| l.contains(&fp)) {
                    return Ok(ServerCertVerified::assertion());
                }
                tracing::warn!(%host, fingerprint = %fp, "server certificate refused: {e}");
                t.refused.insert(host, fp);
                Err(e)
            }
            other => other,
        }
    }

    // The handshake must be signed with the certificate's key, trusted or
    // not: checked by the same code as for any certificate.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.platform.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.platform.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.platform.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.platform.requires_raw_public_keys()
    }

    fn root_hint_subjects(&self) -> Option<&[rustls::DistinguishedName]> {
        self.platform.root_hint_subjects()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_read_back_as_written() {
        let fp = Fingerprint::of(b"certificate");
        let shown = fp.to_string();
        assert_eq!(shown.len(), 32 * 3 - 1);
        assert_eq!(shown.parse::<Fingerprint>(), Ok(fp));
        // As openssl prints it, lower case, without separators.
        let openssl = format!("SHA256 Fingerprint={shown}");
        assert_eq!(openssl.parse::<Fingerprint>(), Ok(fp));
        assert_eq!(shown.to_lowercase().parse::<Fingerprint>(), Ok(fp));
        assert_eq!(shown.replace(':', "").parse::<Fingerprint>(), Ok(fp));
        assert_eq!(format!("sha256:{shown}").parse::<Fingerprint>(), Ok(fp));
        assert!("AB:CD".parse::<Fingerprint>().is_err());
        assert!(format!("G{}", &shown[1..]).parse::<Fingerprint>().is_err());
    }

    #[test]
    fn trusting_a_certificate_clears_its_refusal() {
        let fp = Fingerprint::of(b"x");
        trust().refused.insert("trust-test.example".into(), fp);
        assert_eq!(refused_certificate("Trust-Test.example"), Some(fp));
        trust_certificate("TRUST-TEST.example", fp);
        assert_eq!(refused_certificate("trust-test.example"), None);
        assert_eq!(trust().trusted["trust-test.example"], [fp]);
        assert_eq!(host_key("[::1]"), "::1");
    }
}
