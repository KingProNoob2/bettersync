//! Per-folder SQLite sync journal.
//!
//! The journal stores the *base*: the last state the local folder and the
//! server agreed on, one row per item. It lives outside the sync root (see
//! `docs/PLAN.md` §2), so it never syncs and sync can never corrupt it.
//!
//! - **Reads** go through a connection guarded by a mutex. WAL mode lets them
//!   run while the writer commits.
//! - **Writes** go to a dedicated writer thread as batches of [`Op`]s. The
//!   thread takes every batch that is waiting and commits them in one
//!   transaction, which is what makes 100k small updates cheap. If that
//!   combined transaction fails, each batch is retried on its own, so one bad
//!   batch can't fail the others. A batch is atomic: all of its ops apply, or
//!   none.
//! - **Migrations** are numbered SQL scripts tracked in `PRAGMA
//!   user_version`. A journal written by a newer BetterSync is refused rather
//!   than misread.

pub mod official;
mod schema;
mod writer;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, Row, params};
use sync_path::SyncPath;

pub use writer::{WriteHandle, WriteTicket};

/// Errors from the journal.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// SQLite reported an error.
    #[error("journal database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The journal was written by a newer version of BetterSync.
    #[error(
        "journal schema version {found} is newer than this BetterSync supports ({supported}); update BetterSync"
    )]
    TooNew {
        /// The version in the file.
        found: u32,
        /// The newest version this build knows.
        supported: u32,
    },
    /// The writer thread has stopped (the journal is closing, or it panicked).
    #[error("the journal writer has stopped")]
    WriterGone,
    /// A row holds something that isn't a valid item.
    #[error("corrupt journal row for {path:?}: {reason}")]
    Corrupt {
        /// The row's path.
        path: String,
        /// What is wrong.
        reason: String,
    },
    /// Creating the journal's directory failed.
    #[error("creating {path}")]
    Io {
        /// The directory.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
    /// A write that can't be applied (for example a move onto an existing path).
    #[error("invalid journal operation: {0}")]
    InvalidOp(String),
}

/// Result alias for this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// File or directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
}

/// What the local side looked like when both sides last agreed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalState {
    /// Device (volume) id on Unix; volume serial number on Windows.
    pub device: u64,
    /// Inode on Unix; file index on Windows. Used for local move detection.
    pub inode: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// Size in bytes (0 for directories).
    pub size: u64,
}

/// What the server side looked like when both sides last agreed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteState {
    /// `oc:fileid`, stable across renames. Used for remote move detection.
    pub file_id: String,
    /// ETag without quotes.
    pub etag: String,
    /// Modification time, Unix seconds.
    pub mtime: i64,
    /// Size in bytes.
    pub size: u64,
    /// `oc:permissions`.
    pub permissions: String,
}

/// One row of the base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Path relative to the sync root.
    pub path: SyncPath,
    /// File or directory.
    pub kind: Kind,
    /// Local identity and metadata, if known.
    pub local: Option<LocalState>,
    /// Remote identity and metadata, if known.
    pub remote: Option<RemoteState>,
    /// Checksum of the content both sides agreed on, like `SHA1:2fd4…`.
    pub checksum: Option<String>,
}

/// An unfinished chunked upload, kept so it can resume after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// The local file being uploaded.
    pub path: SyncPath,
    /// The server's upload session id.
    pub upload_id: String,
    /// Total size in bytes.
    pub total_len: u64,
    /// Chunk size the session was started with.
    pub chunk_size: u64,
    /// Local mtime when the upload started; a different mtime means the
    /// file changed and the session must be thrown away.
    pub local_mtime_ns: i64,
    /// Checksum of the file being uploaded.
    pub checksum: Option<String>,
    /// When the session started, Unix seconds.
    pub started_at: i64,
}

/// A download that was written to a temporary file, about to be renamed
/// into place. If the process dies between the rename and recording the
/// item, the next run finds this and records it (the file at `item.path`
/// has the temporary file's identity), or removes the temporary file (the
/// rename didn't happen).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDownload {
    /// The item to record once the file is in place. Its local state is the
    /// temporary file's.
    pub item: Item,
    /// The temporary file, relative to the sync root.
    pub temp: SyncPath,
}

/// The last error for a path, kept for backoff and to show in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathError {
    /// The item.
    pub path: SyncPath,
    /// The error class, for example `transient` or `item`.
    pub class: String,
    /// What went wrong.
    pub message: String,
    /// Runs in a row that failed for this path.
    pub attempts: u32,
    /// When it last failed, Unix seconds.
    pub last_at: i64,
    /// Don't try again before this, Unix seconds.
    pub retry_at: i64,
}

/// Where a server folder stands in selective sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Selection {
    /// Left out by the user: neither side of it is synced.
    Excluded,
    /// New on the server and larger than the limit: left out until the
    /// user decides.
    Undecided,
    /// Large, but the user let it in. Kept only until it has been synced
    /// once, so it isn't held back as a new large folder.
    Approved,
}

/// A folder's selective-sync state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectiveEntry {
    /// The folder, relative to the sync root.
    pub path: SyncPath,
    /// Its state.
    pub selection: Selection,
    /// Its size on the server when it was found, in bytes.
    pub size: Option<u64>,
}

/// One side's columns of a `conflicts` row: path, kind, size, mtime, ETag.
type SideColumns = (
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

/// One side of a conflict, as it was when found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictSide {
    /// Where the item is on this side.
    pub path: SyncPath,
    /// File or directory.
    pub kind: Kind,
    /// Size in bytes.
    pub size: u64,
    /// Modification time, Unix seconds.
    pub mtime: i64,
    /// The server's ETag (remote side only).
    pub etag: Option<String>,
}

/// A conflict waiting for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictRecord {
    /// The path it is known by.
    pub path: SyncPath,
    /// What kind of conflict (`both-modified`, `deleted-here`, …).
    pub kind: String,
    /// The local item, if there is one.
    pub local: Option<ConflictSide>,
    /// The server item, if there is one.
    pub remote: Option<ConflictSide>,
    /// When it was first found, Unix seconds.
    pub found_at: i64,
    /// The server version, downloaded so the user can look at it.
    pub staged: Option<PathBuf>,
    /// The ETag of the staged version.
    pub staged_etag: Option<String>,
}

/// One change to the journal. A batch of ops is applied atomically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Insert or replace an item.
    Put(Item),
    /// Remove one item (not its children).
    Remove(SyncPath),
    /// Remove an item and everything below it.
    RemoveTree(SyncPath),
    /// Move an item and everything below it. Fails if anything exists at
    /// the destination.
    MoveTree {
        /// The old path.
        from: SyncPath,
        /// The new path.
        to: SyncPath,
    },
    /// Set (`Some`) or clear (`None`) a value in the `meta` table.
    SetMeta {
        /// The key.
        key: String,
        /// The value.
        value: Option<String>,
    },
    /// Record or update an unfinished upload.
    PutUpload(Upload),
    /// Forget an upload (finished or abandoned).
    RemoveUpload(SyncPath),
    /// Note a download about to be renamed into place.
    PutPendingDownload(PendingDownload),
    /// Forget a pending download (recorded or abandoned).
    RemovePendingDownload(SyncPath),
    /// Record or update the error for a path.
    PutError(PathError),
    /// Forget the error for a path.
    RemoveError(SyncPath),
    /// Set a folder's selective-sync state.
    PutSelective(SelectiveEntry),
    /// Forget a folder's selective-sync state (it is synced normally).
    RemoveSelective(SyncPath),
    /// Record or update a conflict.
    PutConflict(ConflictRecord),
    /// Forget a conflict (resolved, or gone).
    RemoveConflict(SyncPath),
}

/// An open journal.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    reader: Mutex<Connection>,
    writer: writer::Writer,
}

impl Journal {
    /// Open or create the journal at `path`, migrating it to the current schema.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|source| Error::Io {
                path: dir.to_owned(),
                source,
            })?;
        }
        let mut conn = schema::connect(path)?;
        schema::migrate(&mut conn)?;
        let writer = writer::Writer::start(schema::connect(path)?);
        Ok(Self {
            path: path.to_owned(),
            reader: Mutex::new(conn),
            writer,
        })
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock leaves the connection usable;
        // SQLite rolls back any open statement.
        self.reader.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a batch of ops. The returned ticket resolves once the batch is
    /// committed; await it, or call [`WriteTicket::wait`] from sync code.
    pub fn write(&self, ops: Vec<Op>) -> WriteTicket {
        self.writer.submit(ops)
    }

    /// Tests (feature `faults`): commit the next `n` batches only and lose
    /// the rest, as a process killed before committing them would; `None`
    /// commits everything again. A lost batch's ticket resolves to
    /// [`Error::WriterGone`]. Returns whether any batch was lost since the
    /// last call.
    #[cfg(feature = "faults")]
    pub fn lose_writes_after(&self, n: Option<u32>) -> bool {
        self.writer.lose_writes_after(n)
    }

    /// A handle for queueing writes from other threads (see [`WriteHandle`]).
    pub fn write_handle(&self) -> WriteHandle {
        self.writer.handle()
    }

    /// Queue a batch and block until it is committed.
    pub fn write_blocking(&self, ops: Vec<Op>) -> Result<()> {
        self.write(ops).wait()
    }

    /// The item at `path`.
    pub fn get(&self, path: &SyncPath) -> Result<Option<Item>> {
        self.conn()
            .prepare_cached(&format!("SELECT {ITEM_COLUMNS} FROM items WHERE path = ?1"))?
            .query_row([path.as_str()], read_item)
            .optional()?
            .transpose()
    }

    /// Direct children of `dir`, in path order.
    pub fn children(&self, dir: &SyncPath) -> Result<Vec<Item>> {
        let (lo, hi) = subtree_range(dir);
        let prefix_chars = if dir.is_root() {
            0
        } else {
            dir.as_str().chars().count() as i64 + 1
        };
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS} FROM items
             WHERE path >= ?1 AND (?2 IS NULL OR path < ?2) AND path != ''
               AND instr(substr(path, ?3 + 1), '/') = 0
             ORDER BY path"
        ))?;
        let rows = stmt.query_map(params![lo, hi, prefix_chars], read_item)?;
        rows.map(|r| r?).collect()
    }

    /// Everything strictly below `dir`, in path order.
    pub fn descendants(&self, dir: &SyncPath) -> Result<Vec<Item>> {
        let (lo, hi) = subtree_range(dir);
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS} FROM items
             WHERE path >= ?1 AND (?2 IS NULL OR path < ?2) AND path != ''
             ORDER BY path"
        ))?;
        let rows = stmt.query_map(params![lo, hi], read_item)?;
        rows.map(|r| r?).collect()
    }

    /// Every item, in path order.
    pub fn all(&self) -> Result<Vec<Item>> {
        self.all_except(&[])
    }

    /// Every item except those strictly inside the folders `skip`, in path
    /// order. (A sync run doesn't need what is inside folders it knows are
    /// unchanged on both sides.)
    pub fn all_except(&self, skip: &[SyncPath]) -> Result<Vec<Item>> {
        if skip.iter().any(SyncPath::is_root) {
            return Ok(Vec::new());
        }
        // The ranges left out, as path bounds, without nested ones: those
        // that start inside an earlier one.
        let mut gaps: Vec<(String, String)> = skip
            .iter()
            .map(|d| {
                let (lo, hi) = subtree_range(d);
                (lo, hi.unwrap_or_default())
            })
            .collect();
        gaps.sort();
        let mut merged: Vec<(String, String)> = Vec::with_capacity(gaps.len());
        for (lo, hi) in gaps {
            match merged.last() {
                Some((_, last_hi)) if lo < *last_hi => {}
                _ => merged.push((lo, hi)),
            }
        }
        // What is read: everything between them.
        let mut ranges: Vec<(String, Option<String>)> = Vec::with_capacity(merged.len() + 1);
        let mut from = String::new();
        for (lo, hi) in merged {
            ranges.push((std::mem::replace(&mut from, hi), Some(lo)));
        }
        ranges.push((from, None));

        let conn = self.conn();
        let mut count = conn.prepare_cached(
            "SELECT count(*) FROM items
             WHERE path >= ?1 AND (?2 IS NULL OR path < ?2) AND path != ''",
        )?;
        // Room for all of them at once: grown by doubling, the vector would
        // hold up to twice what the rows need (with 100 000 items, 18 MB),
        // and both copies while it moves.
        let mut expected = 0usize;
        for (lo, hi) in &ranges {
            let n: i64 = count.query_row(params![lo, hi], |r| r.get(0))?;
            expected += usize::try_from(n).unwrap_or(0);
        }
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS} FROM items
             WHERE path >= ?1 AND (?2 IS NULL OR path < ?2) AND path != ''
             ORDER BY path"
        ))?;
        let mut out = Vec::with_capacity(expected);
        for (lo, hi) in &ranges {
            for row in stmt.query_map(params![lo, hi], read_item)? {
                out.push(row??);
            }
        }
        Ok(out)
    }

    /// Number of items.
    pub fn count(&self) -> Result<u64> {
        let n: i64 = self
            .conn()
            .query_row("SELECT count(*) FROM items", [], |r| r.get(0))?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// Items with this local identity (normally at most one).
    pub fn by_inode(&self, device: u64, inode: u64) -> Result<Vec<Item>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS} FROM items WHERE device = ?1 AND inode = ?2 ORDER BY path"
        ))?;
        let rows = stmt.query_map(params![to_sql_u64(device), to_sql_u64(inode)], read_item)?;
        rows.map(|r| r?).collect()
    }

    /// Items with this server file id (normally at most one).
    pub fn by_file_id(&self, file_id: &str) -> Result<Vec<Item>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS} FROM items WHERE file_id = ?1 ORDER BY path"
        ))?;
        let rows = stmt.query_map([file_id], read_item)?;
        rows.map(|r| r?).collect()
    }

    /// A value from the `meta` table.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()?)
    }

    /// The unfinished upload of `path`, if any.
    pub fn upload(&self, path: &SyncPath) -> Result<Option<Upload>> {
        self.conn()
            .prepare_cached(&format!(
                "SELECT {UPLOAD_COLUMNS} FROM uploads WHERE path = ?1"
            ))?
            .query_row([path.as_str()], read_upload)
            .optional()?
            .transpose()
    }

    /// All unfinished uploads.
    pub fn uploads(&self) -> Result<Vec<Upload>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {UPLOAD_COLUMNS} FROM uploads ORDER BY path"
        ))?;
        let rows = stmt.query_map([], read_upload)?;
        rows.map(|r| r?).collect()
    }

    /// All pending downloads (normally none: see [`PendingDownload`]).
    pub fn pending_downloads(&self) -> Result<Vec<PendingDownload>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT path, 0, {PENDING_ITEM_COLUMNS}, temp FROM pending_downloads ORDER BY path"
        ))?;
        let rows = stmt.query_map([], |r| {
            let temp: String = r.get(12)?;
            Ok(read_item(r)?.and_then(|item| {
                let temp = SyncPath::new(&temp).map_err(|e| corrupt(&temp, e.to_string()))?;
                Ok(PendingDownload { item, temp })
            }))
        })?;
        rows.map(|r| r?).collect()
    }

    /// The errors recorded for paths, in path order.
    pub fn errors(&self) -> Result<Vec<PathError>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT path, class, message, attempts, last_at, retry_at FROM errors ORDER BY path",
        )?;
        let rows = stmt.query_map([], |r| {
            let path: String = r.get(0)?;
            let attempts: i64 = r.get(3)?;
            let rest = (r.get(1)?, r.get(2)?, r.get(4)?, r.get(5)?);
            Ok((path, attempts, rest))
        })?;
        rows.map(|r| {
            let (path, attempts, (class, message, last_at, retry_at)) = r?;
            let p = SyncPath::new(&path).map_err(|e| corrupt(&path, e.to_string()))?;
            Ok(PathError {
                path: p,
                class,
                message,
                attempts: u32::try_from(attempts).unwrap_or(0),
                last_at,
                retry_at,
            })
        })
        .collect()
    }

    /// Selective-sync states, in path order.
    pub fn selective(&self) -> Result<Vec<SelectiveEntry>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare_cached("SELECT path, state, size FROM selective ORDER BY path")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?;
        rows.map(|r| {
            let (path, state, size) = r?;
            let p = SyncPath::new(&path).map_err(|e| corrupt(&path, e.to_string()))?;
            let selection = match state {
                0 => Selection::Excluded,
                1 => Selection::Undecided,
                2 => Selection::Approved,
                s => return Err(corrupt(&path, format!("unknown selective state {s}"))),
            };
            Ok(SelectiveEntry {
                path: p,
                selection,
                size: size.map(from_sql_u64),
            })
        })
        .collect()
    }

    /// Conflicts waiting for the user, in path order.
    pub fn conflicts(&self) -> Result<Vec<ConflictRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT path, kind, local_path, local_kind, local_size, local_mtime,
                    remote_path, remote_kind, remote_size, remote_mtime, remote_etag,
                    found_at, staged, staged_etag
             FROM conflicts ORDER BY path",
        )?;
        let rows = stmt.query_map([], |r| {
            let side = |o: usize, etag: Option<String>| -> rusqlite::Result<_> {
                let path: Option<String> = r.get(o)?;
                let kind: Option<i64> = r.get(o + 1)?;
                let size: Option<i64> = r.get(o + 2)?;
                let mtime: Option<i64> = r.get(o + 3)?;
                Ok((path, kind, size, mtime, etag))
            };
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                side(2, None)?,
                side(6, r.get(10)?)?,
                r.get::<_, i64>(11)?,
                r.get::<_, Option<String>>(12)?,
                r.get::<_, Option<String>>(13)?,
            ))
        })?;
        rows.map(|row| {
            let (path, kind, local, remote, found_at, staged, staged_etag) = row?;
            let p = SyncPath::new(&path).map_err(|e| corrupt(&path, e.to_string()))?;
            let side = |(sp, k, size, mtime, etag): SideColumns| -> Result<Option<ConflictSide>> {
                let Some(sp) = sp else { return Ok(None) };
                Ok(Some(ConflictSide {
                    path: SyncPath::new(&sp).map_err(|e| corrupt(&sp, e.to_string()))?,
                    kind: if k == Some(1) { Kind::Dir } else { Kind::File },
                    size: size.map_or(0, from_sql_u64),
                    mtime: mtime.unwrap_or(0),
                    etag,
                }))
            };
            Ok(ConflictRecord {
                path: p,
                kind,
                local: side(local)?,
                remote: side(remote)?,
                found_at,
                staged: staged.map(PathBuf::from),
                staged_etag,
            })
        })
        .collect()
    }

    /// The schema version of the open journal.
    pub fn schema_version(&self) -> Result<u32> {
        schema::user_version(&self.conn())
    }
}

/// `[lo, hi)` bounds of the paths strictly below `dir` in BINARY order:
/// `dir/` up to `dir0` (`'0'` is the byte after `'/'`). `hi` is `None` for
/// the root (everything).
fn subtree_range(dir: &SyncPath) -> (String, Option<String>) {
    if dir.is_root() {
        (String::new(), None)
    } else {
        (
            format!("{}/", dir.as_str()),
            Some(format!("{}0", dir.as_str())),
        )
    }
}

const ITEM_COLUMNS: &str = "path, kind, device, inode, local_mtime_ns, local_size, \
     file_id, etag, remote_mtime, remote_size, permissions, checksum";

/// `ITEM_COLUMNS` after `path, kind`, as stored in `pending_downloads`.
const PENDING_ITEM_COLUMNS: &str = "device, inode, local_mtime_ns, local_size, \
     file_id, etag, remote_mtime, remote_size, permissions, checksum";

const UPLOAD_COLUMNS: &str =
    "path, upload_id, total_len, chunk_size, local_mtime_ns, checksum, started_at";

/// SQLite integers are signed; store the bit pattern of a u64.
pub(crate) fn to_sql_u64(v: u64) -> i64 {
    i64::from_ne_bytes(v.to_ne_bytes())
}

fn from_sql_u64(v: i64) -> u64 {
    u64::from_ne_bytes(v.to_ne_bytes())
}

fn corrupt(path: &str, reason: impl Into<String>) -> Error {
    Error::Corrupt {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

/// Row → item. The outer `Result` is SQLite's; the inner one is ours.
fn read_item(r: &Row<'_>) -> rusqlite::Result<Result<Item>> {
    let path: String = r.get(0)?;
    let kind: i64 = r.get(1)?;
    let device: Option<i64> = r.get(2)?;
    let inode: Option<i64> = r.get(3)?;
    let local_mtime_ns: Option<i64> = r.get(4)?;
    let local_size: Option<i64> = r.get(5)?;
    let file_id: Option<String> = r.get(6)?;
    let etag: Option<String> = r.get(7)?;
    let remote_mtime: Option<i64> = r.get(8)?;
    let remote_size: Option<i64> = r.get(9)?;
    let permissions: Option<String> = r.get(10)?;
    let checksum: Option<String> = r.get(11)?;

    let build = || -> Result<Item> {
        let sync_path = SyncPath::new(&path).map_err(|e| corrupt(&path, e.to_string()))?;
        if sync_path.as_str() != path {
            return Err(corrupt(&path, "path is not normalized"));
        }
        let kind = match kind {
            0 => Kind::File,
            1 => Kind::Dir,
            k => return Err(corrupt(&path, format!("unknown kind {k}"))),
        };
        let local = match (device, inode, local_mtime_ns, local_size) {
            (Some(d), Some(i), Some(m), Some(s)) => Some(LocalState {
                device: from_sql_u64(d),
                inode: from_sql_u64(i),
                mtime_ns: m,
                size: from_sql_u64(s),
            }),
            (None, None, None, None) => None,
            _ => return Err(corrupt(&path, "partial local state")),
        };
        let remote = match (file_id, etag, remote_mtime, remote_size, permissions) {
            (Some(file_id), Some(etag), Some(mtime), Some(size), Some(permissions)) => {
                Some(RemoteState {
                    file_id,
                    etag,
                    mtime,
                    size: from_sql_u64(size),
                    permissions,
                })
            }
            (None, None, None, None, None) => None,
            _ => return Err(corrupt(&path, "partial remote state")),
        };
        Ok(Item {
            path: sync_path,
            kind,
            local,
            remote,
            checksum,
        })
    };
    Ok(build())
}

fn read_upload(r: &Row<'_>) -> rusqlite::Result<Result<Upload>> {
    let path: String = r.get(0)?;
    let upload_id: String = r.get(1)?;
    let total_len: i64 = r.get(2)?;
    let chunk_size: i64 = r.get(3)?;
    let local_mtime_ns: i64 = r.get(4)?;
    let checksum: Option<String> = r.get(5)?;
    let started_at: i64 = r.get(6)?;
    Ok(SyncPath::new(&path)
        .map_err(|e| corrupt(&path, e.to_string()))
        .map(|path| Upload {
            path,
            upload_id,
            total_len: from_sql_u64(total_len),
            chunk_size: from_sql_u64(chunk_size),
            local_mtime_ns,
            checksum,
            started_at,
        }))
}

#[cfg(test)]
mod tests;
