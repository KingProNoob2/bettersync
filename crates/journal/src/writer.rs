//! The writer thread: applies batches of ops, grouping whatever is queued
//! into one transaction.

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
#[cfg(feature = "faults")]
use std::sync::{Arc, atomic::AtomicI64, atomic::Ordering};
use std::task::{Context, Poll};
use std::thread::JoinHandle;

use futures::channel::oneshot;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::{Error, Op, Result, to_sql_u64};

/// Most batches merged into one transaction.
const MAX_GROUP: usize = 256;

struct Request {
    ops: Vec<Op>,
    reply: oneshot::Sender<Result<()>>,
}

#[derive(Debug)]
pub(crate) struct Writer {
    tx: Option<mpsc::Sender<Request>>,
    thread: Option<JoinHandle<()>>,
    #[cfg(feature = "faults")]
    budget: Budget,
}

/// Tests: how many more batches reach the database; the rest are lost, as
/// in a process killed before they were committed.
#[cfg(feature = "faults")]
#[derive(Debug, Clone)]
struct Budget(Arc<AtomicI64>);

#[cfg(feature = "faults")]
impl Budget {
    fn take(&self) -> bool {
        self.0.fetch_sub(1, Ordering::SeqCst) > 0
    }
}

impl Writer {
    pub(crate) fn start(conn: Connection) -> Self {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("journal-writer".into())
            .spawn(move || run(conn, rx))
            .expect("spawning the journal writer thread");
        Self {
            tx: Some(tx),
            thread: Some(thread),
            #[cfg(feature = "faults")]
            budget: Budget(Arc::new(AtomicI64::new(i64::MAX))),
        }
    }

    /// Tests: commit the next `n` batches only (`None`: all of them).
    #[cfg(feature = "faults")]
    pub(crate) fn lose_writes_after(&self, n: Option<u32>) -> bool {
        self.budget
            .0
            .swap(n.map_or(i64::MAX, i64::from), Ordering::SeqCst)
            < 0
    }

    pub(crate) fn submit(&self, ops: Vec<Op>) -> WriteTicket {
        let (reply, rx) = oneshot::channel();
        #[cfg(feature = "faults")]
        if !self.budget.take() {
            return WriteTicket { rx };
        }
        if let Some(tx) = &self.tx {
            // If the thread is gone, `reply` is dropped and the ticket
            // resolves to WriterGone.
            let _ = tx.send(Request { ops, reply });
        }
        WriteTicket { rx }
    }

    pub(crate) fn handle(&self) -> WriteHandle {
        WriteHandle {
            tx: self.tx.clone(),
            #[cfg(feature = "faults")]
            budget: self.budget.clone(),
        }
    }
}

/// Queues writes to a journal from anywhere, including blocking threads, so
/// a file operation and its record can be submitted in one step.
///
/// Keep handles short-lived: closing the journal waits until every handle
/// is dropped.
#[derive(Debug, Clone)]
pub struct WriteHandle {
    tx: Option<mpsc::Sender<Request>>,
    #[cfg(feature = "faults")]
    budget: Budget,
}

impl WriteHandle {
    /// Queue a batch, like [`crate::Journal::write`].
    pub fn write(&self, ops: Vec<Op>) -> WriteTicket {
        let (reply, rx) = oneshot::channel();
        #[cfg(feature = "faults")]
        if !self.budget.take() {
            return WriteTicket { rx };
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(Request { ops, reply });
        }
        WriteTicket { rx }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Closing the channel lets the thread finish what's queued and exit.
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Resolves when a batch has been committed (or failed).
#[derive(Debug)]
#[must_use = "the write may fail; check the result"]
pub struct WriteTicket {
    rx: oneshot::Receiver<Result<()>>,
}

impl WriteTicket {
    /// Block until the batch is committed.
    pub fn wait(self) -> Result<()> {
        futures::executor::block_on(self)
    }
}

impl Future for WriteTicket {
    type Output = Result<()>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.rx)
            .poll(cx)
            .map(|r| r.unwrap_or(Err(Error::WriterGone)))
    }
}

fn run(mut conn: Connection, rx: mpsc::Receiver<Request>) {
    while let Ok(first) = rx.recv() {
        let mut group = vec![first];
        while group.len() < MAX_GROUP {
            match rx.try_recv() {
                Ok(r) => group.push(r),
                Err(_) => break,
            }
        }
        commit_group(&mut conn, group);
    }
}

fn commit_group(conn: &mut Connection, group: Vec<Request>) {
    if group.len() > 1 {
        let together = transaction(conn, |tx| {
            group.iter().try_for_each(|req| apply(tx, &req.ops))
        });
        if together.is_ok() {
            for req in group {
                let _ = req.reply.send(Ok(()));
            }
            return;
        }
        // Something failed. Give every batch its own transaction, so the
        // others still commit and only the bad one reports its error.
    }
    for req in group {
        let result = transaction(conn, |tx| apply(tx, &req.ops));
        let _ = req.reply.send(result);
    }
}

fn transaction(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> Result<()>,
) -> Result<()> {
    // IMMEDIATE: take the write lock at the start. A deferred transaction
    // that reads first (MoveTree) fails at once with SQLITE_BUSY_SNAPSHOT
    // when another process (`bsync`) wrote meanwhile, instead of waiting
    // for the busy timeout.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    f(&tx)?;
    tx.commit()?;
    Ok(())
}

fn apply(tx: &Transaction<'_>, ops: &[Op]) -> Result<()> {
    for op in ops {
        match op {
            Op::Put(item) => {
                let l = item.local.as_ref();
                let r = item.remote.as_ref();
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO items (path, kind, device, inode, local_mtime_ns, local_size,
                        file_id, etag, remote_mtime, remote_size, permissions, checksum)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?
                .execute(params![
                    item.path.as_str(),
                    match item.kind {
                        crate::Kind::File => 0,
                        crate::Kind::Dir => 1,
                    },
                    l.map(|l| to_sql_u64(l.device)),
                    l.map(|l| to_sql_u64(l.inode)),
                    l.map(|l| l.mtime_ns),
                    l.map(|l| to_sql_u64(l.size)),
                    r.map(|r| r.file_id.as_str()),
                    r.map(|r| r.etag.as_str()),
                    r.map(|r| r.mtime),
                    r.map(|r| to_sql_u64(r.size)),
                    r.map(|r| r.permissions.as_str()),
                    item.checksum.as_deref(),
                ])?;
            }
            Op::Remove(path) => {
                tx.prepare_cached("DELETE FROM items WHERE path = ?1")?
                    .execute([path.as_str()])?;
            }
            Op::RemoveTree(path) => {
                if path.is_root() {
                    tx.prepare_cached("DELETE FROM items")?.execute([])?;
                } else {
                    tx.prepare_cached(
                        "DELETE FROM items WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
                    )?
                    .execute([path.as_str()])?;
                }
            }
            Op::MoveTree { from, to } => {
                if from.is_root() || to.is_root() || from.is_ancestor_of(to) {
                    return Err(Error::InvalidOp(format!("can't move {from} to {to}")));
                }
                let taken: i64 = tx
                    .prepare_cached(
                        "SELECT count(*) FROM items WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
                    )?
                    .query_row([to.as_str()], |r| r.get(0))?;
                if taken > 0 {
                    return Err(Error::InvalidOp(format!(
                        "can't move {from} to {to}: destination exists"
                    )));
                }
                // substr/length count characters, consistently.
                tx.prepare_cached(
                    "UPDATE items SET path = ?2 || substr(path, length(?1) + 1)
                     WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
                )?
                .execute([from.as_str(), to.as_str()])?;
                // With no item at the destination, rows of `uploads` and
                // `selective` there are stale: an excluded folder or an
                // interrupted upload in a folder deleted since (`RemoveTree`
                // removes only items). They'd make the moves below fail
                // the whole write on their primary key, again every run;
                // the moved folder's own rows replace them.
                for table in ["uploads", "selective"] {
                    tx.prepare_cached(&format!(
                        "DELETE FROM {table}
                         WHERE (path = ?2 OR (path >= ?2 || '/' AND path < ?2 || '0'))
                           AND NOT (path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0'))"
                    ))?
                    .execute([from.as_str(), to.as_str()])?;
                }
                tx.prepare_cached(
                    "UPDATE uploads SET path = ?2 || substr(path, length(?1) + 1)
                     WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
                )?
                .execute([from.as_str(), to.as_str()])?;
                // Selective sync follows the folder: an excluded folder
                // inside stays excluded after a rename.
                tx.prepare_cached(
                    "UPDATE selective SET path = ?2 || substr(path, length(?1) + 1)
                     WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
                )?
                .execute([from.as_str(), to.as_str()])?;
            }
            Op::SetMeta { key, value } => match value {
                Some(v) => {
                    tx.prepare_cached("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)")?
                        .execute([key, v])?;
                }
                None => {
                    tx.prepare_cached("DELETE FROM meta WHERE key = ?1")?
                        .execute([key])?;
                }
            },
            Op::PutUpload(u) => {
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO uploads (path, upload_id, total_len, chunk_size, local_mtime_ns, checksum, started_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?
                .execute(params![
                    u.path.as_str(),
                    u.upload_id,
                    to_sql_u64(u.total_len),
                    to_sql_u64(u.chunk_size),
                    u.local_mtime_ns,
                    u.checksum.as_deref(),
                    u.started_at,
                ])?;
            }
            Op::RemoveUpload(path) => {
                tx.prepare_cached("DELETE FROM uploads WHERE path = ?1")?
                    .execute([path.as_str()])?;
            }
            Op::PutPendingDownload(p) => {
                let (Some(l), Some(r)) = (&p.item.local, &p.item.remote) else {
                    return Err(Error::InvalidOp(format!(
                        "pending download of {} needs both states",
                        p.item.path
                    )));
                };
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO pending_downloads (path, temp, device, inode, local_mtime_ns,
                        local_size, file_id, etag, remote_mtime, remote_size, permissions, checksum)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?
                .execute(params![
                    p.item.path.as_str(),
                    p.temp.as_str(),
                    to_sql_u64(l.device),
                    to_sql_u64(l.inode),
                    l.mtime_ns,
                    to_sql_u64(l.size),
                    r.file_id,
                    r.etag,
                    r.mtime,
                    to_sql_u64(r.size),
                    r.permissions,
                    p.item.checksum.as_deref(),
                ])?;
            }
            Op::RemovePendingDownload(path) => {
                tx.prepare_cached("DELETE FROM pending_downloads WHERE path = ?1")?
                    .execute([path.as_str()])?;
            }
            Op::PutError(e) => {
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO errors (path, class, message, attempts, last_at, retry_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    e.path.as_str(),
                    e.class,
                    e.message,
                    i64::from(e.attempts),
                    e.last_at,
                    e.retry_at,
                ])?;
            }
            Op::RemoveError(path) => {
                tx.prepare_cached("DELETE FROM errors WHERE path = ?1")?
                    .execute([path.as_str()])?;
            }
            Op::PutSelective(e) => {
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO selective (path, state, size) VALUES (?1, ?2, ?3)",
                )?
                .execute(params![
                    e.path.as_str(),
                    match e.selection {
                        crate::Selection::Excluded => 0,
                        crate::Selection::Undecided => 1,
                        crate::Selection::Approved => 2,
                    },
                    e.size.map(to_sql_u64),
                ])?;
            }
            Op::RemoveSelective(path) => {
                tx.prepare_cached("DELETE FROM selective WHERE path = ?1")?
                    .execute([path.as_str()])?;
            }
            Op::PutConflict(c) => {
                let kind = |k: crate::Kind| match k {
                    crate::Kind::File => 0,
                    crate::Kind::Dir => 1,
                };
                let l = c.local.as_ref();
                let r = c.remote.as_ref();
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO conflicts (path, kind, local_path, local_kind,
                        local_size, local_mtime, remote_path, remote_kind, remote_size,
                        remote_mtime, remote_etag, found_at, staged, staged_etag)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                )?
                .execute(params![
                    c.path.as_str(),
                    c.kind,
                    l.map(|s| s.path.as_str()),
                    l.map(|s| kind(s.kind)),
                    l.map(|s| to_sql_u64(s.size)),
                    l.map(|s| s.mtime),
                    r.map(|s| s.path.as_str()),
                    r.map(|s| kind(s.kind)),
                    r.map(|s| to_sql_u64(s.size)),
                    r.map(|s| s.mtime),
                    r.and_then(|s| s.etag.as_deref()),
                    c.found_at,
                    c.staged.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    c.staged_etag.as_deref(),
                ])?;
            }
            Op::RemoveConflict(path) => {
                tx.prepare_cached("DELETE FROM conflicts WHERE path = ?1")?
                    .execute([path.as_str()])?;
            }
        }
    }
    Ok(())
}
