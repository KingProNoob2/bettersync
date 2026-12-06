//! TLS configuration shared by HTTP and WebSocket connections.
//!
//! rustls with the aws-lc-rs provider (its defaults include post-quantum
//! key exchange), and certificates checked by the OS
//! verifier (Keychain on macOS, CryptoAPI on Windows, the system store on
//! Linux), so a server trusted by the user's browser is trusted here.

use std::sync::Arc;

use rustls::ClientConfig;
use rustls_platform_verifier::BuilderVerifierExt;

use crate::error::{Error, Result};

/// A client config advertising the given ALPN protocols.
pub(crate) fn client_config(alpn: &[&[u8]]) -> Result<ClientConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|b| b.with_platform_verifier())
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(config)
}
