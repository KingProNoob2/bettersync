//! The executor: carries out a reconciler [`Plan`] (`docs/PLAN.md` §3.4).
//!
//! - **Order and concurrency.** Ops start as soon as the ops they depend on
//!   have finished, up to [`ExecOptions::transfers`] uploads and downloads
//!   and [`ExecOptions::metadata`] other server or disk ops at a time.
//!   Journal-only ops run right away.
//! - **One journal commit per op**, after its effect, so a crash loses at
//!   most the record of ops in flight. The next run sees what they did and
//!   reconciles it (both sides equal: just recorded). The one exception,
//!   a download renamed into place but not recorded, is covered by
//!   [`journal::PendingDownload`] (see [`recover`]).
//! - **Guards.** Every op checks that what it's about to touch is still what
//!   the plan saw: local files by size and mtime, server files by ETag
//!   (`If-Match`), targets by not existing. A failed check is
//!   [`FailClass::Changed`]: not an error, the next run picks it up.
//! - **Errors** are classified (§3.4): transient ones are retried with
//!   backoff inside the op, item errors fail that op and the ops that depend
//!   on it, and auth or fatal errors stop the run.
//! - **Uploads** of new files up to [`ExecOptions::bulk_max_size`] go
//!   through bulk upload where the server supports it, if their folder is
//!   one this run created; files above [`ExecOptions::chunk_threshold`]
//!   through resumable chunked upload, and everything else through a
//!   single `PUT`. Bulk upload replaces what it finds, unlike every other
//!   write of a new file, so it's used only where nothing can be found:
//!   in a folder that didn't exist when this run made it. A new file in
//!   any other folder may have been created on the server since it was
//!   listed, and its create-only `PUT` then fails as `Changed`.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt, TryStreamExt};
use journal::{Journal, PendingDownload, Upload};
use nc_api::RetryPolicy;
use sha1::{Digest, Sha1};
use sync_path::SyncPath;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::reconcile::{
    Item, Kind, LocalGuard, LocalItem, LocalState, Op, Plan, RemoteItem, RemoteState,
};
use crate::remote::{BulkFile, ChunkSession, PutArgs, Remote, Stored};

/// Where local deletions go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trash {
    /// The OS trash. Where a volume has none, items are deleted (the server
    /// still has them in its trash bin).
    System,
    /// Move them into this folder (tests, and volumes without a trash).
    Folder(PathBuf),
}

/// Executor settings.
#[derive(Debug, Clone)]
pub struct ExecOptions {
    /// Uploads and downloads at a time.
    pub transfers: usize,
    /// Other server and disk ops at a time.
    pub metadata: usize,
    /// Retries of transient errors inside one op.
    pub retry: RetryPolicy,
    /// New files up to this size go through bulk upload (in folders the
    /// run created).
    pub bulk_max_size: u64,
    /// Files per bulk request.
    pub bulk_max_files: usize,
    /// Bulk requests at a time (each counts as a transfer too). Parallel
    /// bulk requests into the same folders contend for the same rows when
    /// the server updates folder ETags, so keep this low.
    pub bulk_parallel: usize,
    /// Files larger than this are uploaded in chunks.
    pub chunk_threshold: u64,
    /// Chunk size to start with, and the smallest (raised for very large
    /// files to stay within the server's chunk count limit). Chunks the
    /// server refuses as too large (413) shrink below it, down to
    /// [`MIN_CHUNK_SIZE`].
    pub chunk_size: u64,
    /// The largest chunk size. Chunks grow towards it as fast uploads
    /// show they would take [`CHUNK_TARGET`] or less (docs/PLAN.md §3.4).
    pub max_chunk_size: u64,
    /// Chunks of one file uploaded at a time, at most.
    pub parallel_chunks: usize,
    /// Chunk data held in memory at a time by one upload: larger chunks
    /// are sent fewer at a time.
    pub chunk_memory: u64,
    /// The measured upload rate, shared by the clones of these options so
    /// it carries over from one run to the next.
    pub chunk_rate: std::sync::Arc<ChunkRate>,
    /// Where local deletions go.
    pub trash: Trash,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            transfers: 6,
            metadata: 4,
            retry: RetryPolicy::default(),
            bulk_max_size: nc_api::upload::BULK_MAX_FILE_SIZE,
            bulk_max_files: nc_api::upload::BULK_MAX_FILES,
            bulk_parallel: 2,
            chunk_threshold: nc_api::upload::DEFAULT_CHUNK_SIZE,
            chunk_size: nc_api::upload::DEFAULT_CHUNK_SIZE,
            max_chunk_size: 64 << 20,
            parallel_chunks: 3,
            chunk_memory: 64 << 20,
            chunk_rate: std::sync::Arc::default(),
            trash: Trash::System,
        }
    }
}

/// How long a chunk should take to send: long enough that the per-request
/// cost doesn't matter, short enough that a failed chunk costs little.
pub const CHUNK_TARGET: Duration = Duration::from_secs(10);

/// The upload rate of one connection, in bytes per second, as measured on
/// whole chunks (a moving average), and the largest request body the
/// server is known to take.
#[derive(Debug, Default)]
pub struct ChunkRate {
    rate: std::sync::Mutex<Option<f64>>,
    limit: std::sync::Mutex<Option<u64>>,
}

impl ChunkRate {
    /// A chunk of `bytes` took `took` to send.
    pub fn note(&self, bytes: u64, took: Duration) {
        #[allow(clippy::cast_precision_loss)]
        let rate = bytes as f64 / took.as_secs_f64().max(1e-3);
        let mut avg = self
            .rate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *avg = Some(avg.map_or(rate, |a| a * 0.7 + rate * 0.3));
    }

    /// The rate so far, if any chunk was measured.
    pub fn get(&self) -> Option<f64> {
        *self
            .rate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A request body of `bytes` was refused as too large (413, usually
    /// from a proxy): from now on, send at most half that per request.
    pub fn too_large(&self, bytes: u64) {
        let mut limit = self
            .limit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let half = (bytes / 2).max(1);
        *limit = Some(limit.map_or(half, |l| l.min(half)));
    }

    /// The most bytes to send in one request, if a 413 said.
    pub fn limit(&self) -> Option<u64> {
        *self
            .limit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Chunks don't shrink below this (or the configured chunk size, if
/// smaller) when the server refuses them as too large.
pub const MIN_CHUNK_SIZE: u64 = 1 << 20;

/// The chunk size for a new upload: what takes [`CHUNK_TARGET`] at `rate`,
/// in whole MiB above one, between `min` and `max` (`min` with no rate yet).
pub fn adaptive_chunk_size(rate: Option<f64>, min: u64, max: u64) -> u64 {
    let Some(rate) = rate else { return min };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ideal = (rate * CHUNK_TARGET.as_secs_f64()).min(u64::MAX as f64) as u64;
    let mib = 1 << 20;
    let rounded = if ideal >= mib {
        ideal / mib * mib
    } else {
        ideal
    };
    rounded.clamp(min, max.max(min))
}

/// Why an op didn't succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailClass {
    /// Something changed since discovery (a guard failed). Not an error:
    /// the next run sees the change and plans for it.
    Changed,
    /// Network trouble, server overload, a locked file. Retry later.
    Transient,
    /// Something about this item: permissions, an invalid name.
    Item,
    /// The user's storage on the server is full (507). The run's other
    /// uploads aren't sent; everything else goes ahead.
    QuotaFull,
    /// The local disk is full. The run's other downloads aren't started;
    /// everything else goes ahead.
    DiskFull,
    /// The credentials were rejected. Stops the run.
    Auth,
    /// Nothing will work (journal broken, server unusable). Stops the run.
    Fatal,
}

impl FailClass {
    /// Whether the rest of the run should stop.
    pub fn stops_run(self) -> bool {
        matches!(self, Self::Auth | Self::Fatal)
    }

    /// Name stored in the journal's `errors` table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Transient => "transient",
            Self::Item => "item",
            Self::QuotaFull => "quota",
            Self::DiskFull => "disk-full",
            Self::Auth => "auth",
            Self::Fatal => "fatal",
        }
    }
}

/// An op that didn't succeed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ExecError {
    /// What kind of failure.
    pub class: FailClass,
    /// What went wrong.
    pub message: String,
    /// The server said the item is locked (423): who holds the lock is
    /// looked up for the message.
    locked: bool,
    /// The server refused the request body as too large (413).
    too_large: bool,
}

impl ExecError {
    fn new(class: FailClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            locked: false,
            too_large: false,
        }
    }

    fn locked(mut self) -> Self {
        self.locked = true;
        self
    }

    fn changed(message: impl Into<String>) -> Self {
        Self::new(FailClass::Changed, message)
    }
}

/// What happened to an op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpStatus {
    /// Never started (the run stopped or was cancelled first).
    NotRun,
    /// Done and recorded.
    Done,
    /// Failed.
    Failed(ExecError),
    /// Not started because an op it depends on didn't succeed.
    Skipped {
        /// That op.
        cause: usize,
    },
    /// Not started because its path is waiting to be retried later.
    Held,
}

/// The result of running a plan.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// One status per op of the plan.
    pub status: Vec<OpStatus>,
    /// The error that stopped the run, if one did.
    pub stopped: Option<ExecError>,
    /// The run was cancelled.
    pub cancelled: bool,
    /// Bytes uploaded.
    pub uploaded: u64,
    /// Bytes downloaded.
    pub downloaded: u64,
}

impl Outcome {
    /// Every op succeeded.
    pub fn all_done(&self) -> bool {
        self.status.iter().all(|s| *s == OpStatus::Done)
    }

    /// The failed ops and why.
    pub fn failures(&self) -> impl Iterator<Item = (usize, &ExecError)> {
        self.status.iter().enumerate().filter_map(|(i, s)| match s {
            OpStatus::Failed(e) => Some((i, e)),
            _ => None,
        })
    }
}

/// A transfer the executor is about to run, for a progress display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTransfer {
    /// Index in the plan.
    pub op: usize,
    /// The file.
    pub path: SyncPath,
    /// An upload (else a download).
    pub upload: bool,
    /// Its size in bytes.
    pub size: u64,
}

/// Progress, for the CLI and the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The run's transfers, sent once before the first op starts.
    Planned(Vec<PlannedTransfer>),
    /// An op started.
    Started {
        /// Index in the plan.
        op: usize,
        /// Sent with other small files in one bulk upload: no progress
        /// until the server answers for the whole batch.
        batched: bool,
    },
    /// Bytes transferred so far by a running op.
    Progress {
        /// Index in the plan.
        op: usize,
        /// Bytes done.
        done: u64,
        /// Bytes in total.
        total: u64,
    },
    /// An op finished.
    Finished {
        /// Index in the plan.
        op: usize,
        /// `None` when it succeeded.
        error: Option<ExecError>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Journal,
    Meta,
    Transfer,
    /// A bulk upload request: a transfer, limited separately too.
    Bulk,
}

/// Bytes moved by an op: (up, down).
type Moved = (u64, u64);

type Batch = Vec<(usize, Result<Moved, ExecError>)>;

/// Runs plans for one sync folder.
pub struct Executor<'a, R: Remote> {
    remote: &'a R,
    journal: &'a Journal,
    root: PathBuf,
    opts: ExecOptions,
    events: Option<UnboundedSender<Event>>,
    /// On-disk names that differ from the NFC path (see
    /// [`crate::local::LocalEntry::local_rel`]).
    local_names: HashMap<SyncPath, PathBuf>,
    /// Folders this run created on the server (a create-only `MKCOL` that
    /// succeeded): the only places bulk upload may write.
    made: std::sync::Mutex<std::collections::HashSet<SyncPath>>,
}

impl<R: Remote> std::fmt::Debug for Executor<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Executor")
            .field("root", &self.root)
            .field("opts", &self.opts)
            .finish_non_exhaustive()
    }
}

impl<'a, R: Remote> Executor<'a, R> {
    /// An executor for the folder at `root`.
    pub fn new(remote: &'a R, journal: &'a Journal, root: &Path, opts: ExecOptions) -> Self {
        Self {
            remote,
            journal,
            root: root.to_owned(),
            opts,
            events: None,
            local_names: HashMap::new(),
            made: std::sync::Mutex::default(),
        }
    }

    /// Send progress events here.
    #[must_use]
    pub fn with_events(mut self, events: UnboundedSender<Event>) -> Self {
        self.events = Some(events);
        self
    }

    /// Local names that aren't NFC on disk, by their sync path.
    #[must_use]
    pub fn with_local_names(mut self, names: HashMap<SyncPath, PathBuf>) -> Self {
        self.local_names = names;
        self
    }

    fn emit(&self, event: Event) {
        if let Some(tx) = &self.events {
            let _ = tx.send(event);
        }
    }

    fn local(&self, p: &SyncPath) -> PathBuf {
        local_path(&self.root, &self.local_names, p)
    }

    /// Run `plan`. Ops in `held` (and the ops that depend on them) aren't
    /// started. Cancelling stops at once: ops in flight are dropped, which
    /// is safe in the same way a crash is.
    pub async fn run(
        &self,
        plan: &Plan,
        held: &BTreeSet<usize>,
        cancel: &CancellationToken,
    ) -> Outcome {
        let n = plan.ops.len();
        let mut status = vec![OpStatus::NotRun; n];
        let mut waiting = vec![0usize; n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, planned) in plan.ops.iter().enumerate() {
            let deps: BTreeSet<usize> = planned.deps.iter().copied().filter(|&d| d < i).collect();
            waiting[i] = deps.len();
            for d in deps {
                dependents[d].push(i);
            }
        }
        let mut ready: VecDeque<usize> = (0..n).filter(|&i| waiting[i] == 0).collect();
        let mut bulk: Vec<usize> = Vec::new();
        let mut running: FuturesUnordered<BoxFuture<'_, (Lane, Batch)>> = FuturesUnordered::new();
        let (mut transfers, mut metadata, mut bulks) = (0usize, 0usize, 0usize);
        // Once the server's storage or the local disk is full, the uploads
        // or downloads still to come fail at once instead of being tried:
        // those at least as large as the smallest that didn't fit.
        let mut full = Full::default();
        let mut not_sent: Batch = Vec::new();
        let mut out = Outcome {
            status: Vec::new(),
            stopped: None,
            cancelled: false,
            uploaded: 0,
            downloaded: 0,
        };

        loop {
            if cancel.is_cancelled() {
                out.cancelled = true;
                break;
            }
            if out.stopped.is_none() {
                let mut deferred = VecDeque::new();
                while let Some(i) = ready.pop_front() {
                    if held.contains(&i) {
                        status[i] = OpStatus::Held;
                        skip_dependents(i, &dependents, &mut status);
                        continue;
                    }
                    let op = &plan.ops[i].op;
                    if let Some(e) = full.no_room(op) {
                        not_sent.push((i, Err(e)));
                        continue;
                    }
                    match lane(op) {
                        Lane::Journal => {
                            self.emit(Event::Started {
                                op: i,
                                batched: false,
                            });
                            running.push(self.single(i, op, Lane::Journal));
                        }
                        Lane::Transfer if self.bulk_eligible(op) => bulk.push(i),
                        Lane::Transfer if transfers < self.opts.transfers.max(1) => {
                            transfers += 1;
                            self.emit(Event::Started {
                                op: i,
                                batched: false,
                            });
                            running.push(self.single(i, op, Lane::Transfer));
                        }
                        Lane::Meta if metadata < self.opts.metadata.max(1) => {
                            metadata += 1;
                            self.emit(Event::Started {
                                op: i,
                                batched: false,
                            });
                            running.push(self.single(i, op, Lane::Meta));
                        }
                        _ => deferred.push_back(i),
                    }
                }
                ready = deferred;
                while !bulk.is_empty()
                    && transfers < self.opts.transfers.max(1)
                    && bulks < self.opts.bulk_parallel.max(1)
                {
                    let take = bulk.len().min(self.opts.bulk_max_files.max(1));
                    let batch: Vec<usize> = bulk.drain(..take).collect();
                    transfers += 1;
                    bulks += 1;
                    for &i in &batch {
                        self.emit(Event::Started {
                            op: i,
                            batched: true,
                        });
                    }
                    running.push(self.bulk_upload(plan, batch).boxed());
                }
            }
            let results = if not_sent.is_empty() {
                if running.is_empty() {
                    break;
                }
                let finished = tokio::select! {
                    () = cancel.cancelled() => {
                        out.cancelled = true;
                        break;
                    }
                    f = running.next() => f,
                };
                let Some((lane, results)) = finished else {
                    break;
                };
                match lane {
                    Lane::Transfer => transfers -= 1,
                    Lane::Bulk => {
                        transfers -= 1;
                        bulks -= 1;
                    }
                    Lane::Meta => metadata -= 1,
                    Lane::Journal => {}
                }
                results
            } else {
                std::mem::take(&mut not_sent)
            };
            for (i, result) in results {
                match result {
                    Ok((up, down)) => {
                        out.uploaded += up;
                        out.downloaded += down;
                        status[i] = OpStatus::Done;
                        self.emit(Event::Finished { op: i, error: None });
                        for &d in &dependents[i] {
                            waiting[d] -= 1;
                            if waiting[d] == 0 && status[d] == OpStatus::NotRun {
                                ready.push_back(d);
                            }
                        }
                    }
                    Err(mut e) => {
                        if e.locked
                            && let Some(path) = server_path(&plan.ops[i].op)
                            && let Some(holder) = self.remote.lock_holder(path).await
                        {
                            e.message = format!("{path} is {holder} on the server");
                        }
                        if e.class == FailClass::Changed {
                            tracing::info!(op = i, "{e}");
                        } else {
                            tracing::warn!(op = i, class = e.class.as_str(), "{e}");
                        }
                        if e.class.stops_run() && out.stopped.is_none() {
                            out.stopped = Some(e.clone());
                        }
                        if full.note(&plan.ops[i].op, e.class) {
                            // Uploads waiting for a bulk batch too.
                            bulk.retain(|&b| match full.no_room(&plan.ops[b].op) {
                                Some(e) => {
                                    not_sent.push((b, Err(e)));
                                    false
                                }
                                None => true,
                            });
                        }
                        self.emit(Event::Finished {
                            op: i,
                            error: Some(e.clone()),
                        });
                        status[i] = OpStatus::Failed(e);
                        skip_dependents(i, &dependents, &mut status);
                    }
                }
            }
        }
        out.status = status;
        out
    }

    /// Whether `op` may go through bulk upload. It creates or replaces
    /// without checks, so only for a new file in a folder this run created:
    /// anywhere else, someone may have created the file since the listing,
    /// and only a create-only `PUT` notices.
    fn bulk_eligible(&self, op: &Op) -> bool {
        matches!(op, Op::Upload { path, local, if_match: None }
            if local.size <= self.opts.bulk_max_size.min(self.opts.chunk_threshold)
                && self.remote.bulk_supported()
                && path.parent().is_some_and(|dir| self.made_here(&dir)))
    }

    /// Whether this run created the folder `dir` on the server.
    fn made_here(&self, dir: &SyncPath) -> bool {
        self.made
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(dir)
    }

    fn single<'b>(&'b self, i: usize, op: &'b Op, lane: Lane) -> BoxFuture<'b, (Lane, Batch)> {
        async move { (lane, vec![(i, self.exec(i, op).await)]) }.boxed()
    }

    async fn exec(&self, i: usize, op: &Op) -> Result<Moved, ExecError> {
        match op {
            Op::Record { item } => {
                self.commit(vec![journal::Op::Put(item.clone())]).await?;
                Ok((0, 0))
            }
            Op::JournalMove { from, to } => {
                self.commit(vec![journal::Op::MoveTree {
                    from: from.clone(),
                    to: to.clone(),
                }])
                .await?;
                Ok((0, 0))
            }
            Op::Forget { path } => {
                self.commit(vec![journal::Op::RemoveTree(path.clone())])
                    .await?;
                Ok((0, 0))
            }
            Op::MkdirLocal { path, remote } => self.mkdir_local(path, remote).await,
            Op::MkdirRemote { path } => self.mkdir_remote(path).await,
            Op::Upload {
                path,
                local,
                if_match,
            } => {
                let if_match = if_match.as_deref();
                let limit = self.opts.chunk_rate.limit();
                if local.size > self.opts.chunk_threshold || limit.is_some_and(|l| local.size > l) {
                    return self.upload_chunked(i, path, local, if_match).await;
                }
                match self.upload(path, local, if_match).await {
                    // Too large for a proxy in front of the server: send
                    // it in smaller pieces.
                    Err(e) if e.too_large && local.size > self.min_chunk_size() => {
                        self.opts.chunk_rate.too_large(local.size);
                        self.upload_chunked(i, path, local, if_match).await
                    }
                    r => r,
                }
            }
            Op::Download {
                path,
                remote,
                replace,
            } => self.download(i, path, remote, *replace).await,
            Op::MoveLocal { from, to, journal } => {
                let (f, t) = (self.local(from), self.local(to));
                blocking(move || {
                    platform::rename_noreplace(&f, &t).map_err(|e| io_error("moving", &f, &e))
                })
                .await?;
                self.move_journal(journal.as_ref()).await
            }
            Op::MoveRemote { from, to, journal } => {
                let tries = std::sync::atomic::AtomicU32::new(0);
                let moved = self
                    .retry("move", || {
                        tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        self.remote.rename(from, to)
                    })
                    .await;
                match moved {
                    Ok(()) => {}
                    // A retry after an attempt whose answer was lost: that
                    // attempt may have done it.
                    Err(e)
                        if tries.into_inner() > 1
                            && matches!(e.status(), Some(404 | 412))
                            && self.moved_anyway(from, to, journal.as_ref()).await => {}
                    Err(e) => {
                        return Err(remote_error(
                            &format!("moving {from} to {to}"),
                            &e,
                            &[404, 409, 412],
                        ));
                    }
                }
                self.move_journal(journal.as_ref()).await
            }
            Op::DeleteLocal {
                path,
                kind,
                guard,
                journal,
            } => {
                let target = self.local(path);
                let (kind, guard, trash) = (*kind, *guard, self.opts.trash.clone());
                blocking(move || delete_local(&target, kind, guard, &trash)).await?;
                self.commit(vec![journal::Op::RemoveTree(journal.clone())])
                    .await?;
                Ok((0, 0))
            }
            Op::DeleteRemote {
                path,
                kind,
                if_match,
                journal,
            } => {
                self.delete_remote(path, *kind, if_match.as_deref(), journal)
                    .await
            }
        }
    }

    async fn commit(&self, ops: Vec<journal::Op>) -> Result<(), ExecError> {
        self.journal
            .write(ops)
            .await
            .map_err(|e| ExecError::new(FailClass::Fatal, format!("writing the journal: {e}")))
    }

    /// After a failed retry of a move: whether an earlier attempt did it.
    /// The source must be gone, and the target there (the same item, if
    /// the journal knows its file id).
    async fn moved_anyway(
        &self,
        from: &SyncPath,
        to: &SyncPath,
        journal: Option<&(SyncPath, SyncPath)>,
    ) -> bool {
        if !matches!(self.remote.stat(from).await, Err(e) if e.status() == Some(404)) {
            return false;
        }
        let Ok(now) = self.remote.stat(to).await else {
            return false;
        };
        let known = journal
            .and_then(|(f, _)| self.journal.get(f).ok().flatten())
            .and_then(|i| i.remote)
            .map(|r| r.file_id);
        known.is_none_or(|id| id == now.file_id)
    }

    async fn move_journal(
        &self,
        journal: Option<&(SyncPath, SyncPath)>,
    ) -> Result<Moved, ExecError> {
        if let Some((from, to)) = journal {
            self.commit(vec![journal::Op::MoveTree {
                from: from.clone(),
                to: to.clone(),
            }])
            .await?;
        }
        Ok((0, 0))
    }

    async fn retry<T, F, Fut>(&self, what: &str, op: F) -> nc_api::Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = nc_api::Result<T>>,
    {
        self.opts.retry.run(what, op).await
    }

    async fn mkdir_local(&self, path: &SyncPath, remote: &RemoteItem) -> Result<Moved, ExecError> {
        let target = self.local(path);
        let local = blocking(move || {
            match std::fs::create_dir(&target) {
                Ok(()) => {}
                // Created here meanwhile: it's the same folder now.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && target.is_dir() => {}
                Err(e) => return Err(io_error("creating", &target, &e)),
            }
            local_state(&target)
        })
        .await?;
        self.commit(vec![journal::Op::Put(Item {
            path: path.clone(),
            kind: Kind::Dir,
            local: Some(local),
            remote: Some(RemoteState {
                file_id: remote.file_id.clone(),
                etag: String::new(),
                mtime: remote.mtime,
                size: 0,
                permissions: remote.permissions.clone(),
            }),
            checksum: None,
        })])
        .await?;
        Ok((0, 0))
    }

    async fn mkdir_remote(&self, path: &SyncPath) -> Result<Moved, ExecError> {
        let target = self.local(path);
        let local = blocking(move || {
            let state = local_state(&target)?;
            if target.is_dir() {
                Ok(state)
            } else {
                Err(ExecError::changed(format!(
                    "{} is no longer a folder",
                    target.display()
                )))
            }
        })
        .await?;
        let stored = match self.retry("mkcol", || self.remote.mkdir(path)).await {
            Ok(s) => {
                self.made
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(path.clone());
                s
            }
            // Already a folder: made by an attempt whose answer was lost,
            // or by someone else. Either way, it's the folder wanted.
            Err(e) if e.status() == Some(405) => match self.remote.stat(path).await {
                Ok(now) if now.kind == Kind::Dir => Stored {
                    etag: String::new(),
                    file_id: now.file_id,
                    mtime: now.mtime,
                },
                _ => return Err(remote_error(&format!("creating {path}"), &e, &[405, 409])),
            },
            Err(e) => return Err(remote_error(&format!("creating {path}"), &e, &[405, 409])),
        };
        self.commit(vec![journal::Op::Put(Item {
            path: path.clone(),
            kind: Kind::Dir,
            local: Some(local),
            remote: Some(RemoteState {
                file_id: stored.file_id,
                etag: String::new(),
                mtime: stored.mtime,
                size: 0,
                permissions: String::new(),
            }),
            checksum: None,
        })])
        .await?;
        Ok((0, 0))
    }

    /// Permissions to record for a file this run wrote: what the journal
    /// knew, or nothing (unknown, which never blocks). The next listing of
    /// its folder, whose ETag changed with the write, fills them in.
    fn known_permissions(&self, path: &SyncPath) -> String {
        self.journal
            .get(path)
            .ok()
            .flatten()
            .and_then(|i| i.remote)
            .map(|r| r.permissions)
            .unwrap_or_default()
    }

    async fn upload(
        &self,
        path: &SyncPath,
        local: &LocalItem,
        if_match: Option<&str>,
    ) -> Result<Moved, ExecError> {
        let file = self.local(path);
        let guard = (local.size, local.mtime_ns);
        let (data, state) = blocking(move || read_stable(&file, guard)).await?;
        let checksum = sha1_hex(&data);
        let mtime = upload_mtime(local.mtime_ns);
        self.put_file(path, data, state, checksum, mtime, if_match)
            .await
    }

    /// Send a file read already in one `PUT`, and record it.
    async fn put_file(
        &self,
        path: &SyncPath,
        data: Bytes,
        state: LocalState,
        checksum: String,
        mtime: i64,
        if_match: Option<&str>,
    ) -> Result<Moved, ExecError> {
        let args = PutArgs {
            mtime,
            checksum: checksum.clone(),
            if_match: if_match.map(str::to_owned),
        };
        let size = data.len() as u64;
        let stored = match self
            .retry("upload", || self.remote.put(path, data.clone(), &args))
            .await
        {
            Ok(s) => s,
            Err(e) => self
                .landed_anyway(path, &checksum, args.mtime)
                .await
                .ok_or_else(|| remote_error(&format!("uploading {path}"), &e, &[404, 409, 412]))?,
        };
        self.record_upload(path, state, &stored, size, checksum, vec![])
            .await?;
        Ok((size, 0))
    }

    /// After a failed write: maybe it did arrive and only the answer was
    /// lost. Then the server has a file with our checksum.
    async fn landed_anyway(&self, path: &SyncPath, checksum: &str, mtime: i64) -> Option<Stored> {
        let item = self.remote.stat(path).await.ok()?;
        (item.kind == Kind::File && item.checksum.as_deref() == Some(checksum)).then_some(Stored {
            etag: item.etag,
            file_id: item.file_id,
            mtime: if item.mtime == 0 { mtime } else { item.mtime },
        })
    }

    async fn record_upload(
        &self,
        path: &SyncPath,
        local: LocalState,
        stored: &Stored,
        size: u64,
        checksum: String,
        mut extra: Vec<journal::Op>,
    ) -> Result<(), ExecError> {
        let permissions = self.known_permissions(path);
        extra.insert(
            0,
            journal::Op::Put(Item {
                path: path.clone(),
                kind: Kind::File,
                local: Some(local),
                remote: Some(RemoteState {
                    file_id: stored.file_id.clone(),
                    etag: stored.etag.clone(),
                    mtime: stored.mtime,
                    size,
                    permissions,
                }),
                checksum: Some(checksum),
            }),
        );
        self.commit(extra).await
    }

    async fn bulk_upload<'b>(&'b self, plan: &'b Plan, batch: Vec<usize>) -> (Lane, Batch) {
        let mut results: Batch = Vec::new();
        let mut files = Vec::new();
        let mut meta = Vec::new();
        for i in batch {
            let Op::Upload { path, local, .. } = &plan.ops[i].op else {
                continue;
            };
            let file = self.local(path);
            let guard = (local.size, local.mtime_ns);
            match blocking(move || read_stable(&file, guard)).await {
                Ok((data, state)) => {
                    let checksum = sha1_hex(&data);
                    let mtime = upload_mtime(local.mtime_ns);
                    files.push(BulkFile {
                        path: path.clone(),
                        mtime,
                        data,
                    });
                    meta.push((i, state, checksum));
                }
                Err(e) => results.push((i, Err(e))),
            }
        }
        if files.is_empty() {
            return (Lane::Bulk, results);
        }
        // Batches within the largest request the server is known to take;
        // a batch it refuses as too large is split in two.
        let mut todo: Vec<(std::ops::Range<usize>, bool)> = split_by_size(
            &files
                .iter()
                .map(|f| f.data.len() as u64)
                .collect::<Vec<_>>(),
            self.opts.chunk_rate.limit(),
        )
        .into_iter()
        .rev()
        .map(|r| (r, false))
        .collect();
        while let Some((range, alone)) = todo.pop() {
            let batch = &files[range.clone()];
            if alone {
                // One at a time, with a plain PUT.
                for (f, (i, state, checksum)) in batch.iter().zip(&meta[range.clone()]) {
                    let r = self
                        .put_file(
                            &f.path,
                            f.data.clone(),
                            *state,
                            checksum.clone(),
                            f.mtime,
                            None,
                        )
                        .await;
                    results.push((*i, r));
                }
                continue;
            }
            match self.retry("bulk upload", || self.remote.bulk(batch)).await {
                Ok(stored) => {
                    for ((f, (i, state, checksum)), s) in
                        batch.iter().zip(&meta[range.clone()]).zip(stored)
                    {
                        let size = f.data.len() as u64;
                        let r = match s {
                            Ok(stored) => self
                                .record_upload(
                                    &f.path,
                                    *state,
                                    &stored,
                                    size,
                                    checksum.clone(),
                                    vec![],
                                )
                                .await
                                .map(|()| (size, 0)),
                            // A file locked on the server is busy, not broken.
                            Err(msg) if msg.to_ascii_lowercase().contains("locked") => {
                                Err(ExecError::new(
                                    FailClass::Transient,
                                    format!("uploading {}: {msg}", f.path),
                                )
                                .locked())
                            }
                            Err(msg) => Err(ExecError::new(
                                FailClass::Item,
                                format!("uploading {}: {msg}", f.path),
                            )),
                        };
                        results.push((*i, r));
                    }
                }
                Err(e) if e.is_too_large() && range.len() > 1 => {
                    let bytes = batch.iter().map(|f| f.data.len() as u64).sum();
                    self.opts.chunk_rate.too_large(bytes);
                    let mid = range.start + range.len() / 2;
                    todo.push((mid..range.end, false));
                    todo.push((range.start..mid, false));
                }
                // Too large even alone, or an answer that can't be read
                // (the files may have arrived or not): send them singly.
                // A file that did arrive fails its create-only PUT, and the
                // next run compares it.
                Err(e) if e.is_too_large() || matches!(e, nc_api::Error::InvalidResponse(_)) => {
                    tracing::warn!("bulk upload: {e}; sending the files one by one");
                    todo.push((range, true));
                }
                Err(e) => {
                    let err = remote_error("bulk upload", &e, &[]);
                    results.extend(meta[range].iter().map(|(i, ..)| (*i, Err(err.clone()))));
                }
            }
        }
        (Lane::Bulk, results)
    }

    /// The smallest chunk size a 413 can shrink chunks to.
    fn min_chunk_size(&self) -> u64 {
        self.opts.chunk_size.clamp(1, MIN_CHUNK_SIZE)
    }

    fn chunk_size_for(&self, size: u64) -> u64 {
        adaptive_chunk_size(
            self.opts.chunk_rate.get(),
            self.opts.chunk_size.max(1),
            self.opts.max_chunk_size,
        )
        .min(self.opts.chunk_rate.limit().unwrap_or(u64::MAX))
        .max(self.min_chunk_size())
        .max(size.div_ceil(nc_api::upload::MAX_CHUNKS))
    }

    async fn upload_chunked(
        &self,
        i: usize,
        path: &SyncPath,
        local: &LocalItem,
        if_match: Option<&str>,
    ) -> Result<Moved, ExecError> {
        let file = self.local(path);
        let hashed = {
            let file = file.clone();
            blocking(move || {
                crate::hash::hash_file(&file).map_err(|e| match e {
                    crate::hash::HashError::Changed { .. } => {
                        ExecError::changed(format!("{} changed while it was read", file.display()))
                    }
                    crate::hash::HashError::Io { source, .. } => {
                        io_error("reading", &file, &source)
                    }
                    crate::hash::HashError::Stopped => {
                        ExecError::new(FailClass::Fatal, "hasher stopped")
                    }
                })
            })
            .await?
        };
        if hashed.size != local.size || hashed.mtime_ns != local.mtime_ns {
            return Err(ExecError::changed(format!(
                "{} changed since the scan",
                file.display()
            )));
        }
        let checksum = hashed.checksum;

        let (session, sent) = loop {
            let (session, done) = self.chunk_session(path, local, &checksum).await?;
            match self.send_chunks(i, &file, &session, &done).await {
                Ok(sent) => break (session, sent),
                // Chunks too large for a proxy in front of the server:
                // start again with smaller ones, down to a floor.
                Err(e) if e.too_large => {
                    self.drop_session(&session).await?;
                    self.opts.chunk_rate.too_large(session.chunk_size);
                    if self.chunk_size_for(local.size) >= session.chunk_size {
                        return Err(ExecError::new(
                            FailClass::Item,
                            format!(
                                "uploading {path}: the server refuses requests of {} bytes",
                                session.chunk_size
                            ),
                        ));
                    }
                    tracing::info!(path = %path, chunk_size = session.chunk_size, "chunks too large; trying smaller ones");
                }
                Err(e) => return Err(e),
            }
        };

        // The file must not have changed while it was sent: the same size
        // and time, and the bytes read for sending the ones hashed first.
        let state = {
            let file = file.clone();
            blocking(move || local_state(&file)).await?
        };
        if state.size != local.size || state.mtime_ns != local.mtime_ns || sent != checksum {
            self.drop_session(&session).await?;
            return Err(ExecError::changed(format!(
                "{} changed during the upload",
                file.display()
            )));
        }
        let args = PutArgs {
            mtime: upload_mtime(local.mtime_ns),
            checksum: checksum.clone(),
            if_match: if_match.map(str::to_owned),
        };
        let total = session.total_len;
        let stored = match self
            .retry("chunk finish", || self.remote.chunk_finish(&session, &args))
            .await
        {
            Ok(s) => s,
            Err(e) => {
                if let Some(s) = self.landed_anyway(path, &checksum, args.mtime).await {
                    s
                } else {
                    let err = remote_error(&format!("uploading {path}"), &e, &[404, 409, 412]);
                    if err.class != FailClass::Transient {
                        self.drop_session(&session).await?;
                    }
                    return Err(err);
                }
            }
        };
        self.record_upload(
            path,
            state,
            &stored,
            total,
            checksum,
            vec![journal::Op::RemoveUpload(path.clone())],
        )
        .await?;
        Ok((total, 0))
    }

    /// The session to upload `path` with, and the chunks it has already: one
    /// from an earlier run if it's for this content, else a new one.
    async fn chunk_session(
        &self,
        path: &SyncPath,
        local: &LocalItem,
        checksum: &str,
    ) -> Result<(ChunkSession, Vec<u32>), ExecError> {
        if let Some(u) = self.journal.upload(path).map_err(journal_error)? {
            let s = ChunkSession {
                id: u.upload_id.clone(),
                path: path.clone(),
                total_len: u.total_len,
                chunk_size: u.chunk_size,
            };
            let same = u.total_len == local.size
                && u.local_mtime_ns == local.mtime_ns
                && u.checksum.as_deref() == Some(checksum)
                && u.chunk_size > 0
                // Not with chunks larger than the server takes.
                && self
                    .opts
                    .chunk_rate
                    .limit()
                    .is_none_or(|l| u.chunk_size <= l);
            if same
                && let Ok(done) = self
                    .retry("chunk list", || self.remote.chunk_done(&s))
                    .await
            {
                tracing::info!(path = %path, done = done.len(), of = s.chunk_count(), "resuming upload");
                return Ok((s, done));
            }
            self.drop_session(&s).await?;
        }
        let chunk_size = self.chunk_size_for(local.size);
        let s = self
            .retry("chunk start", || {
                self.remote.chunk_start(path, local.size, chunk_size)
            })
            .await
            .map_err(|e| remote_error(&format!("uploading {path}"), &e, &[]))?;
        self.commit(vec![journal::Op::PutUpload(Upload {
            path: path.clone(),
            upload_id: s.id.clone(),
            total_len: s.total_len,
            chunk_size: s.chunk_size,
            local_mtime_ns: local.mtime_ns,
            checksum: Some(checksum.to_owned()),
            started_at: unix_now(),
        })])
        .await?;
        Ok((s, Vec::new()))
    }

    /// Throw a session away, on the server and in the journal.
    async fn drop_session(&self, session: &ChunkSession) -> Result<(), ExecError> {
        let _ = self.remote.chunk_abort(session).await;
        self.commit(vec![journal::Op::RemoveUpload(session.path.clone())])
            .await
    }

    /// Send the chunks the server doesn't have yet. Every chunk is read in
    /// order, those the server has too, and hashed as read: returns the
    /// checksum of the bytes the server ends up with.
    async fn send_chunks(
        &self,
        i: usize,
        file: &Path,
        session: &ChunkSession,
        done: &[u32],
    ) -> Result<String, ExecError> {
        let total = session.total_len;
        let confirmed = std::sync::atomic::AtomicU64::new(
            done.iter()
                .map(|&c| {
                    let r = session.chunk_range(c);
                    r.end - r.start
                })
                .sum(),
        );
        let hasher = std::sync::Arc::new(std::sync::Mutex::new(Sha1::new()));
        let confirmed = &confirmed;
        futures::stream::iter(1..=session.chunk_count())
            // One read at a time, in order, so the hash is of the file.
            .then(|index| {
                let (f, range, hasher) =
                    (file.to_owned(), session.chunk_range(index), hasher.clone());
                let skip = done.contains(&index);
                blocking(move || {
                    let data = read_range(&f, range)?;
                    hasher
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .update(&data);
                    Ok((!skip).then_some((index, data)))
                })
                .boxed()
            })
            .boxed()
            .try_filter_map(futures::future::ok)
            .map_ok(|(index, data)| async move {
                let range = session.chunk_range(index);
                let started = std::time::Instant::now();
                self.retry("chunk upload", || {
                    self.remote.chunk_put(session, index, data.clone())
                })
                .await
                .map_err(|e| remote_error(&format!("uploading {}", session.path), &e, &[]))?;
                // Only whole chunks: the last one is often short.
                if range.end - range.start == session.chunk_size {
                    self.opts
                        .chunk_rate
                        .note(session.chunk_size, started.elapsed());
                }
                let now = confirmed.fetch_add(
                    range.end - range.start,
                    std::sync::atomic::Ordering::Relaxed,
                ) + (range.end - range.start);
                self.emit(Event::Progress {
                    op: i,
                    done: now,
                    total,
                });
                Ok::<(), ExecError>(())
            })
            .try_buffer_unordered(chunks_at_once(
                session.chunk_size,
                self.opts.chunk_memory,
                self.opts.parallel_chunks,
            ))
            .try_collect::<()>()
            .await?;
        let sum = hasher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .finalize();
        Ok(format!("SHA1:{}", hex::encode(sum)))
    }

    async fn download(
        &self,
        i: usize,
        path: &SyncPath,
        remote: &RemoteItem,
        replace: Option<LocalGuard>,
    ) -> Result<Moved, ExecError> {
        let target = self.local(path);
        let temp_name = format!(".~bsync-{:016x}.part", fastrand::u64(..));
        let temp_rel = path
            .parent()
            .unwrap_or_default()
            .join(&temp_name)
            .map_err(|e| ExecError::new(FailClass::Item, e.to_string()))?;
        let temp = target.with_file_name(&temp_name);
        // Removes the temporary file when the download fails, and when it's
        // dropped half way (the run was cancelled).
        let guard = TempFile(Some(temp.clone()));
        let result = self
            .download_into(i, path, remote, replace, &target, &temp, &temp_rel)
            .await;
        if result.is_ok() {
            guard.keep();
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_into(
        &self,
        i: usize,
        path: &SyncPath,
        remote: &RemoteItem,
        replace: Option<LocalGuard>,
        target: &Path,
        temp: &Path,
        temp_rel: &SyncPath,
    ) -> Result<Moved, ExecError> {
        let total = remote.size;
        let progress = |done| self.emit(Event::Progress { op: i, done, total });
        let fetched = self
            .retry("download", || async {
                let mut file = tokio::fs::File::create(temp).await?;
                let mut w = HashingWriter::new(&mut file);
                let fetched = self.remote.get(path, &mut w, &progress).await?;
                let (checksum, len) = w.finish();
                file.sync_all().await?;
                if let Some(c) = &fetched.checksum
                    && *c != checksum
                {
                    return Err(nc_api::Error::Interrupted(format!(
                        "checksum mismatch: the server said {c}, got {checksum}"
                    )));
                }
                Ok((fetched, checksum, len))
            })
            .await
            .map_err(|e| remote_error(&format!("downloading {path}"), &e, &[404]));
        let (fetched, checksum, len) = fetched?;
        if fetched.etag.as_ref().is_some_and(|e| *e != remote.etag)
            || remote.checksum.as_ref().is_some_and(|c| *c != checksum)
            || len != remote.size
        {
            return Err(ExecError::changed(format!(
                "{path} changed on the server since the listing"
            )));
        }

        // Keep the server's modification time, then note the download
        // before it becomes visible.
        let mtime = remote.mtime;
        let local = {
            let temp = temp.to_owned();
            blocking(move || {
                let t = UNIX_EPOCH + Duration::from_secs(u64::try_from(mtime).unwrap_or(0));
                std::fs::File::options()
                    .write(true)
                    .open(&temp)
                    .and_then(|f| f.set_modified(t))
                    .map_err(|e| io_error("setting the time of", &temp, &e))?;
                local_state(&temp)
            })
            .await?
        };
        let item = Item {
            path: path.clone(),
            kind: Kind::File,
            local: Some(local),
            remote: Some(RemoteState {
                file_id: remote.file_id.clone(),
                etag: remote.etag.clone(),
                mtime: remote.mtime,
                size: remote.size,
                permissions: remote.permissions.clone(),
            }),
            checksum: Some(checksum),
        };
        self.commit(vec![journal::Op::PutPendingDownload(PendingDownload {
            item: item.clone(),
            temp: temp_rel.clone(),
        })])
        .await?;
        // Rename and submit the record in one step on the blocking thread:
        // if this run is cancelled meanwhile, the step still completes as a
        // whole, so the next run never sees the file placed but unrecorded
        // (with its pending entry already cleaned up).
        let placed = {
            let (temp, target) = (temp.to_owned(), target.to_owned());
            let writer = self.journal.write_handle();
            let record = vec![
                journal::Op::Put(item),
                journal::Op::RemovePendingDownload(path.clone()),
            ];
            blocking(move || {
                place(&temp, &target, replace)?;
                Ok(writer.write(record))
            })
            .await
        };
        match placed {
            Ok(ticket) => ticket.await.map_err(|e| {
                ExecError::new(FailClass::Fatal, format!("writing the journal: {e}"))
            })?,
            Err(e) => {
                self.commit(vec![journal::Op::RemovePendingDownload(path.clone())])
                    .await?;
                return Err(e);
            }
        }
        Ok((0, len))
    }

    async fn delete_remote(
        &self,
        path: &SyncPath,
        kind: Kind,
        if_match: Option<&str>,
        journal_path: &SyncPath,
    ) -> Result<Moved, ExecError> {
        // Nextcloud ignores `If-Match` on folders (it always fails), so check
        // the folder ourselves: its ETag changes when anything below it
        // does. Otherwise compare the whole tree with the journal.
        let if_match = if kind == Kind::Dir {
            let same = match if_match {
                Some(etag) => match self.retry("stat", || self.remote.stat(path)).await {
                    Ok(now) => now.kind == Kind::Dir && now.etag == etag,
                    Err(e) if e.status() == Some(404) => true,
                    Err(e) => return Err(remote_error(&format!("checking {path}"), &e, &[])),
                },
                None => false,
            };
            if !same {
                self.check_remote_tree(path, journal_path).await?;
            }
            None
        } else {
            if_match
        };
        match self
            .retry("delete", || self.remote.delete(path, if_match))
            .await
        {
            Ok(()) => {}
            // Already gone (or the answer to an earlier attempt was lost).
            Err(e) if e.status() == Some(404) => {}
            Err(e) => return Err(remote_error(&format!("deleting {path}"), &e, &[412])),
        }
        self.commit(vec![journal::Op::RemoveTree(journal_path.clone())])
            .await?;
        Ok((0, 0))
    }

    /// Before deleting a server folder without an ETag check: list it and
    /// make sure it holds exactly what the journal knows.
    async fn check_remote_tree(
        &self,
        path: &SyncPath,
        journal_path: &SyncPath,
    ) -> Result<(), ExecError> {
        let known: HashMap<SyncPath, Item> = self
            .journal
            .descendants(journal_path)
            .map_err(journal_error)?
            .into_iter()
            .filter_map(|i| Some((i.path.rebase(journal_path, path)?, i)))
            .collect();
        let mut dirs = vec![path.clone()];
        while let Some(dir) = dirs.pop() {
            let listing = self
                .retry("list", || self.remote.list(&dir))
                .await
                .map_err(|e| remote_error(&format!("listing {dir}"), &e, &[404]))?;
            if !listing.unusable.is_empty() {
                return Err(ExecError::changed(format!(
                    "{dir} holds items that can't be synced"
                )));
            }
            for child in listing.children {
                let same = known.get(&child.path).is_some_and(|k| {
                    k.kind == child.kind
                        && (child.kind == Kind::Dir
                            || k.remote
                                .as_ref()
                                .is_some_and(|r| r.etag == child.etag && r.size == child.size))
                });
                if !same {
                    return Err(ExecError::changed(format!(
                        "{} changed on the server; not deleting {path}",
                        child.path
                    )));
                }
                if child.kind == Kind::Dir {
                    dirs.push(child.path);
                }
            }
        }
        Ok(())
    }
}

fn lane(op: &Op) -> Lane {
    match op {
        Op::Record { .. } | Op::JournalMove { .. } | Op::Forget { .. } => Lane::Journal,
        Op::Upload { .. } | Op::Download { .. } => Lane::Transfer,
        _ => Lane::Meta,
    }
}

fn skip_dependents(failed: usize, dependents: &[Vec<usize>], status: &mut [OpStatus]) {
    let mut stack = vec![failed];
    while let Some(i) = stack.pop() {
        for &d in &dependents[i] {
            if status[d] == OpStatus::NotRun {
                status[d] = OpStatus::Skipped { cause: failed };
                stack.push(d);
            }
        }
    }
}

/// Run blocking file work off the async threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ExecError> + Send + 'static,
) -> Result<T, ExecError> {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| {
        Err(ExecError::new(
            FailClass::Fatal,
            format!("file worker failed: {e}"),
        ))
    })
}

fn journal_error(e: journal::Error) -> ExecError {
    ExecError::new(FailClass::Fatal, format!("reading the journal: {e}"))
}

/// Map a server error. Statuses in `changed` mean "not what the plan saw".
/// The smallest upload the server had no room for, and the smallest
/// download the disk had no room for, in this run.
#[derive(Debug, Default)]
struct Full {
    server: Option<u64>,
    disk: Option<u64>,
}

impl Full {
    /// Note a failure of `op`. True if the server just got fuller.
    fn note(&mut self, op: &Op, class: FailClass) -> bool {
        let (slot, size) = match (op, class) {
            (Op::Upload { local, .. }, FailClass::QuotaFull) => (&mut self.server, local.size),
            (Op::Download { remote, .. }, FailClass::DiskFull) => (&mut self.disk, remote.size),
            _ => return false,
        };
        if slot.is_some_and(|s| s <= size) {
            return false;
        }
        *slot = Some(size);
        class == FailClass::QuotaFull
    }

    /// The failure for `op` if it can't fit either, without trying it.
    fn no_room(&self, op: &Op) -> Option<ExecError> {
        match op {
            Op::Upload { local, .. } if self.server.is_some_and(|s| local.size >= s) => {
                Some(ExecError::new(
                    FailClass::QuotaFull,
                    "not uploaded: your storage on the server is full",
                ))
            }
            Op::Download { remote, .. } if self.disk.is_some_and(|s| remote.size >= s) => Some(
                ExecError::new(FailClass::DiskFull, "not downloaded: the disk is full"),
            ),
            _ => None,
        }
    }
}

fn remote_error(what: &str, e: &nc_api::Error, changed: &[u16]) -> ExecError {
    if e.is_maintenance() {
        // Nothing will work until it's over: stop, and try again later.
        return ExecError::new(
            FailClass::Fatal,
            format!("{what}: the server is in maintenance mode"),
        );
    }
    let class = match e.status() {
        _ if e.is_disk_full() => FailClass::DiskFull,
        // Local file trouble during a transfer (a folder removed since the
        // scan, a file cut short): the next run sees what changed.
        _ if matches!(e, nc_api::Error::Io(io) if changed_on_disk(io)) => FailClass::Changed,
        _ if e.is_quota_exceeded() => FailClass::QuotaFull,
        Some(s) if changed.contains(&s) || s == 412 => FailClass::Changed,
        _ => match e.class() {
            nc_api::ErrorClass::Transient => FailClass::Transient,
            nc_api::ErrorClass::Auth => FailClass::Auth,
            nc_api::ErrorClass::Item => FailClass::Item,
            nc_api::ErrorClass::Fatal => FailClass::Fatal,
        },
    };
    let mut err = ExecError::new(class, format!("{what}: {e}"));
    err.too_large = e.is_too_large();
    if e.is_locked() { err.locked() } else { err }
}

/// Split files of these sizes into runs of at most `limit` bytes each (a
/// file larger than that alone). One run without a limit.
fn split_by_size(sizes: &[u64], limit: Option<u64>) -> Vec<std::ops::Range<usize>> {
    let Some(limit) = limit else {
        return std::iter::once(0..sizes.len()).collect();
    };
    let mut out = Vec::new();
    let (mut start, mut bytes) = (0, 0u64);
    for (i, &size) in sizes.iter().enumerate() {
        if i > start && bytes.saturating_add(size) > limit {
            out.push(start..i);
            (start, bytes) = (i, 0);
        }
        bytes = bytes.saturating_add(size);
    }
    if start < sizes.len() {
        out.push(start..sizes.len());
    }
    out
}

/// Where `path` is on disk: below the on-disk name of its nearest
/// ancestor (or itself) in `names`, the names that aren't NFC on disk;
/// else at its NFC path. A new item in a folder whose name isn't NFC on
/// disk goes into that folder.
pub(crate) fn local_path(
    root: &Path,
    names: &HashMap<SyncPath, PathBuf>,
    path: &SyncPath,
) -> PathBuf {
    let mut cur = Some(path.clone());
    while let Some(p) = cur.filter(|p| !p.is_root() && !names.is_empty()) {
        if let Some(rel) = names.get(&p) {
            let mut out = root.join(rel);
            for seg in path.local_segments().skip(p.depth()) {
                out.push(&*seg);
            }
            return out;
        }
        cur = p.parent();
    }
    path.to_local(root)
}

/// The modification time to upload a file with, from its local time:
/// whole seconds, and no earlier than the server takes
/// ([`nc_api::dav::MIN_MTIME`]), so what's recorded is what it stores.
fn upload_mtime(mtime_ns: i64) -> i64 {
    nc_api::dav::server_mtime(mtime_ns.div_euclid(1_000_000_000))
}

/// Chunks of `chunk_size` sent at a time within `memory`, at most `most`.
fn chunks_at_once(chunk_size: u64, memory: u64, most: usize) -> usize {
    usize::try_from(memory / chunk_size.max(1))
        .unwrap_or(usize::MAX)
        .clamp(1, most.max(1))
}

/// The server item an op writes to, for looking up a lock on it.
fn server_path(op: &Op) -> Option<&SyncPath> {
    match op {
        Op::Upload { path, .. } | Op::MkdirRemote { path } | Op::DeleteRemote { path, .. } => {
            Some(path)
        }
        Op::MoveRemote { from, .. } => Some(from),
        _ => None,
    }
}

fn io_error(what: &str, path: &Path, e: &io::Error) -> ExecError {
    let class = if changed_on_disk(e) {
        FailClass::Changed
    } else if nc_api::error::is_disk_full(e) {
        FailClass::DiskFull
    } else {
        FailClass::Item
    };
    ExecError::new(class, format!("{what} {}: {e}", path.display()))
}

/// The plan's view of the disk is out of date: something is gone, or there
/// already, or a file got shorter while it was read.
fn changed_on_disk(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::AlreadyExists
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::UnexpectedEof
    )
}

fn local_state(path: &Path) -> Result<LocalState, ExecError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| io_error("reading", path, &e))?;
    let id = platform::file_identity(path, &meta).map_err(|e| io_error("reading", path, &e))?;
    Ok(LocalState {
        device: id.device,
        inode: id.inode,
        mtime_ns: crate::local::mtime_ns(&meta),
        size: if meta.is_dir() { 0 } else { meta.len() },
    })
}

/// Read a whole file that must still have the scanned size and mtime, and
/// keep them while it's read.
fn read_stable(
    path: &Path,
    (size, mtime_ns): (u64, i64),
) -> Result<(Bytes, LocalState), ExecError> {
    let changed = || ExecError::changed(format!("{} changed since the scan", path.display()));
    let before = local_state(path)?;
    if before.size != size || before.mtime_ns != mtime_ns {
        return Err(changed());
    }
    let mut f = std::fs::File::open(path).map_err(|e| io_error("opening", path, &e))?;
    let mut data = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    f.read_to_end(&mut data)
        .map_err(|e| io_error("reading", path, &e))?;
    let after = local_state(path)?;
    if after != before || data.len() as u64 != size {
        return Err(changed());
    }
    Ok((Bytes::from(data), before))
}

fn read_range(path: &Path, range: std::ops::Range<u64>) -> Result<Bytes, ExecError> {
    let mut f = std::fs::File::open(path).map_err(|e| io_error("opening", path, &e))?;
    f.seek(io::SeekFrom::Start(range.start))
        .map_err(|e| io_error("reading", path, &e))?;
    let mut buf = vec![0u8; usize::try_from(range.end - range.start).unwrap_or(0)];
    f.read_exact(&mut buf)
        .map_err(|e| io_error("reading", path, &e))?;
    Ok(Bytes::from(buf))
}

fn sha1_hex(data: &[u8]) -> String {
    format!("SHA1:{}", hex::encode(Sha1::digest(data)))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// A download's temporary file: removed when this is dropped, unless kept.
struct TempFile(Option<PathBuf>);

impl TempFile {
    /// It was renamed into place, or recorded for [`recover`].
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Whether `name` is one of the executor's temporary download files.
pub(crate) fn is_temp_name(name: &str) -> bool {
    name.strip_prefix(".~bsync-")
        .and_then(|r| r.strip_suffix(".part"))
        .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Put a finished download in place, if the target is still as planned.
/// A file it replaces keeps its permissions (Unix).
fn place(temp: &Path, target: &Path, replace: Option<LocalGuard>) -> Result<(), ExecError> {
    match replace {
        None => {
            platform::rename_noreplace(temp, target).map_err(|e| io_error("saving", target, &e))?
        }
        Some(g) => {
            let now = local_state(target)?;
            if !target.is_file() || now.size != g.size || now.mtime_ns != g.mtime_ns {
                return Err(ExecError::changed(format!(
                    "{} changed since the scan",
                    target.display()
                )));
            }
            #[cfg(unix)]
            {
                let perms = std::fs::symlink_metadata(target)
                    .map_err(|e| io_error("reading", target, &e))?
                    .permissions();
                std::fs::set_permissions(temp, perms)
                    .map_err(|e| io_error("setting the permissions of", temp, &e))?;
            }
            std::fs::rename(temp, target).map_err(|e| io_error("saving", target, &e))?;
        }
    }
    sync_dir(target);
    Ok(())
}

/// Make a rename durable (Unix; Windows has no directory handles for this).
fn sync_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn delete_local(
    path: &Path,
    kind: Kind,
    guard: Option<LocalGuard>,
    trash: &Trash,
) -> Result<(), ExecError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        // Already gone.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error("reading", path, &e)),
    };
    let is_kind = match kind {
        Kind::File => meta.is_file(),
        Kind::Dir => meta.is_dir(),
    };
    if !is_kind {
        return Err(ExecError::changed(format!(
            "{} changed type",
            path.display()
        )));
    }
    if let Some(g) = guard
        && (meta.len() != g.size || crate::local::mtime_ns(&meta) != g.mtime_ns)
    {
        return Err(ExecError::changed(format!(
            "{} changed since the scan",
            path.display()
        )));
    }
    match trash {
        Trash::System => {
            if let Err(e) = platform::move_to_trash(path) {
                delete_without_trash(path, meta.is_dir(), &e.to_string())?;
            }
        }
        Trash::Folder(dir) => {
            std::fs::create_dir_all(dir).map_err(|e| io_error("creating", dir, &e))?;
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let to = dir.join(format!("{:016x}-{name}", fastrand::u64(..)));
            std::fs::rename(path, &to).map_err(|e| io_error("moving to the trash", path, &e))?;
        }
    }
    Ok(())
}

/// What to do when the trash refuses `path` (no trash on that volume, or
/// the item is in use). A file the guard found unchanged is deleted: the
/// server keeps it in its trash bin. A folder is deleted only if it's
/// empty. Whatever is inside may have arrived after the scan and never
/// reached the server, so it's left in place with an error instead.
fn delete_without_trash(path: &Path, is_dir: bool, why: &str) -> Result<(), ExecError> {
    if !is_dir {
        tracing::warn!("{why}; deleting it instead (the server keeps it in its trash bin)");
        return std::fs::remove_file(path).map_err(|e| io_error("deleting", path, &e));
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(ExecError::new(
            FailClass::Item,
            format!(
                "{} was deleted on the server, but it couldn't be moved to the trash \
                 ({why}) and it isn't empty, so it was left in place",
                path.display()
            ),
        )),
    }
}

/// Recover from a crash between placing a download and recording it: record
/// it if it was placed, otherwise remove the temporary file.
pub fn recover(journal: &Journal, root: &Path) -> Result<usize, journal::Error> {
    let pending = journal.pending_downloads()?;
    let mut ops = Vec::new();
    for p in &pending {
        let target = crate::local::find_on_disk(root, &p.item.path);
        let placed = local_state(&target)
            .ok()
            .zip(p.item.local.as_ref())
            .is_some_and(|(now, want)| now.device == want.device && now.inode == want.inode);
        if placed {
            tracing::info!(path = %p.item.path, "recording a download from an interrupted run");
            ops.push(journal::Op::Put(p.item.clone()));
        } else {
            let _ = std::fs::remove_file(crate::local::find_on_disk(root, &p.temp));
        }
        ops.push(journal::Op::RemovePendingDownload(p.item.path.clone()));
    }
    if !ops.is_empty() {
        journal.write_blocking(ops)?;
    }
    Ok(pending.len())
}

/// SHA-1 of a server file (`SHA1:<hex>`) and its length, by downloading
/// it: for files the server stores no checksum for.
pub async fn remote_checksum<R: Remote>(
    remote: &R,
    path: &SyncPath,
) -> crate::remote::Result<(String, u64)> {
    let mut sink = tokio::io::sink();
    let mut w = HashingWriter::new(&mut sink);
    remote.get(path, &mut w, &|_| {}).await?;
    Ok(w.finish())
}

/// Hashes what goes through it.
struct HashingWriter<'w, W> {
    inner: &'w mut W,
    hasher: Sha1,
    len: u64,
}

impl<'w, W> HashingWriter<'w, W> {
    fn new(inner: &'w mut W) -> Self {
        Self {
            inner,
            hasher: Sha1::new(),
            len: 0,
        }
    }

    fn finish(self) -> (String, u64) {
        (
            format!("SHA1:{}", hex::encode(self.hasher.finalize())),
            self.len,
        )
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for HashingWriter<'_, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let r = Pin::new(&mut *this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = r {
            this.hasher.update(&buf[..n]);
            this.len += n as u64;
        }
        r
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

/// `run` must stay `Send`, so a sync can run on any runtime thread.
#[allow(dead_code)]
fn run_is_send(e: &Executor<'_, crate::remote::DavRemote>, p: &Plan) {
    fn send<T: Send>(_: T) {}
    let held = BTreeSet::new();
    let c = CancellationToken::new();
    send(e.run(p, &held, &c));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_grow_with_the_upload_rate() {
        let mib = 1 << 20;
        let (min, max) = (10 * mib, 64 * mib);
        assert_eq!(adaptive_chunk_size(None, min, max), min);
        // 0.5 MiB/s: 5 MiB in 10 s, so the smallest.
        assert_eq!(adaptive_chunk_size(Some(0.5 * mib as f64), min, max), min);
        // 3.3 MiB/s: 33 MiB, rounded down to whole MiB.
        assert_eq!(
            adaptive_chunk_size(Some(3.3 * mib as f64), min, max),
            33 * mib
        );
        assert_eq!(adaptive_chunk_size(Some(1e12), min, max), max);
        assert_eq!(adaptive_chunk_size(Some(f64::INFINITY), min, max), max);

        let rate = ChunkRate::default();
        rate.note(10 * mib, Duration::from_secs(1));
        assert_eq!(rate.get(), Some(10.0 * mib as f64));
        rate.note(10 * mib, Duration::from_secs(2));
        assert_eq!(rate.get(), Some(8.5 * mib as f64));
        // A chunk that took no measurable time doesn't divide by zero.
        rate.note(mib, Duration::ZERO);
        assert!(rate.get().unwrap().is_finite());

        // Larger chunks, fewer at a time, within the memory budget.
        assert_eq!(chunks_at_once(10 * mib, 64 * mib, 3), 3);
        assert_eq!(chunks_at_once(32 * mib, 64 * mib, 3), 2);
        assert_eq!(chunks_at_once(64 * mib, 64 * mib, 3), 1);
        assert_eq!(chunks_at_once(100 * mib, 64 * mib, 3), 1);
    }

    #[test]
    fn new_items_go_into_folders_as_named_on_disk() {
        let root = Path::new("/r");
        let p = |s: &str| SyncPath::new(s).unwrap();
        // "Café" stored decomposed (NFD) on disk.
        let nfd = "Cafe\u{301}";
        let names: HashMap<SyncPath, PathBuf> = [
            (p("Café"), PathBuf::from(nfd)),
            (p("Café/old.txt"), Path::new(nfd).join("old.txt")),
        ]
        .into();
        assert_eq!(
            local_path(root, &names, &p("Café/old.txt")),
            root.join(nfd).join("old.txt")
        );
        // New below it: in the folder as it is on disk.
        assert_eq!(
            local_path(root, &names, &p("Café/new.txt")),
            root.join(nfd).join("new.txt")
        );
        assert_eq!(
            local_path(root, &names, &p("Café/sub/deep.txt")),
            root.join(nfd).join("sub").join("deep.txt")
        );
        assert_eq!(local_path(root, &names, &p("Café")), root.join(nfd));
        // Elsewhere: the NFC path.
        assert_eq!(
            local_path(root, &names, &p("other/x")),
            root.join("other").join("x")
        );
        assert_eq!(
            local_path(root, &HashMap::new(), &p("Café/new.txt")),
            p("Café/new.txt").to_local(root)
        );
    }

    #[test]
    fn requests_too_large_are_split_and_shrunk() {
        assert_eq!(split_by_size(&[5, 5, 5], None), vec![0..3]);
        assert_eq!(split_by_size(&[5, 5, 5, 5], Some(10)), vec![0..2, 2..4]);
        // A file over the limit goes alone.
        assert_eq!(split_by_size(&[3, 20, 3], Some(10)), vec![0..1, 1..2, 2..3]);
        assert_eq!(
            split_by_size(&[], Some(10)),
            Vec::<std::ops::Range<usize>>::new()
        );

        let rate = ChunkRate::default();
        assert_eq!(rate.limit(), None);
        rate.too_large(64);
        assert_eq!(rate.limit(), Some(32));
        // A larger refused size doesn't raise it.
        rate.too_large(100);
        assert_eq!(rate.limit(), Some(32));
        rate.too_large(1);
        assert_eq!(rate.limit(), Some(1));
    }

    #[test]
    fn temp_names_and_local_races() {
        assert!(is_temp_name(".~bsync-0123456789abcdef.part"));
        assert!(!is_temp_name(".~bsync-staging.part"));
        assert!(!is_temp_name(".~bsync-0123456789abcdef.part.txt"));
        assert!(!is_temp_name("report.part"));

        // A file cut short while read, a folder gone: changed, not broken.
        let p = Path::new("/x");
        for kind in [io::ErrorKind::UnexpectedEof, io::ErrorKind::NotFound] {
            assert_eq!(
                io_error("reading", p, &kind.into()).class,
                FailClass::Changed
            );
            let e = nc_api::Error::Io(kind.into());
            assert_eq!(
                remote_error("downloading", &e, &[]).class,
                FailClass::Changed
            );
        }
        let e = nc_api::Error::Io(io::ErrorKind::PermissionDenied.into());
        assert_eq!(remote_error("downloading", &e, &[]).class, FailClass::Item);
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (target, temp) = (dir.path().join("f"), dir.path().join("t"));
        std::fs::write(&target, b"old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&temp, b"new").unwrap();
        let now = local_state(&target).unwrap();
        let guard = LocalGuard {
            size: now.size,
            mtime_ns: now.mtime_ns,
        };
        place(&temp, &target, Some(guard)).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn without_a_trash_only_files_and_empty_folders_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, b"x").unwrap();
        delete_without_trash(&file, false, "no trash").unwrap();
        assert!(!file.exists());

        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        delete_without_trash(&empty, true, "no trash").unwrap();
        assert!(!empty.exists());

        let full = dir.path().join("full");
        std::fs::create_dir(&full).unwrap();
        std::fs::write(full.join("new.txt"), b"not on the server").unwrap();
        let err = delete_without_trash(&full, true, "no trash").unwrap_err();
        assert_eq!(err.class, FailClass::Item);
        assert!(full.join("new.txt").exists());
    }
}
