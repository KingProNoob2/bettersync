//! OCS API: server status, capabilities and the current user.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::client::{Client, endpoint};
use crate::error::{self, Error, Result};

/// `status.php`: public, needs no login.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ServerStatus {
    /// Whether the installation finished.
    pub installed: bool,
    /// Maintenance mode: no file access possible.
    pub maintenance: bool,
    /// An upgrade is waiting to be run by the admin.
    #[serde(default)]
    pub needs_db_upgrade: bool,
    /// Human readable version, for example `35.0.3`.
    pub versionstring: String,
    /// Product name, normally `Nextcloud`.
    #[serde(default)]
    pub productname: String,
}

impl ServerStatus {
    /// Fetch `<server>/status.php`. Use this to check an address before
    /// starting a login.
    pub async fn fetch(server: &Url) -> Result<Self> {
        let http = crate::http::build_client()?;
        let resp = http
            .get(endpoint(server, "status.php"))
            .send()
            .await
            .map_err(Error::Network)?;
        let resp = error::check("GET", "/status.php", resp).await?;
        let bytes = resp.bytes().await.map_err(Error::Network)?;
        serde_json::from_slice(&bytes).map_err(|_| {
            Error::InvalidResponse(
                "status.php did not return Nextcloud status JSON; is this a Nextcloud server?"
                    .into(),
            )
        })
    }

    /// `Ok` if the server can be used right now.
    pub fn check_available(&self) -> Result<()> {
        if !self.installed {
            Err(Error::ServerUnavailable(
                "the server is not installed yet".into(),
            ))
        } else if self.maintenance {
            Err(Error::ServerUnavailable(
                "the server is in maintenance mode".into(),
            ))
        } else if self.needs_db_upgrade {
            Err(Error::ServerUnavailable(
                "the server is waiting for an upgrade".into(),
            ))
        } else {
            Ok(())
        }
    }
}

/// Server version and capabilities (`/ocs/v2.php/cloud/capabilities`).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Capabilities {
    /// The server version.
    pub version: Version,
    /// `dav.chunking`, for example `"1.0"`.
    pub chunking: Option<String>,
    /// `dav.bulkupload`, for example `"1.0"`.
    pub bulk_upload: Option<String>,
    /// `files.chunked_upload.max_size`: largest chunk the server accepts.
    pub max_chunk_size: Option<u64>,
    /// `files.chunked_upload.max_parallel_count`.
    pub max_parallel_chunks: Option<u32>,
    /// `checksums.supportedTypes`, for example `["SHA1"]`, when the server
    /// advertises them.
    pub checksum_types: Vec<String>,
    /// Names the server refuses (`files.forbidden_filenames`).
    pub forbidden_filenames: Vec<String>,
    /// Characters the server refuses in names.
    pub forbidden_filename_characters: Vec<String>,
    /// Extensions the server refuses (for example `.part`).
    pub forbidden_filename_extensions: Vec<String>,
    /// Base names (without extension) the server refuses.
    pub forbidden_filename_basenames: Vec<String>,
    /// `core.pollinterval` in seconds, if set.
    pub poll_interval: Option<u64>,
    /// notify_push endpoints, if the app is installed and set up.
    pub notify_push: Option<NotifyPushEndpoints>,
    /// The full `capabilities` object, for anything not mapped above.
    pub raw: serde_json::Value,
}

/// The server version as reported in capabilities.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct Version {
    /// Major version, for example `35`.
    pub major: u32,
    /// Minor version.
    pub minor: u32,
    /// Patch version.
    pub micro: u32,
    /// Display string, for example `35.0.3`.
    pub string: String,
}

/// Where notify_push listens.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NotifyPushEndpoints {
    /// The WebSocket URL (`ws://` or `wss://`).
    pub websocket: Url,
    /// Endpoint for pre-authentication tokens (unused for now).
    pub pre_auth: Option<Url>,
    /// Event types offered, for example `files`, `activities`, `notifications`.
    pub types: Vec<String>,
}

impl Capabilities {
    /// `Ok` if the server is a supported Nextcloud version.
    pub fn check_supported(&self) -> Result<()> {
        if self.version.major < crate::MIN_SERVER_MAJOR {
            return Err(Error::UnsupportedServer {
                found: self.version.string.clone(),
                minimum: crate::MIN_SERVER_MAJOR,
            });
        }
        Ok(())
    }

    /// Whether the server advertises bulk upload.
    pub fn supports_bulk_upload(&self) -> bool {
        self.bulk_upload.as_deref().is_some_and(|v| !v.is_empty())
    }

    pub(crate) fn from_json(data: serde_json::Value) -> Result<Self> {
        let version: Version = data
            .get("version")
            .cloned()
            .ok_or_else(|| Error::InvalidResponse("capabilities without a version".into()))
            .and_then(|v| {
                serde_json::from_value(v)
                    .map_err(|e| Error::InvalidResponse(format!("capabilities version: {e}")))
            })?;
        let caps = data.get("capabilities").cloned().unwrap_or_default();

        let str_at = |p: &str| caps.pointer(p).and_then(|v| v.as_str()).map(str::to_owned);
        let u64_at = |p: &str| caps.pointer(p).and_then(|v| v.as_u64());
        let list_at = |p: &str| -> Vec<String> {
            caps.pointer(p)
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };

        let notify_push = str_at("/notify_push/endpoints/websocket")
            .and_then(|ws| Url::parse(&ws).ok())
            .map(|websocket| NotifyPushEndpoints {
                websocket,
                pre_auth: str_at("/notify_push/endpoints/pre_auth")
                    .and_then(|u| Url::parse(&u).ok()),
                types: list_at("/notify_push/type"),
            });

        let mut forbidden_filenames = list_at("/files/forbidden_filenames");
        if forbidden_filenames.is_empty() {
            // Deprecated name, still sent by servers.
            forbidden_filenames = list_at("/files/blacklisted_files");
        }

        Ok(Self {
            version,
            chunking: str_at("/dav/chunking"),
            bulk_upload: str_at("/dav/bulkupload"),
            max_chunk_size: u64_at("/files/chunked_upload/max_size"),
            max_parallel_chunks: u64_at("/files/chunked_upload/max_parallel_count")
                .and_then(|n| u32::try_from(n).ok()),
            checksum_types: list_at("/checksums/supportedTypes"),
            forbidden_filenames,
            forbidden_filename_characters: list_at("/files/forbidden_filename_characters"),
            forbidden_filename_extensions: list_at("/files/forbidden_filename_extensions"),
            forbidden_filename_basenames: list_at("/files/forbidden_filename_basenames"),
            poll_interval: u64_at("/core/pollinterval"),
            notify_push,
            raw: caps,
        })
    }
}

/// The logged-in user (`/ocs/v2.php/cloud/user`).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct UserInfo {
    /// User id, used in DAV paths. May differ from the login name.
    pub id: String,
    /// Display name.
    pub display_name: String,
    /// Email address, if set.
    pub email: Option<String>,
    /// Storage quota.
    pub quota: Quota,
}

/// Storage use in bytes. `None` means unlimited or unknown.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct Quota {
    /// Bytes used.
    pub used: Option<u64>,
    /// Bytes still free.
    pub free: Option<u64>,
    /// Total quota.
    pub total: Option<u64>,
}

impl UserInfo {
    fn from_json(data: &serde_json::Value) -> Result<Self> {
        let id = data
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::InvalidResponse("user info without an id".into()))?
            .to_owned();
        let display_name = ["displayname", "display-name"]
            .iter()
            .find_map(|k| data.get(*k).and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();
        let email = data
            .get("email")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        // Negative values mean "unlimited", "unknown" or "not computed".
        let bytes = |k: &str| {
            data.pointer(&format!("/quota/{k}"))
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                .and_then(|n| u64::try_from(n).ok())
        };
        Ok(Self {
            id,
            display_name,
            email,
            quota: Quota {
                used: bytes("used"),
                free: bytes("free"),
                total: bytes("total"),
            },
        })
    }
}

/// What [`Client::connect`] learns about the server and the user.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ServerInfo {
    /// Version and capabilities.
    pub capabilities: Capabilities,
    /// The logged-in user.
    pub user: UserInfo,
}

impl Client {
    /// Fetch the server's capabilities (authenticated, so app-specific ones
    /// like notify_push are included).
    pub async fn capabilities(&self) -> Result<Capabilities> {
        let data: serde_json::Value = self.ocs_get("cloud/capabilities").await?;
        let mut caps = Capabilities::from_json(data)?;
        let secure = self.server().scheme() == "https";
        if let Some(np) = &mut caps.notify_push {
            np.websocket = crate::client::keep_tls(np.websocket.clone(), secure);
            np.pre_auth = np
                .pre_auth
                .take()
                .map(|u| crate::client::keep_tls(u, secure));
        }
        Ok(caps)
    }

    /// Fetch the logged-in user's details.
    pub async fn user_info(&self) -> Result<UserInfo> {
        let data: serde_json::Value = self.ocs_get("cloud/user").await?;
        UserInfo::from_json(&data)
    }

    /// Revoke this client's app password on the server (logout). The
    /// client cannot be used afterwards.
    pub async fn revoke_app_password(&self) -> Result<()> {
        self.ocs_delete("core/apppassword").await
    }
}

/// Unwrap an OCS JSON envelope: `{"ocs": {"meta": {...}, "data": ...}}`.
pub(crate) fn parse_envelope<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    #[derive(Deserialize)]
    struct Envelope<T> {
        ocs: Ocs<T>,
    }
    #[derive(Deserialize)]
    struct Ocs<T> {
        data: T,
    }
    serde_json::from_slice::<Envelope<T>>(body)
        .map(|e| e.ocs.data)
        .map_err(|e| Error::InvalidResponse(format!("OCS response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPS: &str = r#"{"ocs":{"meta":{"status":"ok","statuscode":200,"message":"OK"},"data":{
        "version":{"major":35,"minor":0,"micro":3,"string":"35.0.3","edition":"","extendedSupport":false},
        "capabilities":{
            "core":{"pollinterval":60,"webdav-root":"remote.php/webdav"},
            "dav":{"chunking":"1.0","bulkupload":"1.0"},
            "files":{"bigfilechunking":true,"chunked_upload":{"max_size":104857600,"max_parallel_count":5},
                     "blacklisted_files":[".htaccess"],"forbidden_filenames":[".htaccess"],
                     "forbidden_filename_characters":["\\","/","\n"],
                     "forbidden_filename_extensions":[".filepart",".part"]},
            "notify_push":{"type":["files","activities","notifications"],
                           "endpoints":{"websocket":"ws://localhost:7867/ws","pre_auth":"http://localhost:8080/apps/notify_push/pre_auth"}}
        }}}}"#;

    #[test]
    fn parses_capabilities() {
        let data: serde_json::Value = parse_envelope(CAPS.as_bytes()).unwrap();
        let caps = Capabilities::from_json(data).unwrap();
        assert_eq!(caps.version.major, 35);
        assert_eq!(caps.chunking.as_deref(), Some("1.0"));
        assert!(caps.supports_bulk_upload());
        assert_eq!(caps.max_chunk_size, Some(104_857_600));
        assert_eq!(caps.max_parallel_chunks, Some(5));
        assert_eq!(caps.forbidden_filename_extensions, [".filepart", ".part"]);
        assert_eq!(caps.poll_interval, Some(60));
        let push = caps.notify_push.as_ref().unwrap();
        assert_eq!(push.websocket.as_str(), "ws://localhost:7867/ws");
        assert_eq!(push.types.len(), 3);
        caps.check_supported().unwrap();
    }

    #[test]
    fn refuses_old_servers() {
        let data = serde_json::json!({
            "version": {"major": 28, "minor": 0, "micro": 1, "string": "28.0.1"},
            "capabilities": {}
        });
        let caps = Capabilities::from_json(data).unwrap();
        assert!(matches!(
            caps.check_supported(),
            Err(Error::UnsupportedServer { .. })
        ));
        assert!(caps.notify_push.is_none());
    }

    #[test]
    fn parses_user_info() {
        let data = serde_json::json!({
            "id": "alice", "displayname": "Alice", "email": null,
            "quota": {"free": -3, "used": 1061008, "total": -3, "relative": 0, "quota": -3}
        });
        let u = UserInfo::from_json(&data).unwrap();
        assert_eq!(u.id, "alice");
        assert_eq!(u.display_name, "Alice");
        assert_eq!(u.email, None);
        assert_eq!(u.quota.used, Some(1_061_008));
        assert_eq!(u.quota.total, None);
    }
}
