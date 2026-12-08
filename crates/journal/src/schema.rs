//! Connection setup and schema migrations.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior};

use crate::{Error, Result};

/// Migration scripts, in order. Script `i` takes the schema from version
/// `i` to `i + 1`. Never edit a script that has shipped; add a new one.
///
/// Tables for conflicts and the activity log arrive with the phases that
/// use them (7 and 8), as new migrations.
const MIGRATIONS: &[&str] = &[
    // 1: the base, unfinished uploads, and key/value metadata.
    "CREATE TABLE items (
        path           TEXT PRIMARY KEY NOT NULL,  -- SyncPath: NFC, '/'-separated, relative
        kind           INTEGER NOT NULL,           -- 0 file, 1 directory
        device         INTEGER,                    -- local identity (all four set, or none)
        inode          INTEGER,
        local_mtime_ns INTEGER,
        local_size     INTEGER,
        file_id        TEXT,                       -- remote identity (all five set, or none)
        etag           TEXT,
        remote_mtime   INTEGER,
        remote_size    INTEGER,
        permissions    TEXT,
        checksum       TEXT                        -- 'SHA1:…', the content both sides agreed on
    ) WITHOUT ROWID;
    CREATE INDEX items_inode ON items(device, inode) WHERE inode IS NOT NULL;
    CREATE INDEX items_file_id ON items(file_id) WHERE file_id IS NOT NULL;

    CREATE TABLE uploads (
        path           TEXT PRIMARY KEY NOT NULL,
        upload_id      TEXT NOT NULL,
        total_len      INTEGER NOT NULL,
        chunk_size     INTEGER NOT NULL,
        local_mtime_ns INTEGER NOT NULL,
        checksum       TEXT,
        started_at     INTEGER NOT NULL
    ) WITHOUT ROWID;

    CREATE TABLE meta (
        key   TEXT PRIMARY KEY NOT NULL,
        value TEXT NOT NULL
    ) WITHOUT ROWID;",
    // 2: downloads between "renamed into place" and "recorded", and errors
    // per path (for backoff and the UI).
    "CREATE TABLE pending_downloads (
        path           TEXT PRIMARY KEY NOT NULL,  -- where the file goes
        temp           TEXT NOT NULL,              -- the temporary file, relative to the root
        device         INTEGER NOT NULL,           -- the temporary file's identity and metadata
        inode          INTEGER NOT NULL,
        local_mtime_ns INTEGER NOT NULL,
        local_size     INTEGER NOT NULL,
        file_id        TEXT NOT NULL,              -- the server version downloaded
        etag           TEXT NOT NULL,
        remote_mtime   INTEGER NOT NULL,
        remote_size    INTEGER NOT NULL,
        permissions    TEXT NOT NULL,
        checksum       TEXT
    ) WITHOUT ROWID;

    CREATE TABLE errors (
        path      TEXT PRIMARY KEY NOT NULL,
        class     TEXT NOT NULL,                   -- 'transient', 'item', ...
        message   TEXT NOT NULL,
        attempts  INTEGER NOT NULL,                -- failed runs in a row
        last_at   INTEGER NOT NULL,                -- Unix seconds
        retry_at  INTEGER NOT NULL                 -- don't try before this (Unix seconds)
    ) WITHOUT ROWID;",
    // 3: selective sync. Folders left out by the user, new large folders
    // waiting for the user to decide, and large folders the user let in.
    "CREATE TABLE selective (
        path   TEXT PRIMARY KEY NOT NULL,          -- a server folder, relative to the root
        state  INTEGER NOT NULL,                   -- 0 excluded, 1 undecided, 2 approved
        size   INTEGER                             -- bytes, when it was found (undecided)
    ) WITHOUT ROWID;",
    // 4: conflicts waiting for the user, with the server copy staged for
    // looking at.
    "CREATE TABLE conflicts (
        path          TEXT PRIMARY KEY NOT NULL,   -- as the reconciler reports it
        kind          TEXT NOT NULL,               -- 'both-modified', 'deleted-here', ...
        local_path    TEXT,                        -- where it is here, if anywhere
        local_kind    INTEGER,                     -- 0 file, 1 directory
        local_size    INTEGER,
        local_mtime   INTEGER,                     -- Unix seconds
        remote_path   TEXT,                        -- where it is on the server, if anywhere
        remote_kind   INTEGER,
        remote_size   INTEGER,
        remote_mtime  INTEGER,
        remote_etag   TEXT,
        found_at      INTEGER NOT NULL,            -- Unix seconds
        staged        TEXT,                        -- the server copy, downloaded to look at
        staged_etag   TEXT                         -- the version staged
    ) WITHOUT ROWID;",
];

/// The schema version this build writes.
pub(crate) fn current_version() -> u32 {
    u32::try_from(MIGRATIONS.len()).expect("fewer than 2^32 migrations")
}

/// How long a connection waits for another one's lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn connect(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // WAL: readers don't block the writer. synchronous=NORMAL is durable
    // across app crashes; after a power cut the last commits may be lost,
    // which the engine survives (it re-detects "both sides already equal").
    set_wal(&conn)?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

/// Switch to WAL. That needs the database to itself for a moment, and
/// while another connection opens a new journal at the same time (the app
/// and `bsync`, say) SQLite may answer "database is locked" at once rather
/// than wait for the busy timeout (seen on Windows): try again until then.
fn set_wal(conn: &Connection) -> Result<()> {
    let deadline = std::time::Instant::now() + BUSY_TIMEOUT;
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            done => return Ok(done?),
        }
    }
}

pub(crate) fn user_version(conn: &Connection) -> Result<u32> {
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    Ok(u32::try_from(v).unwrap_or(u32::MAX))
}

pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    if user_version(conn)? == current_version() {
        return Ok(());
    }
    // The version is read again inside an IMMEDIATE transaction: when two
    // processes open a new journal at once, the second waits for the
    // first, then finds the work done.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found = user_version(&tx)?;
    let supported = current_version();
    if found > supported {
        return Err(Error::TooNew { found, supported });
    }
    for (i, script) in MIGRATIONS.iter().enumerate().skip(found as usize) {
        tx.execute_batch(script)?;
        tx.pragma_update(
            None,
            "user_version",
            i64::try_from(i + 1).unwrap_or(i64::MAX),
        )?;
        tracing::info!(version = i + 1, "journal migrated");
    }
    tx.commit()?;
    Ok(())
}
