//! Nextcloud protocol client.
//!
//! Login Flow v2 ([`login`]), OCS capabilities and user info ([`ocs`]),
//! WebDAV ([`dav`]), chunked upload v2 and bulk upload ([`upload`]) and the
//! notify_push WebSocket client ([`push`]). This crate knows nothing about
//! syncing; it only speaks the protocol.
//!
//! Requests are never retried behind the caller's back. Errors carry a
//! [`ErrorClass`] and [`RetryPolicy`] retries the transient ones where the
//! caller asks for it; the sync engine decides what is safe to repeat.
//!
//! Async functions need a Tokio runtime.

pub mod client;
pub mod dav;
pub mod error;
pub mod login;
pub mod ocs;
pub mod push;
pub mod retry;
pub mod upload;

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzz;
mod http;
mod tls;
mod xml;

pub use client::{Client, Credentials};
pub use dav::{Checksum, Depth, Entry, EntryKind, Lock, Permissions, PutOptions, PutResult};
pub use error::{Error, ErrorClass, Result};
pub use ocs::{Capabilities, Quota, ServerInfo, ServerStatus, UserInfo};
pub use push::{PushEvent, PushListener};
pub use retry::{Backoff, RetryPolicy};
pub use tls::{BadFingerprint, Fingerprint, refused_certificate, trust_certificate};

/// Re-exported so callers can build request bodies without naming `reqwest`.
pub use reqwest::Body;
/// Re-exported for server addresses.
pub use url::Url;

/// Product token used in the `User-Agent` header.
pub const PRODUCT: &str = "BetterSync";

/// Oldest Nextcloud major version BetterSync talks to. Only maintained
/// releases are supported (see docs/PLAN.md); raise this when a major
/// version reaches end of life, together with the CI test matrix.
pub const MIN_SERVER_MAJOR: u32 = 33;

/// The `User-Agent` sent with every request: `BetterSync/<version> (<os>; <arch>)`.
///
/// It deliberately does not imitate the official client's `mirall` token.
/// The server uses that token to skip CSRF checks for cookie sessions (we
/// keep no cookies, so they never apply), to label file locks "Desktop
/// client", and to block outdated official clients. None of that is needed.
/// The string is also shown as the device name under the user's security
/// settings.
pub fn user_agent() -> String {
    format!(
        "{PRODUCT}/{} ({}; {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agent_has_product_version_and_os() {
        let ua = user_agent();
        assert!(ua.starts_with("BetterSync/"), "{ua}");
        assert!(ua.contains(env!("CARGO_PKG_VERSION")), "{ua}");
        assert!(ua.contains(std::env::consts::OS), "{ua}");
        assert!(!ua.contains("mirall"), "{ua}");
    }
}
