//! How the [supervisor](crate::supervisor) reaches the server of a folder:
//! [`DavBackend`] logs in with the app password from the keychain and talks
//! WebDAV; tests plug in an in-memory server instead.

use std::any::Any;
use std::future::Future;

use nc_api::{Client, Credentials};
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{Account, FolderConfig};
use crate::remote::{DavRemote, Remote};
use crate::watch::{PushWatcher, Trigger};

/// A folder's server connection.
pub struct Connected<R> {
    /// The server folder.
    pub remote: R,
    /// Keeps a server watcher (notify_push) running while held, if the
    /// server has one. It sends its triggers to the channel given to
    /// [`Backend::connect`].
    pub watch: Option<Box<dyn Any + Send>>,
}

impl<R: std::fmt::Debug> std::fmt::Debug for Connected<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connected")
            .field("remote", &self.remote)
            .field("watch", &self.watch.is_some())
            .finish()
    }
}

/// Why a folder couldn't connect.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    /// The app password is missing or was revoked: log in again.
    #[error("{0}")]
    NeedsLogin(String),
    /// The server can't be reached right now; trying again may help.
    #[error("{0}")]
    Unreachable(String),
    /// Something the user has to fix (the server folder is gone, the
    /// config is wrong).
    #[error("{0}")]
    Failed(String),
    /// The server folder isn't there (and this isn't a first sync, which
    /// would create it).
    #[error("{0}")]
    Missing(String),
}

impl ConnectError {
    /// Sort a server error.
    pub fn from_api(context: &str, e: &nc_api::Error) -> Self {
        let text = format!("{context}: {e}");
        match e.status() {
            Some(401) => Self::NeedsLogin(format!(
                "the server refused the app password ({context}); log in again"
            )),
            // Nothing to add: the message says it all.
            _ if e.is_maintenance() => {
                Self::Unreachable("the server is in maintenance mode".into())
            }
            _ if e.is_transient() => Self::Unreachable(text),
            _ => Self::Failed(text),
        }
    }
}

/// Connects folders to their server.
pub trait Backend: Send + Sync + 'static {
    /// A server folder.
    type Remote: Remote + Clone;

    /// Connect `folder` of `account`. `first_sync`: the folder was never
    /// synced, so a missing server folder may be created. Server change
    /// notifications go to `triggers`.
    fn connect(
        &self,
        account: &Account,
        folder: &FolderConfig,
        first_sync: bool,
        triggers: UnboundedSender<Trigger>,
    ) -> impl Future<Output = Result<Connected<Self::Remote>, ConnectError>> + Send;

    /// Keep `account`'s app password.
    fn store_password(
        &self,
        account: &str,
        password: String,
    ) -> impl Future<Output = Result<(), String>> + Send {
        let _ = (account, password);
        async { Ok(()) }
    }

    /// Forget `account`'s app password.
    fn forget_password(&self, account: &str) -> impl Future<Output = ()> + Send {
        let _ = account;
        async {}
    }
}

/// The real thing: WebDAV, with the app password from [`platform::Secrets`].
#[derive(Debug, Clone)]
pub struct DavBackend {
    secrets: platform::Secrets,
}

impl DavBackend {
    /// A backend reading app passwords from `secrets`.
    pub fn new(secrets: platform::Secrets) -> Self {
        Self { secrets }
    }

    /// The secret store.
    pub fn secrets(&self) -> &platform::Secrets {
        &self.secrets
    }

    /// A client for `account`.
    pub async fn client(&self, account: &Account) -> Result<Client, ConnectError> {
        let secrets = self.secrets.clone();
        let id = account.id.clone();
        let password = tokio::task::spawn_blocking(move || secrets.get(&id))
            .await
            .map_err(|e| ConnectError::Failed(e.to_string()))?
            .map_err(|e| ConnectError::Failed(format!("reading the app password: {e}")))?
            .ok_or_else(|| {
                ConnectError::NeedsLogin(format!(
                    "no app password stored for {}; log in again",
                    account.login_name
                ))
            })?;
        let server = nc_api::Url::parse(&account.server)
            .map_err(|e| ConnectError::Failed(format!("server address in the config: {e}")))?;
        account.trust_certificate();
        Client::new(
            &server,
            Credentials {
                login_name: account.login_name.clone(),
                app_password: password,
            },
            &account.user_id,
        )
        .map_err(|e| ConnectError::Failed(e.to_string()))
    }
}

impl Backend for DavBackend {
    type Remote = DavRemote;

    async fn store_password(&self, account: &str, password: String) -> Result<(), String> {
        let secrets = self.secrets.clone();
        let key = account.to_owned();
        tokio::task::spawn_blocking(move || secrets.set(&key, &password))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("saving the app password: {e}"))
    }

    async fn forget_password(&self, account: &str) {
        let secrets = self.secrets.clone();
        let key = account.to_owned();
        let _ = tokio::task::spawn_blocking(move || secrets.delete(&key)).await;
    }

    async fn connect(
        &self,
        account: &Account,
        folder: &FolderConfig,
        first_sync: bool,
        triggers: UnboundedSender<Trigger>,
    ) -> Result<Connected<DavRemote>, ConnectError> {
        let client = self.client(account).await?;
        let caps = match client.capabilities().await {
            Ok(c) => c,
            Err(e) => {
                // A 503 says nothing more on this endpoint: ask status.php
                // whether the server is down for maintenance or an upgrade.
                if e.status() == Some(503)
                    && let Ok(server) = nc_api::Url::parse(&account.server)
                    && let Ok(status) = nc_api::ocs::ServerStatus::fetch(&server).await
                    && let Err(why) = status.check_available()
                {
                    return Err(ConnectError::from_api("connecting", &why));
                }
                return Err(ConnectError::from_api(
                    "reading the server's capabilities",
                    &e,
                ));
            }
        };
        let dir = nc_api::client::normalize_path(&folder.remote_path);
        if !dir.is_empty() {
            match client.stat(&dir).await {
                Ok(_) => {}
                Err(e) if e.is_not_found() && first_sync => {
                    let mut path = String::new();
                    for part in dir.split('/') {
                        path = if path.is_empty() {
                            part.to_owned()
                        } else {
                            format!("{path}/{part}")
                        };
                        match client.mkcol(&path).await {
                            Ok(_) => {}
                            Err(e) if e.status() == Some(405) => {} // already there
                            Err(e) => {
                                return Err(ConnectError::from_api(
                                    &format!("creating /{path} on the server"),
                                    &e,
                                ));
                            }
                        }
                    }
                }
                Err(e) if e.is_not_found() => {
                    return Err(ConnectError::Missing(format!(
                        "/{dir} is missing on the server, but it was synced before; was it \
                         moved or deleted?"
                    )));
                }
                Err(e) => return Err(ConnectError::from_api("the server folder", &e)),
            }
        }
        let remote = DavRemote::new(
            client.clone(),
            &folder.remote_path,
            caps.bulk_upload.is_some(),
        )
        .with_name_rules(&caps);
        let watch = caps.notify_push.as_ref().map(|np| {
            Box::new(PushWatcher::start(
                np.websocket.clone(),
                client.credentials().clone(),
                triggers,
            )) as Box<dyn Any + Send>
        });
        Ok(Connected { remote, watch })
    }
}
