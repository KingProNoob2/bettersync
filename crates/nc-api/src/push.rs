//! notify_push client: instant "something changed" signals from the server.
//!
//! Protocol: open the WebSocket advertised in capabilities, send the login
//! name and the app password as two text messages, wait for
//! `authenticated`. Then the server sends `notify_file` (or, after we ask
//! with `listen notify_file_id`, `notify_file_id [ids]`),
//! `notify_activity` and `notify_notification`.
//!
//! Events only say *that* something changed; the engine still runs
//! discovery to find out what. Events can be lost while disconnected, so
//! every [`PushEvent::Connected`] means "check everything once".

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::client::Credentials;
use crate::error::{Error, Result};
use crate::retry::{Backoff, RetryPolicy};

/// Give up on connecting or authenticating after this long.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// After this much silence, send a ping.
const IDLE_PING: Duration = Duration::from_secs(60);
/// A connection counts as healthy (and resets the backoff) after this long.
const STABLE_AFTER: Duration = Duration::from_secs(60);

/// Something the push server told us.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushEvent {
    /// Connected and authenticated. Events may have been missed before
    /// this, so check the whole account once.
    Connected,
    /// The connection is gone; [`PushListener`] reconnects by itself. Until
    /// the next `Connected`, fall back to polling.
    Disconnected {
        /// Why, for logs.
        reason: String,
    },
    /// The push server refused the login (the app password was revoked,
    /// say). [`PushListener`] keeps trying, with backoff; until the next
    /// `Connected`, poll, and check the login with the server.
    LoginRefused {
        /// The push server's answer.
        reason: String,
    },
    /// Files changed for this user. `file_ids` lists the changed files when
    /// the server sent them; `None` means "something, somewhere".
    FilesChanged {
        /// File ids (`oc:fileid`) of changed items, if known.
        file_ids: Option<Vec<u64>>,
    },
    /// A new activity entry.
    Activity,
    /// A new notification.
    Notification,
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// One authenticated connection. Most callers want [`PushListener`].
pub struct PushConnection {
    ws: WebSocketStream<Box<dyn Io>>,
}

impl std::fmt::Debug for PushConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushConnection").finish_non_exhaustive()
    }
}

enum Incoming {
    Event(PushEvent),
    /// Ping, pong or an unknown message: proof of life, nothing to report.
    Other,
}

impl PushConnection {
    /// Connect to `endpoint` (`ws://` or `wss://`) and authenticate.
    pub async fn connect(endpoint: &Url, creds: &Credentials) -> Result<Self> {
        tokio::time::timeout(HANDSHAKE_TIMEOUT, Self::connect_inner(endpoint, creds))
            .await
            .map_err(|_| Error::Push(format!("no answer from {} in time", redact(endpoint))))?
    }

    async fn connect_inner(endpoint: &Url, creds: &Credentials) -> Result<Self> {
        let stream = open_stream(endpoint).await?;
        let (mut ws, _resp) = tokio_tungstenite::client_async(endpoint.as_str(), stream)
            .await
            .map_err(|e| Error::Push(format!("WebSocket handshake: {e}")))?;

        ws.send(Message::text(creds.login_name.as_str()))
            .await
            .map_err(ws_err)?;
        ws.send(Message::text(creds.app_password.as_str()))
            .await
            .map_err(ws_err)?;
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    let t = t.as_str().trim();
                    if t == "authenticated" {
                        break;
                    }
                    if let Some(why) = t.strip_prefix("err:") {
                        return Err(Error::PushAuth(why.trim().to_owned()));
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err(Error::Push("closed during authentication".into()));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(ws_err(e)),
            }
        }
        // Ask for file ids with each change, so the engine can narrow down
        // what to look at. Servers that don't know it keep sending plain
        // `notify_file`.
        ws.send(Message::text("listen notify_file_id"))
            .await
            .map_err(ws_err)?;
        Ok(Self { ws })
    }

    async fn read(&mut self) -> Result<Option<Incoming>> {
        let msg = match self.ws.next().await {
            None => return Ok(None),
            Some(m) => m.map_err(ws_err)?,
        };
        Ok(Some(match msg {
            Message::Text(t) => parse_message(t.as_str()),
            Message::Close(_) => return Ok(None),
            _ => Incoming::Other,
        }))
    }

    /// The next event, or `None` when the server closed the connection.
    pub async fn next_event(&mut self) -> Result<Option<PushEvent>> {
        loop {
            match self.read().await? {
                None => return Ok(None),
                Some(Incoming::Event(e)) => return Ok(Some(e)),
                Some(Incoming::Other) => {}
            }
        }
    }

    async fn ping(&mut self) -> Result<()> {
        self.ws
            .send(Message::Ping(Default::default()))
            .await
            .map_err(ws_err)
    }
}

fn parse_message(text: &str) -> Incoming {
    let text = text.trim();
    let (kind, rest) = text.split_once(' ').unwrap_or((text, ""));
    match kind {
        "notify_file" => Incoming::Event(PushEvent::FilesChanged { file_ids: None }),
        "notify_file_id" => Incoming::Event(PushEvent::FilesChanged {
            file_ids: serde_json::from_str::<Vec<u64>>(rest.trim()).ok(),
        }),
        "notify_activity" => Incoming::Event(PushEvent::Activity),
        "notify_notification" => Incoming::Event(PushEvent::Notification),
        _ => {
            tracing::trace!(message = %text, "ignoring push message");
            Incoming::Other
        }
    }
}

async fn open_stream(endpoint: &Url) -> Result<Box<dyn Io>> {
    let tls = match endpoint.scheme() {
        "ws" => false,
        "wss" => true,
        other => return Err(Error::InvalidUrl(format!("push endpoint scheme {other:?}"))),
    };
    let host = endpoint
        .host()
        .ok_or_else(|| Error::InvalidUrl("push endpoint without a host".into()))?;
    let port = endpoint
        .port_or_known_default()
        .ok_or_else(|| Error::InvalidUrl("push endpoint without a port".into()))?;
    let (connect_host, server_name) = match host {
        url::Host::Domain(d) => (d.to_owned(), ServerName::try_from(d.to_owned()).ok()),
        url::Host::Ipv4(ip) => (
            ip.to_string(),
            Some(ServerName::IpAddress(std::net::IpAddr::V4(ip).into())),
        ),
        url::Host::Ipv6(ip) => (
            ip.to_string(),
            Some(ServerName::IpAddress(std::net::IpAddr::V6(ip).into())),
        ),
    };
    let tcp = TcpStream::connect((connect_host.as_str(), port))
        .await
        .map_err(|e| Error::Push(format!("connecting to {}: {e}", redact(endpoint))))?;
    let _ = tcp.set_nodelay(true);
    if !tls {
        return Ok(Box::new(tcp));
    }
    let server_name =
        server_name.ok_or_else(|| Error::InvalidUrl(format!("bad TLS host {connect_host}")))?;
    let config = crate::tls::client_config(&[b"http/1.1"])?;
    let stream = TlsConnector::from(Arc::new(config))
        .connect(server_name, tcp)
        .await
        .map_err(|e| Error::Push(format!("TLS with {}: {e}", redact(endpoint))))?;
    Ok(Box::new(stream))
}

fn ws_err(e: tokio_tungstenite::tungstenite::Error) -> Error {
    Error::Push(e.to_string())
}

/// The endpoint without user info, for messages.
fn redact(url: &Url) -> String {
    format!(
        "{}://{}{}",
        url.scheme(),
        url.host_str().unwrap_or("?"),
        url.port().map(|p| format!(":{p}")).unwrap_or_default()
    )
}

/// A long-lived push subscription that reconnects with backoff (1 s up to
/// 5 min) and pings an idle connection to notice dead links. Dropping it
/// closes the connection.
#[derive(Debug)]
pub struct PushListener {
    rx: mpsc::Receiver<PushEvent>,
    task: JoinHandle<()>,
}

impl PushListener {
    /// Start listening. Must be called inside a Tokio runtime.
    pub fn start(endpoint: Url, creds: Credentials) -> Self {
        let (tx, rx) = mpsc::channel(64);
        let task = tokio::spawn(run(endpoint, creds, tx));
        Self { rx, task }
    }

    /// The next event. Never ends on its own; disconnects are reported as
    /// [`PushEvent::Disconnected`] and followed by reconnect attempts.
    pub async fn next(&mut self) -> Option<PushEvent> {
        self.rx.recv().await
    }
}

impl Drop for PushListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run(endpoint: Url, creds: Credentials, tx: mpsc::Sender<PushEvent>) {
    let mut backoff = Backoff::new(RetryPolicy {
        max_attempts: u32::MAX,
        base_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(300),
    });
    loop {
        match PushConnection::connect(&endpoint, &creds).await {
            Ok(mut conn) => {
                tracing::info!(endpoint = %redact(&endpoint), "push connected");
                if tx.send(PushEvent::Connected).await.is_err() {
                    return;
                }
                let since = Instant::now();
                let reason = match pump(&mut conn, &tx).await {
                    Pump::ReceiverGone => return,
                    Pump::Lost(reason) => reason,
                };
                if since.elapsed() >= STABLE_AFTER {
                    backoff.reset();
                }
                tracing::info!(%reason, "push disconnected");
                if tx.send(PushEvent::Disconnected { reason }).await.is_err() {
                    return;
                }
            }
            Err(Error::PushAuth(reason)) => {
                tracing::warn!(%reason, "push server refused the login");
                if tx.send(PushEvent::LoginRefused { reason }).await.is_err() {
                    return;
                }
            }
            Err(err) => tracing::warn!(%err, "push connection failed"),
        }
        let delay = backoff.next_delay();
        tracing::debug!(?delay, "push reconnecting later");
        tokio::time::sleep(delay).await;
    }
}

enum Pump {
    ReceiverGone,
    Lost(String),
}

async fn pump(conn: &mut PushConnection, tx: &mpsc::Sender<PushEvent>) -> Pump {
    let mut awaiting_pong = false;
    loop {
        match tokio::time::timeout(IDLE_PING, conn.read()).await {
            Ok(Ok(Some(incoming))) => {
                awaiting_pong = false;
                if let Incoming::Event(e) = incoming
                    && tx.send(e).await.is_err()
                {
                    return Pump::ReceiverGone;
                }
            }
            Ok(Ok(None)) => return Pump::Lost("closed by the server".into()),
            Ok(Err(e)) => return Pump::Lost(e.to_string()),
            Err(_idle) if awaiting_pong => return Pump::Lost("no answer to ping".into()),
            Err(_idle) => {
                if let Err(e) = conn.ping().await {
                    return Pump::Lost(e.to_string());
                }
                awaiting_pong = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(s: &str) -> Option<PushEvent> {
        match parse_message(s) {
            Incoming::Event(e) => Some(e),
            Incoming::Other => None,
        }
    }

    #[test]
    fn parses_messages() {
        assert_eq!(
            event("notify_file"),
            Some(PushEvent::FilesChanged { file_ids: None })
        );
        assert_eq!(
            event("notify_file_id [12,34]"),
            Some(PushEvent::FilesChanged {
                file_ids: Some(vec![12, 34])
            })
        );
        assert_eq!(
            event("notify_file_id garbage"),
            Some(PushEvent::FilesChanged { file_ids: None })
        );
        assert_eq!(event("notify_activity"), Some(PushEvent::Activity));
        assert_eq!(event("notify_notification"), Some(PushEvent::Notification));
        assert_eq!(event("something_new"), None);
    }

    /// A push server that refuses the login: the listener says so, and
    /// keeps trying.
    #[tokio::test]
    async fn a_refused_login_is_reported() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = server.accept().await {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    continue;
                };
                // The login name and the app password.
                let _ = ws.next().await;
                let _ = ws.next().await;
                let _ = ws.send(Message::text("err: Invalid credentials")).await;
            }
        });
        let endpoint = Url::parse(&format!("ws://127.0.0.1:{port}/ws")).unwrap();
        let creds = Credentials {
            login_name: "alice".into(),
            app_password: "revoked".into(),
        };
        let mut push = PushListener::start(endpoint, creds);
        let first = tokio::time::timeout(Duration::from_secs(10), push.next())
            .await
            .unwrap();
        assert_eq!(
            first,
            Some(PushEvent::LoginRefused {
                reason: "Invalid credentials".into()
            })
        );
    }

    #[test]
    fn redacts_user_info() {
        let u = Url::parse("wss://user:pw@push.example.com:443/ws").unwrap();
        assert_eq!(redact(&u), "wss://push.example.com");
    }
}
