//! Getting an app password: Login Flow v2 (browser) or exchanging a password.
//!
//! Login Flow v2: [`LoginFlow::start`] returns a URL for the user's browser.
//! The user logs in there (with 2FA, SSO, whatever the server uses) and
//! grants access; meanwhile [`LoginFlow::wait`] polls until the server hands
//! out an app password. BetterSync never sees the user's real password.

use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde::Deserialize;
use url::Url;

use crate::client::{Credentials, endpoint};
use crate::error::{self, Error, Result};

/// A started Login Flow v2.
#[derive(Debug, Clone)]
pub struct LoginFlow {
    /// Open this in the user's browser.
    pub login_url: Url,
    poll_endpoint: Url,
    token: String,
    http: reqwest::Client,
}

/// The result of a completed login.
#[derive(Debug, Clone)]
pub struct LoginResult {
    /// The server address the login happened on (may differ from what the
    /// user typed, for example after redirects or for a different base path).
    pub server: Url,
    /// Login name and the new app password.
    pub credentials: Credentials,
}

/// The server's flows expire after 20 minutes.
pub const FLOW_LIFETIME: Duration = Duration::from_secs(20 * 60);

impl LoginFlow {
    /// Start a login on `server` (`POST /index.php/login/v2`).
    pub async fn start(server: &Url) -> Result<Self> {
        #[derive(Deserialize)]
        struct Start {
            poll: Poll,
            login: String,
        }
        #[derive(Deserialize)]
        struct Poll {
            token: String,
            endpoint: String,
        }

        let http = crate::http::build_client()?;
        let resp = http
            .post(endpoint(server, "index.php/login/v2"))
            .send()
            .await
            .map_err(Error::Network)?;
        let resp = error::check("POST", "/index.php/login/v2", resp).await?;
        let start: Start = serde_json::from_slice(&resp.bytes().await.map_err(Error::Network)?)
            .map_err(|e| Error::InvalidResponse(format!("login flow start: {e}")))?;
        // Started over TLS: the addresses it gives stay on TLS.
        let secure = server.scheme() == "https";
        let parse = |u: &str| {
            Url::parse(u)
                .map(|url| crate::client::keep_tls(url, secure))
                .map_err(|e| Error::InvalidResponse(format!("login flow URL {u}: {e}")))
        };
        Ok(Self {
            login_url: parse(&start.login)?,
            poll_endpoint: parse(&start.poll.endpoint)?,
            token: start.poll.token,
            http,
        })
    }

    /// Ask once whether the user has finished. `Ok(None)` means not yet.
    pub async fn poll(&self) -> Result<Option<LoginResult>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Done {
            server: String,
            login_name: String,
            app_password: String,
        }

        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", &self.token)
            .finish();
        let resp = self
            .http
            .post(self.poll_endpoint.clone())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_err(Error::Network)?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = error::check("POST", self.poll_endpoint.path(), resp).await?;
        let done: Done = serde_json::from_slice(&resp.bytes().await.map_err(Error::Network)?)
            .map_err(|e| Error::InvalidResponse(format!("login flow result: {e}")))?;
        let server = crate::client::keep_tls(
            crate::client::normalize_server_url(&done.server)?,
            self.poll_endpoint.scheme() == "https",
        );
        Ok(Some(LoginResult {
            server,
            credentials: Credentials {
                login_name: done.login_name,
                app_password: done.app_password,
            },
        }))
    }

    /// Poll every `interval` until the user finishes or `timeout` passes.
    /// Transient poll failures (network hiccups) are tolerated.
    pub async fn wait(&self, interval: Duration, timeout: Duration) -> Result<LoginResult> {
        let deadline = Instant::now() + timeout.min(FLOW_LIFETIME);
        loop {
            match self.poll().await {
                Ok(Some(done)) => return Ok(done),
                Ok(None) => {}
                Err(e) if e.is_transient() => tracing::debug!(%e, "login poll failed, will retry"),
                Err(e) => return Err(e),
            }
            if Instant::now() + interval > deadline {
                return Err(Error::LoginTimedOut);
            }
            tokio::time::sleep(interval).await;
        }
    }
}

/// Exchange a login name and real password for an app password
/// (`/ocs/v2.php/core/getapppassword`). For headless setups and tests; the
/// app itself uses [`LoginFlow`]. Fails if `password` is already an app
/// password, and on servers that require 2FA or SSO.
pub async fn app_password_from_password(
    server: &Url,
    login_name: &str,
    password: &str,
) -> Result<Credentials> {
    #[derive(Deserialize)]
    struct Data {
        apppassword: String,
    }
    let http = crate::http::build_client()?;
    let resp = http
        .get(endpoint(server, "ocs/v2.php/core/getapppassword"))
        .basic_auth(login_name, Some(password))
        .header("OCS-APIRequest", "true")
        .header(reqwest::header::ACCEPT, "application/json")
        .query(&[("format", "json")])
        .send()
        .await
        .map_err(Error::Network)?;
    let resp = error::check("GET", "/ocs/v2.php/core/getapppassword", resp).await?;
    let data: Data = crate::ocs::parse_envelope(&resp.bytes().await.map_err(Error::Network)?)?;
    Ok(Credentials {
        login_name: login_name.to_owned(),
        app_password: data.apppassword,
    })
}
