//! The authenticated client for one account on one server.

use std::fmt;
use std::sync::Arc;

use reqwest::{Method, RequestBuilder};
use serde::de::DeserializeOwned;
use url::Url;

use crate::error::{self, Error, Result};
use crate::ocs::{self, ServerInfo};

/// Login name and app password. Debug output never shows the password.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    /// The name used to log in (may differ from the user id used in DAV paths).
    pub login_name: String,
    /// An app password from Login Flow v2 (never the user's real password).
    pub app_password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("login_name", &self.login_name)
            .field("app_password", &"<redacted>")
            .finish()
    }
}

/// A client for one account. Cheap to clone; clones share one connection pool.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    /// Server root, always ending in `/` (for example `https://host/nextcloud/`).
    base: Url,
    creds: Credentials,
    /// User id as used in `/remote.php/dav/files/<user_id>/`.
    user_id: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("server", &self.inner.base.as_str())
            .field("user_id", &self.inner.user_id)
            .field("login_name", &self.inner.creds.login_name)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client for an account whose user id is already known (for example
    /// from the config file). Does no network I/O.
    pub fn new(server: &Url, creds: Credentials, user_id: impl Into<String>) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Inner {
                http: crate::http::build_client()?,
                base: normalize_base(server)?,
                creds,
                user_id: user_id.into(),
            }),
        })
    }

    /// Log in to a server: fetch capabilities, refuse servers older than
    /// [`crate::MIN_SERVER_MAJOR`], and look up the user id for DAV paths.
    pub async fn connect(server: &Url, creds: Credentials) -> Result<(Self, ServerInfo)> {
        let login_name = creds.login_name.clone();
        let probe = Self::new(server, creds, login_name)?;
        let capabilities = probe.capabilities().await?;
        capabilities.check_supported()?;
        let user = probe.user_info().await?;
        let client = Self {
            inner: Arc::new(Inner {
                http: probe.inner.http.clone(),
                base: probe.inner.base.clone(),
                creds: probe.inner.creds.clone(),
                user_id: user.id.clone(),
            }),
        };
        Ok((client, ServerInfo { capabilities, user }))
    }

    /// The server root URL, ending in `/`.
    pub fn server(&self) -> &Url {
        &self.inner.base
    }

    /// The user id used in DAV paths.
    pub fn user_id(&self) -> &str {
        &self.inner.user_id
    }

    /// The credentials this client authenticates with.
    pub fn credentials(&self) -> &Credentials {
        &self.inner.creds
    }

    /// `<server>/remote.php/dav/files/<user>/<path>`, each segment encoded.
    pub(crate) fn files_url(&self, path: &str) -> Url {
        let mut url = self.inner.base.clone();
        {
            let mut segs = url.path_segments_mut().expect("http(s) URLs have a path");
            segs.pop_if_empty();
            segs.extend(["remote.php", "dav", "files", &self.inner.user_id]);
            segs.extend(split_path(path));
        }
        url
    }

    /// `<server>/remote.php/dav/uploads/<user>/<upload_id>/<rest>`.
    pub(crate) fn uploads_url(&self, upload_id: &str, rest: Option<&str>) -> Url {
        let mut url = self.inner.base.clone();
        {
            let mut segs = url.path_segments_mut().expect("http(s) URLs have a path");
            segs.pop_if_empty();
            segs.extend([
                "remote.php",
                "dav",
                "uploads",
                &self.inner.user_id,
                upload_id,
            ]);
            if let Some(rest) = rest {
                segs.push(rest);
            }
        }
        url
    }

    /// `<server>/<path>` for fixed endpoints such as `ocs/v2.php/...`.
    pub(crate) fn endpoint(&self, path: &str) -> Url {
        endpoint(&self.inner.base, path)
    }

    /// The decoded server path prefix of the user's files, ending in `/`,
    /// used to turn PROPFIND hrefs back into relative paths.
    pub(crate) fn files_prefix(&self) -> String {
        let url = self.files_url("");
        let mut p = decode_path(url.path());
        if !p.ends_with('/') {
            p.push('/');
        }
        p
    }

    /// An authenticated request.
    pub(crate) fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.inner.http.request(method, url).basic_auth(
            &self.inner.creds.login_name,
            Some(&self.inner.creds.app_password),
        )
    }

    /// GET an OCS v2 endpoint and return its `ocs.data`.
    pub(crate) async fn ocs_get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = self.endpoint(&format!("ocs/v2.php/{path}"));
        let resp = self
            .request(Method::GET, url)
            .header("OCS-APIRequest", "true")
            .header(reqwest::header::ACCEPT, "application/json")
            .query(&[("format", "json")])
            .send()
            .await
            .map_err(Error::Network)?;
        let resp = error::check("GET", &format!("/ocs/v2.php/{path}"), resp).await?;
        ocs::parse_envelope(&resp.bytes().await.map_err(Error::Network)?)
    }

    /// DELETE an OCS v2 endpoint.
    pub(crate) async fn ocs_delete(&self, path: &str) -> Result<()> {
        let url = self.endpoint(&format!("ocs/v2.php/{path}"));
        let resp = self
            .request(Method::DELETE, url)
            .header("OCS-APIRequest", "true")
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(Error::Network)?;
        error::check("DELETE", &format!("/ocs/v2.php/{path}"), resp).await?;
        Ok(())
    }
}

/// Clean up a user-entered server address: add `https://` when no scheme is
/// given, drop query and fragment, and make sure the path ends in `/`.
/// An address the server gave about itself, kept on TLS when we reached it
/// over TLS (`secure`): `http` becomes `https` and `ws` becomes `wss`. A
/// server behind a TLS proxy that isn't told so reports plain `http`, and
/// following that would send the app password unencrypted.
pub fn keep_tls(mut url: Url, secure: bool) -> Url {
    if !secure {
        return url;
    }
    let upgraded = match url.scheme() {
        "http" => "https",
        "ws" => "wss",
        _ => return url,
    };
    if url.port() == Some(80) {
        let _ = url.set_port(None);
    }
    if url.set_scheme(upgraded).is_ok() {
        tracing::warn!(%url, "the server named a plain-text address; using TLS instead");
    }
    url
}

pub fn normalize_server_url(input: &str) -> Result<Url> {
    let input = input.trim();
    let with_scheme = if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{input}")
    };
    let url = Url::parse(&with_scheme).map_err(|e| Error::InvalidUrl(format!("{input}: {e}")))?;
    normalize_base(&url)
}

fn normalize_base(url: &Url) -> Result<Url> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(Error::InvalidUrl(format!(
            "{url}: must be an http(s) address with a host"
        )));
    }
    let mut url = url.clone();
    url.set_query(None);
    url.set_fragment(None);
    // Users paste links from the web UI; strip the usual entry points.
    let mut path = url.path().to_owned();
    if !path.ends_with('/') {
        path.push('/');
    }
    for suffix in [
        "index.php/apps/files/",
        "index.php/login/",
        "index.php/",
        "apps/files/",
    ] {
        if let Some(p) = path.strip_suffix(suffix) {
            path = p.to_owned();
            break;
        }
    }
    url.set_path(&path);
    Ok(url)
}

pub(crate) fn endpoint(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    {
        let mut segs = url.path_segments_mut().expect("http(s) URLs have a path");
        segs.pop_if_empty();
        segs.extend(path.split('/').filter(|s| !s.is_empty()));
    }
    url
}

/// Split a relative remote path into segments, ignoring empty ones, so
/// `"/a//b/"` and `"a/b"` are the same.
pub(crate) fn split_path(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|s| !s.is_empty())
}

/// Normalize a remote path: no leading or trailing `/`, no empty segments.
/// The root is `""`.
pub fn normalize_path(path: &str) -> String {
    split_path(path).collect::<Vec<_>>().join("/")
}

pub(crate) fn decode_path(path: &str) -> String {
    percent_encoding::percent_decode_str(path)
        .decode_utf8_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_from_the_server_stay_on_tls() {
        let u = |s: &str| Url::parse(s).unwrap();
        let kept = |s: &str, secure| keep_tls(u(s), secure).to_string();
        assert_eq!(
            kept("http://cloud.example/index.php/login/v2/poll", true),
            "https://cloud.example/index.php/login/v2/poll"
        );
        assert_eq!(
            kept("http://cloud.example:80/x", true),
            "https://cloud.example/x"
        );
        assert_eq!(
            kept("ws://cloud.example/push/ws", true),
            "wss://cloud.example/push/ws"
        );
        assert_eq!(kept("wss://push.example/ws", true), "wss://push.example/ws");
        // Reached without TLS (a local test server): left alone.
        assert_eq!(
            kept("http://localhost:8080/x", false),
            "http://localhost:8080/x"
        );
        assert_eq!(
            kept("ws://localhost:7867/ws", false),
            "ws://localhost:7867/ws"
        );
    }

    fn client(base: &str, user: &str) -> Client {
        Client::new(
            &Url::parse(base).unwrap(),
            Credentials {
                login_name: user.into(),
                app_password: "x".into(),
            },
            user,
        )
        .unwrap()
    }

    #[test]
    fn server_url_normalization() {
        let n = |s| normalize_server_url(s).unwrap().to_string();
        assert_eq!(n("cloud.example.com"), "https://cloud.example.com/");
        assert_eq!(n("http://localhost:8080"), "http://localhost:8080/");
        assert_eq!(n("https://h/nextcloud"), "https://h/nextcloud/");
        assert_eq!(
            n("https://h/nextcloud/index.php/apps/files/?dir=/x"),
            "https://h/nextcloud/"
        );
        assert_eq!(n("https://h/index.php"), "https://h/");
        assert!(normalize_server_url("ftp://h").is_err());
    }

    #[test]
    fn files_url_encodes_segments() {
        let c = client("https://h/nc/", "al ice");
        assert_eq!(
            c.files_url("/Spaces and (parens)/a#b?c%d.txt").as_str(),
            "https://h/nc/remote.php/dav/files/al%20ice/Spaces%20and%20(parens)/a%23b%3Fc%25d.txt"
        );
        assert_eq!(
            c.files_url("").as_str(),
            "https://h/nc/remote.php/dav/files/al%20ice"
        );
        assert_eq!(c.files_prefix(), "/nc/remote.php/dav/files/al ice/");
        assert_eq!(
            c.files_url("Ünï/ç").path(),
            "/nc/remote.php/dav/files/al%20ice/%C3%9Cn%C3%AF/%C3%A7"
        );
    }

    #[test]
    fn uploads_and_endpoints() {
        let c = client("http://h:8080", "bob");
        assert_eq!(
            c.uploads_url("u1", Some("00001")).as_str(),
            "http://h:8080/remote.php/dav/uploads/bob/u1/00001"
        );
        assert_eq!(
            c.endpoint("ocs/v2.php/cloud/user").as_str(),
            "http://h:8080/ocs/v2.php/cloud/user"
        );
    }

    #[test]
    fn path_normalization() {
        assert_eq!(normalize_path("/a//b/"), "a/b");
        assert_eq!(normalize_path("/"), "");
    }

    #[test]
    fn debug_hides_password() {
        let c = Credentials {
            login_name: "u".into(),
            app_password: "secret".into(),
        };
        assert!(!format!("{c:?}").contains("secret"));
    }
}
