//! The server, as discovery and the executor see it: a small set of
//! operations on paths relative to the synced remote folder.
//!
//! [`DavRemote`] implements it over [`nc_api::Client`]. `testkit` implements
//! it in memory, with fault injection, so the executor can be tested without
//! a server.

use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;

use bytes::Bytes;
use nc_api::dav::PutOptions;
use nc_api::upload::FinishOptions;
use nc_api::{Checksum, Client, Depth, Entry};
use sync_path::SyncPath;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::reconcile::{Kind, RemoteItem};

/// Errors are `nc_api`'s, so they carry its [`nc_api::ErrorClass`].
pub type Result<T, E = nc_api::Error> = std::result::Result<T, E>;

/// A directory and its direct children.
#[derive(Debug, Clone)]
pub struct Listing {
    /// The directory itself.
    pub dir: RemoteItem,
    /// Its children.
    pub children: Vec<RemoteItem>,
    /// Children that can't be synced: no file id, or a name that isn't a
    /// valid NFC path segment. Discovery leaves the path each would have
    /// alone, so nothing there is deleted or replaced because of them.
    pub unusable: Vec<Unusable>,
}

/// A server item that can't be synced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unusable {
    /// Its path on the server, relative to the user's root, as listed.
    pub server_path: String,
    /// The path it would have in the folder, if its name can be one.
    pub path: Option<SyncPath>,
    /// Why it can't be synced, for the user.
    pub why: String,
}

/// What the server stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    /// The new ETag.
    pub etag: String,
    /// The item's `oc:fileid`.
    pub file_id: String,
    /// Modification time the server stored, Unix seconds.
    pub mtime: i64,
}

/// How to store a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutArgs {
    /// Modification time to keep, Unix seconds.
    pub mtime: i64,
    /// `SHA1:<hex>` of the content.
    pub checksum: String,
    /// Replace only this version (`If-Match`). `None`: create only, never
    /// replace (`If-None-Match: *`).
    pub if_match: Option<String>,
}

/// One file of a bulk upload.
#[derive(Debug, Clone)]
pub struct BulkFile {
    /// Where.
    pub path: SyncPath,
    /// Modification time to keep, Unix seconds.
    pub mtime: i64,
    /// The content.
    pub data: Bytes,
}

/// A chunked upload in progress. It survives restarts: its fields are
/// stored in the journal's `uploads` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkSession {
    /// The server's session id.
    pub id: String,
    /// Destination.
    pub path: SyncPath,
    /// Total size in bytes.
    pub total_len: u64,
    /// Size of every chunk but the last.
    pub chunk_size: u64,
}

impl ChunkSession {
    /// Number of chunks.
    pub fn chunk_count(&self) -> u32 {
        u32::try_from(self.total_len.div_ceil(self.chunk_size.max(1))).unwrap_or(u32::MAX)
    }

    /// Byte range of chunk `index` (1-based).
    pub fn chunk_range(&self, index: u32) -> std::ops::Range<u64> {
        let start = u64::from(index.saturating_sub(1)) * self.chunk_size;
        start.min(self.total_len)..(start + self.chunk_size).min(self.total_len)
    }
}

/// What a download said about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fetched {
    /// The ETag of the version sent, if the server said.
    pub etag: Option<String>,
    /// `SHA1:<hex>` from the `OC-Checksum` header, if any.
    pub checksum: Option<String>,
}

/// Server operations, on paths relative to the synced remote folder.
pub trait Remote: Send + Sync + 'static {
    /// List a directory (`PROPFIND Depth: 1`).
    fn list(&self, dir: &SyncPath) -> impl Future<Output = Result<Listing>> + Send;

    /// One item (`PROPFIND Depth: 0`).
    fn stat(&self, path: &SyncPath) -> impl Future<Output = Result<RemoteItem>> + Send;

    /// Download a file into `out`. `progress` gets the bytes written so far.
    fn get(
        &self,
        path: &SyncPath,
        out: &mut (dyn AsyncWrite + Unpin + Send),
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> impl Future<Output = Result<Fetched>> + Send;

    /// Upload a whole file in one request.
    fn put(
        &self,
        path: &SyncPath,
        data: Bytes,
        args: &PutArgs,
    ) -> impl Future<Output = Result<Stored>> + Send;

    /// Whether [`bulk`](Self::bulk) works on this server.
    fn bulk_supported(&self) -> bool;

    /// The names the server refuses, if it says.
    fn name_rules(&self) -> Option<&sync_path::ServerNames> {
        None
    }

    /// Who holds the lock on `path`, for a write the server refused with
    /// 423 Locked: "locked by Ann", "open in Nextcloud Office by Ann". None
    /// if the server doesn't say (another client's upload in progress, or
    /// no files_lock app).
    fn lock_holder(&self, path: &SyncPath) -> impl Future<Output = Option<String>> + Send {
        let _ = path;
        async { None }
    }

    /// Upload new small files in one request. They are created or replaced
    /// without checks, so this is only for files the server can't have:
    /// the executor uses it only in folders its run created. Returns one
    /// result per file, in order.
    fn bulk(
        &self,
        files: &[BulkFile],
    ) -> impl Future<Output = Result<Vec<Result<Stored, String>>>> + Send;

    /// Start a chunked upload.
    fn chunk_start(
        &self,
        path: &SyncPath,
        total_len: u64,
        chunk_size: u64,
    ) -> impl Future<Output = Result<ChunkSession>> + Send;

    /// The chunks of a session the server already has.
    fn chunk_done(&self, session: &ChunkSession) -> impl Future<Output = Result<Vec<u32>>> + Send;

    /// Upload one chunk (1-based index).
    fn chunk_put(
        &self,
        session: &ChunkSession,
        index: u32,
        data: Bytes,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Assemble the chunks into the destination file.
    fn chunk_finish(
        &self,
        session: &ChunkSession,
        args: &PutArgs,
    ) -> impl Future<Output = Result<Stored>> + Send;

    /// Throw a session away.
    fn chunk_abort(&self, session: &ChunkSession) -> impl Future<Output = Result<()>> + Send;

    /// Create a directory. Fails if something exists at `path`.
    fn mkdir(&self, path: &SyncPath) -> impl Future<Output = Result<Stored>> + Send;

    /// Move or rename. Fails if something exists at `to`.
    fn rename(&self, from: &SyncPath, to: &SyncPath) -> impl Future<Output = Result<()>> + Send;

    /// Delete (into the server's trash bin), only if the ETag still matches.
    /// Nextcloud checks `If-Match` against files only: on a folder it always
    /// fails with 412, so pass `None` for folders.
    fn delete(
        &self,
        path: &SyncPath,
        if_match: Option<&str>,
    ) -> impl Future<Output = Result<()>> + Send;
}

/// [`Remote`] over WebDAV, for a folder inside the user's files.
#[derive(Debug, Clone)]
pub struct DavRemote {
    client: Client,
    /// The synced folder, relative to the user's root, without slashes at
    /// either end; empty for the whole account.
    base: String,
    bulk: bool,
    names: Option<Arc<sync_path::ServerNames>>,
}

impl DavRemote {
    /// Sync the remote folder `base` (relative to the user's root, `/` or
    /// empty for everything). `bulk` says whether the server supports bulk
    /// upload (`Capabilities::bulk_upload`).
    pub fn new(client: Client, base: &str, bulk: bool) -> Self {
        Self {
            client,
            base: nc_api::client::normalize_path(base),
            bulk,
            names: None,
        }
    }

    /// Refuse to upload names the server refuses (`caps.forbidden_*`), so
    /// they're listed as not synced instead of failing again and again.
    pub fn with_name_rules(mut self, caps: &nc_api::Capabilities) -> Self {
        let rules = sync_path::ServerNames::new(
            &caps.forbidden_filenames,
            &caps.forbidden_filename_basenames,
            &caps.forbidden_filename_characters,
            &caps.forbidden_filename_extensions,
        );
        self.names = (!rules.is_empty()).then(|| Arc::new(rules));
        self
    }

    /// The client.
    pub fn client(&self) -> &Client {
        &self.client
    }

    fn full(&self, p: &SyncPath) -> String {
        match (self.base.is_empty(), p.is_root()) {
            (true, _) => p.as_str().to_owned(),
            (false, true) => self.base.clone(),
            (false, false) => format!("{}/{}", self.base, p.as_str()),
        }
    }

    /// The sync path of a server path, if it is inside the folder.
    fn rel(&self, server: &str) -> Option<String> {
        let server = server.trim_matches('/');
        if self.base.is_empty() {
            return Some(server.to_owned());
        }
        if server == self.base {
            return Some(String::new());
        }
        server
            .strip_prefix(&self.base)
            .and_then(|r| r.strip_prefix('/'))
            .map(str::to_owned)
    }

    fn item(&self, e: &Entry) -> Option<RemoteItem> {
        self.classify(e).ok()
    }

    /// `e` as an item, or why it can't be one.
    fn classify(&self, e: &Entry) -> std::result::Result<RemoteItem, Unusable> {
        let unusable = |path: Option<SyncPath>, why: &str| Unusable {
            server_path: e.path.clone(),
            path,
            why: why.to_owned(),
        };
        let rel = self
            .rel(&e.path)
            .ok_or_else(|| unusable(None, "the server listed it outside the folder"))?;
        let path = SyncPath::new(&rel).map_err(|err| unusable(None, &err.to_string()))?;
        // A name that isn't NFC on the server can't be addressed by its
        // SyncPath. (Nextcloud stores names it receives as NFC; these come
        // from storage changed behind its back.)
        if path.as_str() != rel {
            return Err(unusable(
                Some(path),
                "its name isn't in the usual Unicode form (NFC) on the server",
            ));
        }
        let Some(file_id) = e.file_id.clone() else {
            return Err(unusable(Some(path), "the server gave it no file id"));
        };
        Ok(RemoteItem {
            path,
            kind: if e.is_dir() { Kind::Dir } else { Kind::File },
            file_id,
            etag: e.etag.clone(),
            mtime: e.mtime.unwrap_or(0),
            size: e.size,
            permissions: e.permissions.0.clone(),
            checksum: e.checksum("SHA1").map(|c| sha1_string(&c.value)),
        })
    }

    /// Fill in what a write response didn't say. `checksum` is what was
    /// sent (`SHA1:<hex>`; `None` for folders).
    async fn stored(
        &self,
        path: &SyncPath,
        r: &nc_api::PutResult,
        mtime: i64,
        checksum: Option<&str>,
    ) -> Result<Stored> {
        if let (Some(etag), Some(file_id), true) = (&r.etag, &r.file_id, r.mtime_accepted) {
            return Ok(Stored {
                etag: etag.clone(),
                file_id: file_id.clone(),
                mtime,
            });
        }
        let e = self.client.stat(&self.full(path)).await?;
        let now = StatNow {
            checksum: e.checksum("SHA1").map(|c| sha1_string(&c.value)),
            etag: e.etag,
            file_id: e.file_id,
            mtime: e.mtime,
        };
        Ok(fill_in(r, now, mtime, checksum))
    }

    fn session(&self, s: &ChunkSession) -> nc_api::upload::ChunkedUpload {
        self.client
            .resume_chunked_upload(&s.id, &self.full(&s.path), s.total_len, s.chunk_size)
    }
}

/// What a stat after a write found.
#[derive(Debug, Clone, Default)]
struct StatNow {
    etag: String,
    file_id: Option<String>,
    mtime: Option<i64>,
    checksum: Option<String>,
}

/// What was stored, from a write response `r` and a stat made after it.
/// Someone else may have written in between, so an ETag that only the
/// stat gave counts only if the file there has our `checksum`. Otherwise
/// it's recorded empty (unknown): the next run sees a changed ETag and
/// compares, instead of taking their version as ours.
fn fill_in(r: &nc_api::PutResult, now: StatNow, mtime: i64, checksum: Option<&str>) -> Stored {
    let etag = match &r.etag {
        Some(etag) => etag.clone(),
        None if checksum.is_none() || now.checksum.as_deref() == checksum => now.etag.clone(),
        None => String::new(),
    };
    // The server's mtime, if it didn't take ours and the stat saw our version.
    let mtime = match now.mtime {
        Some(m) if !r.mtime_accepted && !etag.is_empty() && now.etag == etag => m,
        _ => mtime,
    };
    Stored {
        etag,
        file_id: r.file_id.clone().or(now.file_id).unwrap_or_default(),
        mtime,
    }
}

/// `SHA1:<lowercase hex>`, the form the engine compares.
pub fn sha1_string(hex: &str) -> String {
    format!("SHA1:{}", hex.to_ascii_lowercase())
}

fn checksum_header(c: &str) -> Option<Checksum> {
    Checksum::from_str(c).ok()
}

impl Remote for DavRemote {
    fn name_rules(&self) -> Option<&sync_path::ServerNames> {
        self.names.as_deref()
    }

    async fn list(&self, dir: &SyncPath) -> Result<Listing> {
        let entries = self.client.propfind(&self.full(dir), Depth::One).await?;
        let mut entries = entries.into_iter();
        let first = entries
            .next()
            .ok_or_else(|| nc_api::Error::InvalidResponse("empty listing".into()))?;
        let mut dir_item = self.item(&first).ok_or_else(|| {
            nc_api::Error::InvalidResponse(format!("listing of /{} has no file id", first.path))
        })?;
        dir_item.path = dir.clone();
        let mut children = Vec::new();
        let mut unusable = Vec::new();
        for e in entries {
            match self.classify(&e) {
                Ok(i) if i.path.parent().as_ref() == Some(dir) => children.push(i),
                Ok(i) => unusable.push(Unusable {
                    server_path: e.path,
                    path: None,
                    why: format!("the server listed it in /{dir} but it's at {}", i.path),
                }),
                Err(u) => unusable.push(u),
            }
        }
        Ok(Listing {
            dir: dir_item,
            children,
            unusable,
        })
    }

    async fn stat(&self, path: &SyncPath) -> Result<RemoteItem> {
        let e = self.client.stat(&self.full(path)).await?;
        let mut item = self.item(&e).ok_or_else(|| {
            nc_api::Error::InvalidResponse(format!("/{} can't be synced", e.path))
        })?;
        item.path = path.clone();
        Ok(item)
    }

    async fn lock_holder(&self, path: &SyncPath) -> Option<String> {
        let lock = self.client.stat(&self.full(path)).await.ok()?.lock?;
        Some(lock.holder())
    }

    async fn get(
        &self,
        path: &SyncPath,
        out: &mut (dyn AsyncWrite + Unpin + Send),
        progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<Fetched> {
        let mut d = self.client.get(&self.full(path), None).await?;
        let fetched = Fetched {
            etag: d.etag.clone(),
            checksum: d
                .checksum
                .as_ref()
                .filter(|c| c.algorithm.eq_ignore_ascii_case("SHA1"))
                .map(|c| sha1_string(&c.value)),
        };
        let mut written = 0u64;
        while let Some(chunk) = d.chunk().await? {
            out.write_all(&chunk).await?;
            written += chunk.len() as u64;
            progress(written);
        }
        out.flush().await?;
        Ok(fetched)
    }

    async fn put(&self, path: &SyncPath, data: Bytes, args: &PutArgs) -> Result<Stored> {
        let len = data.len() as u64;
        let opts = PutOptions {
            mtime: Some(args.mtime),
            checksum: checksum_header(&args.checksum),
            if_match: args.if_match.clone(),
            create_only: args.if_match.is_none(),
            content_length: Some(len),
        };
        let r = self.client.put(&self.full(path), data, &opts).await?;
        self.stored(path, &r, args.mtime, Some(&args.checksum))
            .await
    }

    fn bulk_supported(&self) -> bool {
        self.bulk
    }

    async fn bulk(&self, files: &[BulkFile]) -> Result<Vec<Result<Stored, String>>> {
        let req: Vec<_> = files
            .iter()
            .map(|f| nc_api::upload::BulkFile {
                path: self.full(&f.path),
                mtime: Some(f.mtime),
                data: f.data.clone(),
            })
            .collect();
        let outcomes = self.client.bulk_upload(&req).await?;
        let mut results = Vec::with_capacity(files.len());
        for (f, o) in files.iter().zip(outcomes) {
            let checksum = sha1_string(&o.checksum.value);
            results.push(match o.result {
                Ok(r) => self
                    .stored(&f.path, &r, f.mtime, Some(&checksum))
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e),
            });
        }
        Ok(results)
    }

    async fn chunk_start(
        &self,
        path: &SyncPath,
        total_len: u64,
        chunk_size: u64,
    ) -> Result<ChunkSession> {
        let u = self
            .client
            .chunked_upload(&self.full(path), total_len, chunk_size)
            .await?;
        Ok(ChunkSession {
            id: u.id().to_owned(),
            path: path.clone(),
            total_len: u.total_len(),
            chunk_size: u.chunk_size(),
        })
    }

    async fn chunk_done(&self, session: &ChunkSession) -> Result<Vec<u32>> {
        self.session(session).uploaded_chunks().await
    }

    async fn chunk_put(&self, session: &ChunkSession, index: u32, data: Bytes) -> Result<()> {
        self.session(session).put_chunk(index, data).await
    }

    async fn chunk_finish(&self, session: &ChunkSession, args: &PutArgs) -> Result<Stored> {
        let opts = FinishOptions {
            mtime: Some(args.mtime),
            checksum: checksum_header(&args.checksum),
            if_match: args.if_match.clone(),
            create_only: args.if_match.is_none(),
        };
        let r = self.session(session).finish(&opts).await?;
        self.stored(&session.path, &r, args.mtime, Some(&args.checksum))
            .await
    }

    async fn chunk_abort(&self, session: &ChunkSession) -> Result<()> {
        self.session(session).abort().await
    }

    async fn mkdir(&self, path: &SyncPath) -> Result<Stored> {
        let r = self.client.mkcol(&self.full(path)).await?;
        // A directory's ETag is recorded empty (it changes with its
        // contents), so only the file id matters.
        match r.file_id {
            Some(file_id) => Ok(Stored {
                etag: String::new(),
                file_id,
                mtime: 0,
            }),
            None => self.stored(path, &r, 0, None).await,
        }
    }

    async fn rename(&self, from: &SyncPath, to: &SyncPath) -> Result<()> {
        self.client
            .move_item(&self.full(from), &self.full(to), false, None)
            .await?;
        Ok(())
    }

    async fn delete(&self, path: &SyncPath, if_match: Option<&str>) -> Result<()> {
        if path.is_root() {
            return Err(nc_api::Error::InvalidArgument(
                "refusing to delete the synced folder itself".into(),
            ));
        }
        self.client.delete(&self.full(path), if_match).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(base: &str) -> DavRemote {
        let c = Client::new(
            &nc_api::Url::parse("http://h/").unwrap(),
            nc_api::Credentials {
                login_name: "u".into(),
                app_password: "p".into(),
            },
            "u",
        )
        .unwrap();
        DavRemote::new(c, base, false)
    }

    #[test]
    fn paths_map_to_the_folder() {
        let r = remote("/Sync/Here/");
        let p = |s: &str| SyncPath::new(s).unwrap();
        assert_eq!(r.full(&SyncPath::root()), "Sync/Here");
        assert_eq!(r.full(&p("a/b")), "Sync/Here/a/b");
        assert_eq!(r.rel("Sync/Here").as_deref(), Some(""));
        assert_eq!(r.rel("Sync/Here/a").as_deref(), Some("a"));
        assert_eq!(r.rel("Sync/HereNot/a"), None);
        let root = remote("/");
        assert_eq!(root.full(&p("a")), "a");
        assert_eq!(root.rel("a/b").as_deref(), Some("a/b"));
    }

    #[test]
    fn an_etag_read_back_counts_only_with_our_checksum() {
        let ours = "SHA1:aa";
        let now = |checksum: Option<&str>| StatNow {
            etag: "theirs-or-ours".into(),
            file_id: Some("7".into()),
            mtime: Some(5),
            checksum: checksum.map(str::to_owned),
        };
        // The response had no ETag: the stat's counts only with our checksum.
        let r = nc_api::PutResult::default();
        let s = fill_in(&r, now(Some(ours)), 9, Some(ours));
        assert_eq!(
            (s.etag.as_str(), s.file_id.as_str(), s.mtime),
            ("theirs-or-ours", "7", 5)
        );
        let s = fill_in(&r, now(Some("SHA1:bb")), 9, Some(ours));
        assert_eq!((s.etag.as_str(), s.mtime), ("", 9));
        let s = fill_in(&r, now(None), 9, Some(ours));
        assert_eq!(s.etag, "");
        // Folders have no checksum.
        assert_eq!(fill_in(&r, now(None), 0, None).etag, "theirs-or-ours");
        // The response's own ETag is ours, whatever is there now.
        let mut r = nc_api::PutResult::default();
        r.etag = Some("mine".into());
        r.mtime_accepted = true;
        let s = fill_in(&r, now(Some("SHA1:bb")), 9, Some(ours));
        assert_eq!(
            (s.etag.as_str(), s.file_id.as_str(), s.mtime),
            ("mine", "7", 9)
        );
    }

    #[test]
    fn chunk_ranges() {
        let s = ChunkSession {
            id: "x".into(),
            path: SyncPath::new("f").unwrap(),
            total_len: 25,
            chunk_size: 10,
        };
        assert_eq!(s.chunk_count(), 3);
        assert_eq!(s.chunk_range(3), 20..25);
    }
}
