//! The error type, and how each error should be handled.

use std::time::{Duration, SystemTime};

use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};

/// Result alias for this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What the caller should do about an error (docs/PLAN.md §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Try again later with backoff: network trouble, 5xx, 423 Locked, 429.
    Transient,
    /// The credentials were rejected. Pause the account and ask the user to
    /// log in again.
    Auth,
    /// Something is wrong with this one item (403, 404, 412, 507 quota,
    /// invalid name, …). Other items can go ahead.
    Item,
    /// Nothing will work until something changes: unsupported server, broken
    /// responses, local setup errors.
    Fatal,
}

/// Errors from talking to a Nextcloud server.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The request did not complete: DNS, connect, TLS, timeout, or the
    /// connection dropped mid-body. A refused server certificate is one of
    /// these too, but not transient (see [`Error::is_certificate`]).
    #[error("{}", display_reqwest(.0))]
    Network(#[source] reqwest::Error),

    /// The connection broke while a response body was being read.
    #[error("connection lost while reading the response: {0}")]
    Interrupted(String),

    /// The server answered with an error status.
    #[error("{method} {path}: HTTP {status}{}", .message.as_deref().map(|m| format!(": {m}")).unwrap_or_default())]
    Http {
        /// HTTP method of the failed request.
        method: String,
        /// Server path of the failed request (no credentials, no query).
        path: String,
        /// The status code.
        status: u16,
        /// The server's own message (Sabre `<s:message>` or OCS meta), if any.
        message: Option<String>,
        /// The Sabre exception class, for example `Sabre\DAV\Exception\NotFound`.
        exception: Option<String>,
        /// How long the server asked us to wait (`Retry-After`).
        retry_after: Option<Duration>,
    },

    /// The server sent something we could not understand.
    #[error("unexpected response from the server: {0}")]
    InvalidResponse(String),

    /// The server is older than [`crate::MIN_SERVER_MAJOR`].
    #[error("Nextcloud {found} is not supported; BetterSync needs Nextcloud {minimum} or newer")]
    UnsupportedServer {
        /// The version the server reported.
        found: String,
        /// The oldest supported major version.
        minimum: u32,
    },

    /// The server is not ready: not installed, in maintenance mode, or
    /// waiting for an upgrade.
    #[error("the server is not available: {0}")]
    ServerUnavailable(String),

    /// The user did not finish the browser login in time.
    #[error("the login was not completed in time")]
    LoginTimedOut,

    /// A server address that cannot be used.
    #[error("invalid server address: {0}")]
    InvalidUrl(String),

    /// A caller error, for example a chunk index out of range.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Local file I/O failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// The WebSocket connection to notify_push failed.
    #[error("push connection: {0}")]
    Push(String),

    /// The push server rejected the credentials.
    #[error("push server rejected the credentials: {0}")]
    PushAuth(String),

    /// Setting up TLS failed (for example, no usable trust store).
    #[error("TLS setup failed: {0}")]
    Tls(String),
}

fn display_reqwest(err: &reqwest::Error) -> String {
    // reqwest's own Display can include the URL (which may carry a user
    // name) and hides the cause. Say what kind of failure it was, then the
    // innermost cause, which says what actually went wrong.
    let kind = if is_certificate_error(err) {
        "the server's TLS certificate isn't trusted (self-signed, expired, or made out to \
         another name); fix the server's certificate, or trust it on this computer"
    } else if err.is_timeout() {
        "timed out"
    } else if err.is_connect() {
        "could not connect"
    } else if err.is_body() || err.is_decode() {
        "connection failed while transferring data"
    } else if err.is_redirect() {
        "too many redirects"
    } else if err.is_builder() {
        "could not build the request"
    } else {
        "request failed"
    };
    let mut cause = None;
    let mut source = std::error::Error::source(err);
    while let Some(s) = source {
        cause = Some(s.to_string());
        source = s.source();
    }
    match cause {
        Some(c) => format!("network error: {kind}: {c}"),
        None => format!("network error: {kind}"),
    }
}

/// Whether `err`, or what caused it, is rustls refusing the server's
/// certificate. (An I/O error hides the error it wraps from `source()`,
/// so those are opened up too.)
fn is_certificate_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(err);
    while let Some(e) = next {
        if let Some(tls) = e.downcast_ref::<rustls::Error>()
            && matches!(
                tls,
                rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented
            )
        {
            return true;
        }
        if let Some(inner) = e
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            && is_certificate_error(inner)
        {
            return true;
        }
        next = e.source();
    }
    false
}

impl Error {
    /// How the caller should handle this error.
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Network(e) if e.is_builder() => ErrorClass::Fatal,
            // Retrying won't help until someone fixes it, and the user
            // should see it.
            Self::Network(_) if self.is_certificate() => ErrorClass::Fatal,
            Self::Network(_)
            | Self::Interrupted(_)
            | Self::Push(_)
            | Self::ServerUnavailable(_) => ErrorClass::Transient,
            Self::Http { status, .. } => class_for_status(*status),
            Self::PushAuth(_) => ErrorClass::Auth,
            Self::Io(_) | Self::InvalidArgument(_) => ErrorClass::Item,
            Self::InvalidResponse(_)
            | Self::UnsupportedServer { .. }
            | Self::LoginTimedOut
            | Self::InvalidUrl(_)
            | Self::Tls(_) => ErrorClass::Fatal,
        }
    }

    /// The server's TLS certificate was refused (self-signed, expired,
    /// another name, unknown issuer).
    pub fn is_certificate(&self) -> bool {
        matches!(self, Self::Network(e) if is_certificate_error(e))
    }

    /// Whether retrying later may succeed.
    pub fn is_transient(&self) -> bool {
        self.class() == ErrorClass::Transient
    }

    /// The HTTP status, if the server answered.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The server is in maintenance mode: a 503 saying so (Nextcloud's
    /// `ServerMaintenanceMode` exception), or `status.php` reporting it.
    pub fn is_maintenance(&self) -> bool {
        let says = |m: &Option<String>| {
            m.as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("maintenance"))
        };
        match self {
            Self::Http {
                status: 503,
                message,
                exception,
                ..
            } => says(message) || says(exception),
            Self::ServerUnavailable(m) => m.to_ascii_lowercase().contains("maintenance"),
            _ => false,
        }
    }

    /// 507: the user's storage on the server is full (quota exceeded).
    pub fn is_quota_exceeded(&self) -> bool {
        self.status() == Some(507)
    }

    /// Writing a download to the local disk failed for lack of space.
    pub fn is_disk_full(&self) -> bool {
        matches!(self, Self::Io(e) if is_disk_full(e))
    }

    /// 413: the request body was too large, usually for a proxy in front
    /// of the server. Still an item error, but smaller requests (chunks,
    /// bulk batches) may get through.
    pub fn is_too_large(&self) -> bool {
        self.status() == Some(413)
    }

    /// 404: the item does not exist (any more).
    pub fn is_not_found(&self) -> bool {
        self.status() == Some(404)
    }

    /// 412: an `If-Match` / `If-None-Match` condition failed, meaning the
    /// item changed on the server since we last looked.
    pub fn is_precondition_failed(&self) -> bool {
        self.status() == Some(412)
    }

    /// 423: the item is locked, by another client's upload in progress or
    /// by a user or app (files_lock).
    pub fn is_locked(&self) -> bool {
        self.status() == Some(423)
    }

    /// How long the server asked us to wait before retrying.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// Status code to [`ErrorClass`] (docs/PLAN.md §3.4).
pub(crate) fn class_for_status(status: u16) -> ErrorClass {
    match status {
        401 => ErrorClass::Auth,
        // Request timeout, locked, too early, too many requests.
        408 | 423 | 425 | 429 => ErrorClass::Transient,
        // Not implemented / HTTP version: retrying won't help.
        501 | 505 => ErrorClass::Fatal,
        // Insufficient storage: this file doesn't fit, smaller ones might.
        507 => ErrorClass::Item,
        500..=599 => ErrorClass::Transient,
        _ => ErrorClass::Item,
    }
}

/// Turn an error response into [`Error::Http`], reading the server's
/// message from the body (at most 64 KiB of it).
pub(crate) async fn from_response(method: &str, path: &str, resp: reqwest::Response) -> Error {
    let status = resp.status();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_limited(resp, 64 * 1024).await;
    let (message, exception) = parse_error_body(&body);
    Error::Http {
        method: method.to_owned(),
        path: path.to_owned(),
        status: status.as_u16(),
        message,
        exception,
        retry_after,
    }
}

async fn read_limited(mut resp: reqwest::Response, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let room = limit.saturating_sub(out.len());
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Extract a message from a Sabre XML error or an OCS JSON error.
pub(crate) fn parse_error_body(body: &[u8]) -> (Option<String>, Option<String>) {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim_start();
    if trimmed.starts_with('<') {
        let message = crate::xml::first_element_text(body, "message");
        let exception = crate::xml::first_element_text(body, "exception");
        return (message, exception);
    }
    if trimmed.starts_with('{')
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        let msg = v
            .pointer("/ocs/meta/message")
            .or_else(|| v.pointer("/message"))
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
            .map(str::to_owned);
        return (msg, None);
    }
    (None, None)
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    Some(when.duration_since(SystemTime::now()).unwrap_or_default())
}

/// `Ok(resp)` for 2xx, otherwise the matching [`Error::Http`].
pub(crate) async fn check(
    method: &str,
    path: &str,
    resp: reqwest::Response,
) -> Result<reqwest::Response> {
    if resp.status().is_success() {
        Ok(resp)
    } else {
        Err(from_response(method, path, resp).await)
    }
}

/// Like [`check`], but only accepts the given statuses as success.
pub(crate) async fn expect(
    method: &str,
    path: &str,
    resp: reqwest::Response,
    ok: &[StatusCode],
) -> Result<reqwest::Response> {
    if ok.contains(&resp.status()) {
        Ok(resp)
    } else if resp.status().is_success() {
        Err(Error::InvalidResponse(format!(
            "{method} {path}: unexpected HTTP {}",
            resp.status().as_u16()
        )))
    } else {
        Err(from_response(method, path, resp).await)
    }
}

/// Whether a local I/O error means the disk (or the user's disk quota) is
/// full.
pub fn is_disk_full(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_out_and_maintenance() {
        let http = |status, message: &str, exception: Option<&str>| Error::Http {
            method: "PROPFIND".into(),
            path: "/x".into(),
            status,
            message: Some(message.into()),
            exception: exception.map(Into::into),
            retry_after: None,
        };
        // What Nextcloud 35 sends (checked against a real server).
        let m = http(
            503,
            "System is in maintenance mode.",
            Some(r"OCA\DAV\Exception\ServerMaintenanceMode"),
        );
        assert!(m.is_maintenance() && m.is_transient());
        assert!(!http(503, "Service Unavailable", None).is_maintenance());
        assert!(!http(500, "maintenance", None).is_maintenance());
        assert!(
            Error::ServerUnavailable("the server is in maintenance mode".into()).is_maintenance()
        );
        assert!(http(507, "Insufficient Storage", None).is_quota_exceeded());
        assert!(!http(503, "x", None).is_quota_exceeded());
        assert!(http(413, "Request Entity Too Large", None).is_too_large());
        assert!(!http(507, "x", None).is_too_large());
        assert!(Error::Io(std::io::ErrorKind::StorageFull.into()).is_disk_full());
        assert!(Error::Io(std::io::ErrorKind::QuotaExceeded.into()).is_disk_full());
        assert!(!Error::Io(std::io::ErrorKind::PermissionDenied.into()).is_disk_full());
    }

    #[test]
    fn refused_certificates_are_found_in_the_cause() {
        #[derive(Debug, thiserror::Error)]
        #[error("connecting")]
        struct Outer(#[source] std::io::Error);
        let refused = || rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        assert!(is_certificate_error(&refused()));
        assert!(is_certificate_error(&Outer(std::io::Error::other(
            refused()
        ))));
        assert!(!is_certificate_error(&Outer(std::io::Error::other(
            rustls::Error::HandshakeNotComplete
        ))));
        assert!(!is_certificate_error(&Outer(
            std::io::ErrorKind::ConnectionRefused.into()
        )));
    }

    #[test]
    fn status_classes() {
        assert_eq!(class_for_status(401), ErrorClass::Auth);
        for s in [408, 423, 429, 500, 502, 503, 504] {
            assert_eq!(class_for_status(s), ErrorClass::Transient, "{s}");
        }
        for s in [400, 403, 404, 405, 409, 412, 413, 415, 507] {
            assert_eq!(class_for_status(s), ErrorClass::Item, "{s}");
        }
        assert_eq!(class_for_status(501), ErrorClass::Fatal);
    }

    #[test]
    fn sabre_error_body() {
        let body = br#"<?xml version="1.0" encoding="utf-8"?>
<d:error xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <s:exception>Sabre\DAV\Exception\NotFound</s:exception>
  <s:message>File with name nope could not be located &amp; that's that</s:message>
</d:error>"#;
        let (msg, exc) = parse_error_body(body);
        assert_eq!(
            msg.as_deref(),
            Some("File with name nope could not be located & that's that")
        );
        assert_eq!(exc.as_deref(), Some(r"Sabre\DAV\Exception\NotFound"));
    }

    #[test]
    fn ocs_error_body() {
        let body = br#"{"ocs":{"meta":{"status":"failure","statuscode":997,"message":"Current user is not logged in"},"data":[]}}"#;
        assert_eq!(
            parse_error_body(body).0.as_deref(),
            Some("Current user is not logged in")
        );
    }

    #[test]
    fn retry_after_seconds() {
        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, "30".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(30)));
    }
}
