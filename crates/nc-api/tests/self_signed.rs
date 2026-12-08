//! A server with a self-signed certificate: refused until that exact
//! certificate is trusted, and only that one.
//!
//! The fixtures are throwaway test certificates for `localhost` and
//! 127.0.0.1, made with:
//!
//! ```text
//! openssl ecparam -name prime256v1 -param_enc named_curve -genkey -noout -out k.pem
//! openssl req -x509 -new -key k.pem -days 36500 -subj /CN=localhost \
//!     -addext subjectAltName=DNS:localhost,IP:127.0.0.1 -out c.pem
//! openssl x509 -in c.pem -outform DER -out NAME.der
//! openssl ec -in k.pem -outform DER -out NAME.key.der
//! ```

use std::sync::Arc;

use nc_api::{Fingerprint, ServerStatus, Url};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivateSec1KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

const CERT: &[u8] = include_bytes!("fixtures/self-signed.der");
const KEY: &[u8] = include_bytes!("fixtures/self-signed.key.der");
const OTHER_CERT: &[u8] = include_bytes!("fixtures/other.der");
const OTHER_KEY: &[u8] = include_bytes!("fixtures/other.key.der");

const STATUS: &str = r#"{"installed":true,"maintenance":false,"needsDbUpgrade":false,"version":"35.0.0.1","versionstring":"35.0.0","edition":"","productname":"Nextcloud"}"#;

/// Serve `status.php` over TLS with this certificate; returns the address.
async fn serve(cert: &'static [u8], key: &'static [u8]) -> String {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert)],
            PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(key)),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // A client that refuses the certificate ends the handshake.
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{STATUS}",
                    STATUS.len()
                );
                let _ = tls.write_all(reply.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    format!("localhost:{port}")
}

#[tokio::test]
async fn a_self_signed_server_works_once_its_certificate_is_trusted() {
    let addr = serve(CERT, KEY).await;
    let url = Url::parse(&format!("https://{addr}/")).unwrap();

    let refused = ServerStatus::fetch(&url).await.unwrap_err();
    assert!(refused.is_certificate(), "{refused}");
    let fp = nc_api::refused_certificate("localhost").expect("the refused certificate");
    assert_eq!(fp, Fingerprint::of(CERT));
    // As `openssl x509 -fingerprint -sha256` shows it.
    assert_eq!(
        fp.to_string(),
        "F3:79:78:63:5E:AF:6B:6B:4F:5F:27:50:D1:57:10:38:3A:90:20:FB:16:E3:10:9B:05:B9:91:0D:7F:58:DE:F3"
    );

    nc_api::trust_certificate("localhost", fp);
    let status = ServerStatus::fetch(&url).await.unwrap();
    assert_eq!(status.versionstring, "35.0.0");
    assert_eq!(nc_api::refused_certificate("localhost"), None);

    // Another certificate for the same host is still refused.
    let other = serve(OTHER_CERT, OTHER_KEY).await;
    let other_url = Url::parse(&format!("https://{other}/")).unwrap();
    let refused = ServerStatus::fetch(&other_url).await.unwrap_err();
    assert!(refused.is_certificate(), "{refused}");
    assert_eq!(
        nc_api::refused_certificate("localhost"),
        Some(Fingerprint::of(OTHER_CERT))
    );

    // And the trusted one isn't trusted for another name of the server.
    let by_ip = Url::parse(&addr.replace("localhost", "https://127.0.0.1")).unwrap();
    assert!(
        ServerStatus::fetch(&by_ip)
            .await
            .unwrap_err()
            .is_certificate()
    );
}
