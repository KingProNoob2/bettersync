//! [`MemRemote`]: the engine's [`Remote`] trait over a [`MemServer`], and
//! [`Faulty`]: any [`Remote`] with faults injected at chosen calls.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use engine::reconcile::{Kind, RemoteItem};
use engine::remote::{BulkFile, ChunkSession, Fetched, Listing, PutArgs, Remote, Result, Stored};
use sync_path::SyncPath;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::MemServer;

/// What to do to a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Fail without doing anything: this HTTP status, or a dropped
    /// connection for 0.
    Fail(u16),
    /// Do it, then fail as if the connection dropped before the answer.
    LoseAnswer,
    /// Stop the run before doing it, as if the process was killed: the
    /// crash token is cancelled and the call never returns.
    Crash,
    /// Do it, then stop the run the same way.
    CrashAfter,
    /// Fail as Nextcloud does in maintenance mode (503,
    /// `ServerMaintenanceMode`).
    Maintenance,
    /// Fail as if writing to the local disk ran out of space.
    DiskFull,
    /// Do it, then answer with something that can't be read.
    BadAnswer,
}

/// Which calls were made, by name.
pub type CallLog = Vec<&'static str>;

#[derive(Debug)]
struct Session {
    path: SyncPath,
    total_len: u64,
    chunks: BTreeMap<u32, Bytes>,
}

#[derive(Debug, Default)]
struct State {
    server: MemServer,
    /// Items listings report as unusable, by directory.
    unusable: HashMap<SyncPath, Vec<engine::remote::Unusable>>,
    /// Request bodies larger than this get 413, as from a proxy.
    body_limit: Option<u64>,
    sessions: HashMap<String, Session>,
    next_session: u64,
    /// Locked items (files_lock), with who holds the lock, if known.
    locks: HashMap<SyncPath, Option<String>>,
}

impl State {
    /// 423 if `path` is locked, as Nextcloud answers a write to it.
    fn check_lock(&self, method: &str, path: &SyncPath) -> Result<()> {
        if self.locks.contains_key(path) {
            return Err(http(method, path, 423, &format!("\"{path}\" is locked")));
        }
        Ok(())
    }

    /// 413 if a request body of `len` bytes is over the limit.
    fn check_size(&self, method: &str, path: &SyncPath, len: usize) -> Result<()> {
        if self.body_limit.is_some_and(|l| len as u64 > l) {
            return Err(http(method, path, 413, "Request Entity Too Large"));
        }
        Ok(())
    }
}

/// An in-memory server behind the [`Remote`] trait. Clones share the server.
#[derive(Debug, Clone)]
pub struct MemRemote {
    state: Arc<Mutex<State>>,
    bulk: bool,
    names: Option<Arc<sync_path::ServerNames>>,
}

impl Default for MemRemote {
    fn default() -> Self {
        Self::new(MemServer::new())
    }
}

/// A `MemServer` error message like `remote: 412 …` as an HTTP error.
fn http(method: &str, path: &SyncPath, status: u16, message: &str) -> nc_api::Error {
    nc_api::Error::Http {
        method: method.into(),
        path: format!("/{path}"),
        status,
        message: Some(message.into()),
        exception: None,
        retry_after: None,
    }
}

fn from_message(method: &str, path: &SyncPath, msg: &str) -> nc_api::Error {
    let status = msg
        .strip_prefix("remote: ")
        .and_then(|r| r.get(..3))
        .and_then(|s| s.parse().ok())
        .unwrap_or(409);
    http(method, path, status, msg)
}

fn fault_error_for(fault: Fault) -> Option<nc_api::Error> {
    match fault {
        Fault::Fail(status) => Some(fault_error(status)),
        Fault::Maintenance => Some(nc_api::Error::Http {
            method: "INJECTED".into(),
            path: String::new(),
            status: 503,
            message: Some("System is in maintenance mode.".into()),
            exception: Some(r"OCA\DAV\Exception\ServerMaintenanceMode".into()),
            retry_after: None,
        }),
        Fault::DiskFull => Some(nc_api::Error::Io(std::io::ErrorKind::StorageFull.into())),
        Fault::LoseAnswer | Fault::Crash | Fault::CrashAfter | Fault::BadAnswer => None,
    }
}

fn fault_error(status: u16) -> nc_api::Error {
    if status == 0 {
        nc_api::Error::Interrupted("injected: connection dropped".into())
    } else {
        nc_api::Error::Http {
            method: "INJECTED".into(),
            path: String::new(),
            status,
            message: Some("injected fault".into()),
            exception: None,
            retry_after: None,
        }
    }
}

impl MemRemote {
    /// Serve `server`.
    pub fn new(server: MemServer) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                server,
                ..State::default()
            })),
            bulk: true,
            names: None,
        }
    }

    /// Announce `rules` as the names this server refuses. (It doesn't
    /// enforce them; the engine shouldn't send such names at all.)
    #[must_use]
    pub fn with_name_rules(mut self, rules: sync_path::ServerNames) -> Self {
        self.names = Some(Arc::new(rules));
        self
    }

    /// Without bulk upload support.
    #[must_use]
    pub fn without_bulk(mut self) -> Self {
        self.bulk = false;
        self
    }

    /// Refuse request bodies over `bytes` with 413, like a proxy with a
    /// body size limit (PUT, chunk PUT, bulk POST); `None`: no limit.
    pub fn set_body_limit(&self, bytes: Option<u64>) {
        self.lock().body_limit = bytes;
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Change the server directly, like another client.
    pub fn with<T>(&self, f: impl FnOnce(&mut MemServer) -> T) -> T {
        f(&mut self.lock().server)
    }

    /// A copy of the server.
    pub fn server(&self) -> MemServer {
        self.lock().server.clone()
    }

    /// Lock `path` (as files_lock does), held by `holder` ("locked by Ann",
    /// as [`Remote::lock_holder`] says it); `None` for a lock the server
    /// says nothing about. Writes, moves and deletes of it fail with 423.
    pub fn lock_file(&self, path: &SyncPath, holder: Option<&str>) {
        self.lock()
            .locks
            .insert(path.clone(), holder.map(str::to_owned));
    }

    /// Release the lock on `path`.
    pub fn unlock_file(&self, path: &SyncPath) {
        self.lock().locks.remove(path);
    }

    /// From now on, listings of `dir` also report an item that can't be
    /// synced (as a real server does for a name that isn't NFC), which
    /// would sit at `path`.
    pub fn add_unusable(&self, dir: &SyncPath, path: Option<SyncPath>, why: &str) {
        self.lock()
            .unusable
            .entry(dir.clone())
            .or_default()
            .push(engine::remote::Unusable {
                server_path: format!("{dir}/(unusable)"),
                path,
                why: why.to_owned(),
            });
    }

    async fn call<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        f(&mut self.lock())
    }
}

#[derive(Debug, Default)]
struct Faults {
    planned: BTreeMap<u64, Fault>,
    /// Every call fails with this status (a revoked password, a server
    /// down for maintenance) until cleared.
    always: Option<Fault>,
    /// Every call of this name fails so, until cleared.
    named: HashMap<&'static str, Fault>,
    calls: u64,
    log: CallLog,
    crash: Option<CancellationToken>,
    /// Run before these calls.
    hooks: BTreeMap<u64, Hook>,
}

/// Something to do before a call, like another program changing a file.
struct Hook(Box<dyn FnOnce() + Send>);

impl std::fmt::Debug for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hook")
    }
}

/// Any [`Remote`], with faults injected at chosen calls. Clones share the
/// fault plan and the call log.
#[derive(Debug, Clone)]
pub struct Faulty<R> {
    inner: R,
    faults: Arc<Mutex<Faults>>,
}

impl<R: Remote> Faulty<R> {
    /// Wrap `inner`.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            faults: Arc::default(),
        }
    }

    /// The wrapped remote.
    pub fn inner(&self) -> &R {
        &self.inner
    }

    fn lock(&self) -> MutexGuard<'_, Faults> {
        self.faults.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Inject `fault` into call number `call` (1-based, counting every call
    /// since this wrapper was made).
    pub fn inject(&self, call: u64, fault: Fault) {
        self.lock().planned.insert(call, fault);
    }

    /// Run `f` just before call number `call` (counted as for
    /// [`Self::inject`]).
    pub fn before(&self, call: u64, f: impl FnOnce() + Send + 'static) {
        self.lock().hooks.insert(call, Hook(Box::new(f)));
    }

    /// Fail every call from now on with `status`, or stop doing so with
    /// `None`.
    pub fn fail_all(&self, status: Option<u16>) {
        self.lock().always = status.map(Fault::Fail);
    }

    /// Fail every call from now on with `fault` (one that fails before the
    /// call: [`Fault::Fail`], [`Fault::Maintenance`], [`Fault::DiskFull`]),
    /// or stop doing so with `None`.
    pub fn fail_all_with(&self, fault: Option<Fault>) {
        self.lock().always = fault;
    }

    /// Fail every call named `name` (as in [`Self::log`]) with `fault`, or
    /// stop doing so with `None`.
    pub fn fail_named(&self, name: &'static str, fault: Option<Fault>) {
        let mut f = self.lock();
        match fault {
            Some(fault) => f.named.insert(name, fault),
            None => f.named.remove(name),
        };
    }

    /// Calls made so far.
    pub fn calls(&self) -> u64 {
        self.lock().calls
    }

    /// The names of the calls made so far.
    pub fn log(&self) -> CallLog {
        self.lock().log.clone()
    }

    /// Cancel `token` when a [`Fault::Crash`] or [`Fault::CrashAfter`] hits.
    pub fn set_crash_token(&self, token: CancellationToken) {
        self.lock().crash = Some(token);
    }

    fn crash_now(&self) {
        if let Some(t) = &self.lock().crash {
            t.cancel();
        }
    }

    /// Run one call, with its fault, if any. `call` isn't started for a
    /// fault that strikes before it.
    async fn call<T>(
        &self,
        name: &'static str,
        call: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let (fault, hook) = {
            let mut f = self.lock();
            f.calls += 1;
            f.log.push(name);
            let n = f.calls;
            let fault = f
                .planned
                .remove(&n)
                .or_else(|| f.named.get(name).copied())
                .or(f.always);
            (fault, f.hooks.remove(&n))
        };
        if let Some(Hook(hook)) = hook {
            hook();
        }
        if let Some(e) = fault.and_then(fault_error_for) {
            return Err(e);
        }
        if fault == Some(Fault::Crash) {
            self.crash_now();
            return std::future::pending().await;
        }
        let r = call.await;
        match fault {
            Some(Fault::LoseAnswer) => Err(fault_error(0)),
            Some(Fault::BadAnswer) => Err(nc_api::Error::InvalidResponse(
                "injected: unreadable answer".into(),
            )),
            Some(Fault::CrashAfter) => {
                self.crash_now();
                std::future::pending().await
            }
            _ => r,
        }
    }
}

impl Faulty<MemRemote> {
    /// Change the server directly, like another client.
    pub fn with<T>(&self, f: impl FnOnce(&mut MemServer) -> T) -> T {
        self.inner.with(f)
    }

    /// A copy of the server.
    pub fn server(&self) -> MemServer {
        self.inner.server()
    }
}

impl<R: Remote> Remote for Faulty<R> {
    async fn list(&self, dir: &SyncPath) -> Result<Listing> {
        self.call("list", self.inner.list(dir)).await
    }

    async fn stat(&self, path: &SyncPath) -> Result<RemoteItem> {
        self.call("stat", self.inner.stat(path)).await
    }

    async fn get(
        &self,
        path: &SyncPath,
        out: &mut (dyn AsyncWrite + Unpin + Send),
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<Fetched> {
        self.call("get", self.inner.get(path, out, progress)).await
    }

    async fn put(&self, path: &SyncPath, data: Bytes, args: &PutArgs) -> Result<Stored> {
        self.call("put", self.inner.put(path, data, args)).await
    }

    fn bulk_supported(&self) -> bool {
        self.inner.bulk_supported()
    }

    fn name_rules(&self) -> Option<&sync_path::ServerNames> {
        self.inner.name_rules()
    }

    // Not a numbered call: fault plans stay as they were.
    async fn lock_holder(&self, path: &SyncPath) -> Option<String> {
        self.inner.lock_holder(path).await
    }

    async fn bulk(&self, files: &[BulkFile]) -> Result<Vec<Result<Stored, String>>> {
        self.call("bulk", self.inner.bulk(files)).await
    }

    async fn chunk_start(
        &self,
        path: &SyncPath,
        total_len: u64,
        chunk_size: u64,
    ) -> Result<ChunkSession> {
        self.call(
            "chunk_start",
            self.inner.chunk_start(path, total_len, chunk_size),
        )
        .await
    }

    async fn chunk_done(&self, session: &ChunkSession) -> Result<Vec<u32>> {
        self.call("chunk_done", self.inner.chunk_done(session))
            .await
    }

    async fn chunk_put(&self, session: &ChunkSession, index: u32, data: Bytes) -> Result<()> {
        self.call("chunk_put", self.inner.chunk_put(session, index, data))
            .await
    }

    async fn chunk_finish(&self, session: &ChunkSession, args: &PutArgs) -> Result<Stored> {
        self.call("chunk_finish", self.inner.chunk_finish(session, args))
            .await
    }

    async fn chunk_abort(&self, session: &ChunkSession) -> Result<()> {
        self.call("chunk_abort", self.inner.chunk_abort(session))
            .await
    }

    async fn mkdir(&self, path: &SyncPath) -> Result<Stored> {
        self.call("mkdir", self.inner.mkdir(path)).await
    }

    async fn rename(&self, from: &SyncPath, to: &SyncPath) -> Result<()> {
        self.call("rename", self.inner.rename(from, to)).await
    }

    async fn delete(&self, path: &SyncPath, if_match: Option<&str>) -> Result<()> {
        self.call("delete", self.inner.delete(path, if_match)).await
    }
}

fn item(server: &MemServer, p: &SyncPath) -> Option<RemoteItem> {
    let n = server.get(p)?;
    // Like `oc:size`: a folder's size is everything inside it.
    let size = match n.kind {
        Kind::File => n.content.len() as u64,
        Kind::Dir => server
            .descendants(p)
            .map(|(_, c)| c.content.len() as u64)
            .sum(),
    };
    Some(RemoteItem {
        path: n.path.clone(),
        kind: n.kind,
        file_id: n.file_id.clone(),
        etag: n.etag.clone(),
        mtime: n.mtime,
        size,
        permissions: n.permissions.clone(),
        checksum: n.checksum.clone(),
    })
}

fn root_item(server: &MemServer) -> RemoteItem {
    RemoteItem {
        path: SyncPath::root(),
        kind: Kind::Dir,
        file_id: "root".into(),
        etag: server.root_etag.clone(),
        mtime: 0,
        size: 0,
        permissions: server.root_permissions.clone(),
        checksum: None,
    }
}

fn text(path: &SyncPath, data: &[u8]) -> Result<String> {
    String::from_utf8(data.to_vec()).map_err(|_| http("PUT", path, 400, "testkit stores text only"))
}

/// Store `content` at `path` the way an upload does: with `If-Match` or
/// create-only, and the checksum.
/// Store a file. `keep_checksum`: whether the server keeps the checksum
/// sent (Nextcloud doesn't for bulk uploads).
fn store(
    server: &mut MemServer,
    path: &SyncPath,
    content: &str,
    args: &PutArgs,
    keep_checksum: bool,
) -> Result<Stored> {
    let existing = server.get(path).map(|n| n.etag.clone());
    match (&args.if_match, existing) {
        (None, Some(_)) => return Err(http("PUT", path, 412, "exists")),
        (Some(_), None) => return Err(http("PUT", path, 404, "gone")),
        (Some(want), Some(have)) if *want != have => return Err(http("PUT", path, 412, "etag")),
        _ => {}
    }
    server
        .put(
            path,
            content,
            Some(args.mtime),
            keep_checksum.then(|| args.checksum.clone()),
        )
        .map_err(|m| from_message("PUT", path, &m))?;
    let n = server.get(path).expect("just stored");
    Ok(Stored {
        etag: n.etag.clone(),
        file_id: n.file_id.clone(),
        mtime: n.mtime,
    })
}

impl Remote for MemRemote {
    async fn list(&self, dir: &SyncPath) -> Result<Listing> {
        self.call(|st| {
            let s = &st.server;
            let dir_item = if dir.is_root() {
                root_item(s)
            } else {
                match item(s, dir) {
                    Some(i) if i.kind == Kind::Dir => i,
                    _ => return Err(http("PROPFIND", dir, 404, "not found")),
                }
            };
            let children = s.children(dir).filter_map(|n| item(s, &n.path)).collect();
            Ok(Listing {
                dir: dir_item,
                children,
                unusable: st.unusable.get(dir).cloned().unwrap_or_default(),
            })
        })
        .await
    }

    async fn stat(&self, path: &SyncPath) -> Result<RemoteItem> {
        self.call(|st| {
            if path.is_root() {
                return Ok(root_item(&st.server));
            }
            item(&st.server, path).ok_or_else(|| http("PROPFIND", path, 404, "not found"))
        })
        .await
    }

    async fn get(
        &self,
        path: &SyncPath,
        out: &mut (dyn AsyncWrite + Unpin + Send),
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<Fetched> {
        let (content, etag) = self
            .call(|st| match st.server.get(path) {
                Some(n) if n.kind == Kind::File => Ok((n.content.clone(), n.etag.clone())),
                _ => Err(http("GET", path, 404, "not found")),
            })
            .await?;
        out.write_all(content.as_bytes()).await?;
        out.flush().await?;
        progress(content.len() as u64);
        Ok(Fetched {
            etag: Some(etag),
            checksum: None,
        })
    }

    async fn put(&self, path: &SyncPath, data: Bytes, args: &PutArgs) -> Result<Stored> {
        let content = text(path, &data)?;
        self.call(|st| {
            st.check_size("PUT", path, data.len())?;
            st.check_lock("PUT", path)?;
            store(&mut st.server, path, &content, args, true)
        })
        .await
    }

    fn bulk_supported(&self) -> bool {
        self.bulk
    }

    fn name_rules(&self) -> Option<&sync_path::ServerNames> {
        self.names.as_deref()
    }

    async fn lock_holder(&self, path: &SyncPath) -> Option<String> {
        self.lock().locks.get(path).cloned().flatten()
    }

    async fn bulk(&self, files: &[BulkFile]) -> Result<Vec<Result<Stored, String>>> {
        let contents = files
            .iter()
            .map(|f| text(&f.path, &f.data))
            .collect::<Result<Vec<_>>>()?;
        self.call(|st| {
            let len = files.iter().map(|f| f.data.len()).sum();
            st.check_size("POST", &SyncPath::root(), len)?;
            Ok(files
                .iter()
                .zip(&contents)
                .map(|(f, c)| {
                    // Bulk upload replaces without checks.
                    let args = PutArgs {
                        mtime: f.mtime,
                        checksum: crate::checksum(c),
                        if_match: st.server.get(&f.path).map(|n| n.etag.clone()),
                    };
                    if st.locks.contains_key(&f.path) {
                        return Err(format!("\"{}\" is locked", f.path));
                    }
                    store(&mut st.server, &f.path, c, &args, false).map_err(|e| e.to_string())
                })
                .collect())
        })
        .await
    }

    async fn chunk_start(
        &self,
        path: &SyncPath,
        total_len: u64,
        chunk_size: u64,
    ) -> Result<ChunkSession> {
        self.call(|st| {
            st.next_session += 1;
            let id = format!("session-{}", st.next_session);
            st.sessions.insert(
                id.clone(),
                Session {
                    path: path.clone(),
                    total_len,
                    chunks: BTreeMap::new(),
                },
            );
            Ok(ChunkSession {
                id,
                path: path.clone(),
                total_len,
                chunk_size,
            })
        })
        .await
    }

    async fn chunk_done(&self, session: &ChunkSession) -> Result<Vec<u32>> {
        self.call(|st| {
            st.sessions
                .get(&session.id)
                .map(|s| s.chunks.keys().copied().collect())
                .ok_or_else(|| http("PROPFIND", &session.path, 404, "no session"))
        })
        .await
    }

    async fn chunk_put(&self, session: &ChunkSession, index: u32, data: Bytes) -> Result<()> {
        self.call(|st| {
            st.check_size("PUT", &session.path, data.len())?;
            let s = st
                .sessions
                .get_mut(&session.id)
                .ok_or_else(|| http("PUT", &session.path, 404, "no session"))?;
            s.chunks.insert(index, data);
            Ok(())
        })
        .await
    }

    async fn chunk_finish(&self, session: &ChunkSession, args: &PutArgs) -> Result<Stored> {
        self.call(|st| {
            let s = st
                .sessions
                .get(&session.id)
                .ok_or_else(|| http("MOVE", &session.path, 404, "no session"))?;
            let data: Vec<u8> = s.chunks.values().flat_map(|c| c.iter().copied()).collect();
            if data.len() as u64 != s.total_len || s.path != session.path {
                return Err(http("MOVE", &session.path, 400, "incomplete upload"));
            }
            let content = text(&session.path, &data)?;
            st.check_lock("MOVE", &session.path)?;
            let stored = store(&mut st.server, &session.path, &content, args, true)?;
            st.sessions.remove(&session.id);
            Ok(stored)
        })
        .await
    }

    async fn chunk_abort(&self, session: &ChunkSession) -> Result<()> {
        self.call(|st| {
            st.sessions.remove(&session.id);
            Ok(())
        })
        .await
    }

    async fn mkdir(&self, path: &SyncPath) -> Result<Stored> {
        self.call(|st| {
            st.server
                .mkdir(path)
                .map_err(|m| from_message("MKCOL", path, &m))?;
            let n = st.server.get(path).expect("just made");
            Ok(Stored {
                etag: String::new(),
                file_id: n.file_id.clone(),
                mtime: n.mtime,
            })
        })
        .await
    }

    async fn rename(&self, from: &SyncPath, to: &SyncPath) -> Result<()> {
        self.call(|st| {
            st.check_lock("MOVE", from)?;
            st.check_lock("MOVE", to)?;
            st.server
                .rename(from, to)
                .map_err(|m| from_message("MOVE", from, &m))
        })
        .await
    }

    async fn delete(&self, path: &SyncPath, if_match: Option<&str>) -> Result<()> {
        self.call(|st| {
            st.check_lock("DELETE", path)?;
            let n = st
                .server
                .get(path)
                .ok_or_else(|| http("DELETE", path, 404, "not found"))?;
            // Like Nextcloud: `If-Match` never matches a folder.
            if if_match.is_some_and(|e| n.kind == Kind::Dir || e != n.etag) {
                return Err(http("DELETE", path, 412, "etag"));
            }
            if !n.permissions.contains('D') {
                return Err(http("DELETE", path, 403, "not allowed"));
            }
            st.server
                .remove(path)
                .map_err(|m| from_message("DELETE", path, &m))
        })
        .await
    }
}
