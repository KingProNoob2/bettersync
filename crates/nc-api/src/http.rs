//! The shared `reqwest` client setup.

use std::time::Duration;

use crate::error::{Error, Result};
use crate::{tls, user_agent};

/// Connecting must not hang on a dead network.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest silence while reading a response. Generous, because assembling a
/// large chunked upload on the server can take a while before it answers.
const READ_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) fn build_client() -> Result<reqwest::Client> {
    let tls = tls::client_config(&[b"h2", b"http/1.1"])?;
    reqwest::Client::builder()
        .user_agent(user_agent())
        .tls_backend_preconfigured(tls)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .map_err(Error::Network)
}
