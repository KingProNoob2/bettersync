//! Nextcloud protocol client.
//!
//! Login Flow v2, OCS (capabilities, user info), WebDAV, chunked upload v2,
//! bulk upload and the notify_push WebSocket client. This crate knows nothing
//! about syncing; it only speaks the protocol. Implemented in Phase 1.

/// Product token used in the `User-Agent` header.
pub const PRODUCT: &str = "BetterSync";

/// The `User-Agent` sent with every request: `BetterSync/<version> (<os>; <arch>)`.
///
/// Note for Phase 1: the server special-cases some user agents (for example the
/// official desktop client's `mirall` token). Check whether any of those code
/// paths matter before settling on the final format.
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
    }
}
