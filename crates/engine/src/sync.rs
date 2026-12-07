//! One sync run of a folder: recover, scan and discover, reconcile, execute,
//! record errors.
//!
//! [`sync_once`] is what `bsync sync` runs, and what the continuous sync of
//! Phase 5 will run for each batch of changes.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use journal::{Journal, PathError};
use sync_path::SyncPath;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::discovery::{self, DiscoveryError};
use crate::exec::{self, Event, ExecOptions, Executor, FailClass, OpStatus, Outcome};
use crate::hash::Hasher;
use crate::ignore::IgnoreRules;
use crate::local::{self, ScanError, ScanOptions};
use crate::reconcile::{self, ConflictKind, Input, Kind, LocalItem, Op, Options, Plan, RemoteItem};
use crate::remote::Remote;

/// A folder to sync.
#[derive(Debug)]
pub struct Folder<'a> {
    /// The local folder.
    pub root: PathBuf,
    /// Its journal.
    pub journal: &'a Journal,
    /// Ignore rules.
    pub ignore: &'a IgnoreRules,
    /// Selective sync: remote paths left out.
    pub excluded: Vec<SyncPath>,
}

/// How to run.
#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    /// Executor settings.
    pub exec: ExecOptions,
    /// Run even if a safety guard trips (the user confirmed).
    pub confirmed: bool,
    /// Plan only; change nothing.
    pub dry_run: bool,
    /// Retry paths that are waiting for their backoff to pass.
    pub retry_now: bool,
}

/// What a run did.
#[derive(Debug, Clone)]
pub struct Report {
    /// The plan.
    pub plan: Plan,
    /// What happened to its ops; `None` when nothing ran (dry run, or a
    /// guard tripped).
    pub outcome: Option<Outcome>,
    /// Downloads from an interrupted run that were recorded or cleaned up.
    pub recovered: usize,
    /// Local items scanned.
    pub scanned: usize,
    /// Server directories listed.
    pub listed: usize,
    /// Local files hashed.
    pub hashed: usize,
    /// Server files downloaded to compare them with a local file.
    pub compared: usize,
    /// Ops not started because their path waits for a retry.
    pub waiting: usize,
    /// How long the run took.
    pub elapsed: Duration,
}

impl Report {
    /// The plan needs the user's go-ahead and nothing ran.
    pub fn stopped_by_guard(&self) -> bool {
        self.plan.guard.is_some() && self.outcome.is_none()
    }

    /// Everything was done: nothing failed, waited or was left out.
    pub fn clean(&self) -> bool {
        self.plan.conflicts.is_empty()
            && self.plan.problems.is_empty()
            && self.plan.held.is_empty()
            && self.outcome.as_ref().is_some_and(Outcome::all_done)
    }
}

/// A run that couldn't get started, or was stopped.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// The local folder couldn't be scanned.
    #[error("scanning the local folder")]
    Scan(#[from] ScanError),
    /// The server folder couldn't be listed.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    /// The journal failed.
    #[error("the journal")]
    Journal(#[from] journal::Error),
    /// Something else on the local side.
    #[error("{0}")]
    Local(String),
}

/// Sync `folder` with `remote` once.
pub async fn sync_once<R: Remote>(
    folder: &Folder<'_>,
    remote: &R,
    opts: &SyncOptions,
    cancel: &CancellationToken,
    events: Option<UnboundedSender<Event>>,
) -> Result<Report, SyncError> {
    let began = Instant::now();
    let journal = folder.journal;
    // Normally nothing to do, and quick when there is.
    let recovered = exec::recover(journal, &folder.root)?;

    // Scan and list at the same time.
    let scan = {
        let root = folder.root.clone();
        let rules = folder.ignore.clone();
        tokio::task::spawn_blocking(move || {
            let snap = local::scan(&root, &SyncPath::root(), &rules, &ScanOptions::default());
            let case_sensitive = platform::is_case_sensitive(&root);
            (snap, case_sensitive)
        })
    };
    let scope = SyncPath::root();
    let (scanned, remote_snap) = tokio::join!(
        scan,
        discovery::discover(remote, journal, &scope, &folder.excluded)
    );
    let (snap, case_sensitive) =
        scanned.map_err(|e| SyncError::Local(format!("scanner failed: {e}")))?;
    let snap = snap?;
    let mut remote_snap = remote_snap?;
    let case_insensitive = !case_sensitive
        .map_err(|e| SyncError::Local(format!("probing {}: {e}", folder.root.display())))?;

    let base = journal.all()?;
    let mut local_items: Vec<LocalItem> = snap.entries.iter().map(LocalItem::from).collect();
    let local_names: HashMap<SyncPath, PathBuf> = snap
        .entries
        .iter()
        .filter_map(|e| e.local_rel.clone().map(|r| (e.path.clone(), r)))
        .collect();
    let local_unknown: Vec<SyncPath> = snap.problems.iter().map(|p| p.path().clone()).collect();
    let mut ropts = Options::new(folder.ignore);
    ropts.excluded = &folder.excluded;
    ropts.case_insensitive = case_insensitive;
    ropts.windows_names = cfg!(windows);
    let journal_total = base.len();

    // First pass: which files are worth hashing.
    let candidates = {
        let input = Input {
            scope: &scope,
            base: &base,
            local: &local_items,
            local_unknown: &local_unknown,
            remote: &remote_snap.items,
            remote_unknown: &remote_snap.unknown,
            remote_scope_permissions: &remote_snap.scope.permissions,
            journal_total,
        };
        reconcile::hash_candidates(&input, &ropts)
    };
    let hashed = hash_files(&folder.root, &snap, &candidates, &mut local_items).await;

    let plan_with = |remote: &[RemoteItem]| {
        let input = Input {
            scope: &scope,
            base: &base,
            local: &local_items,
            local_unknown: &local_unknown,
            remote,
            remote_unknown: &remote_snap.unknown,
            remote_scope_permissions: &remote_snap.scope.permissions,
            journal_total,
        };
        reconcile::reconcile(&input, &ropts)
    };
    let mut plan = plan_with(&remote_snap.items);

    // Third pass: a file created on both sides with the same size, whose
    // server copy has no checksum (bulk and browser uploads store none, and
    // an upload whose answer was lost looks like this): download it and
    // compare, so identical files don't become conflicts.
    let compare = twins_to_compare(&plan);
    let mut compared = 0;
    if !compare.is_empty() {
        let sums = remote_checksums(remote, &compare, cancel).await;
        compared = sums.len();
        if !sums.is_empty() {
            for item in &mut remote_snap.items {
                if let Some((sum, len)) = sums.get(&item.path)
                    && *len == item.size
                {
                    item.checksum = Some(sum.clone());
                }
            }
            plan = plan_with(&remote_snap.items);
        }
    }
    let mut report = Report {
        plan,
        outcome: None,
        recovered,
        scanned: snap.entries.len(),
        listed: remote_snap.listed,
        hashed,
        compared,
        waiting: 0,
        elapsed: Duration::ZERO,
    };
    if opts.dry_run || (report.plan.guard.is_some() && !opts.confirmed) {
        report.elapsed = began.elapsed();
        return Ok(report);
    }

    // Paths waiting for a retry.
    let now = unix_now();
    let errors = journal.errors()?;
    let waiting_paths: BTreeSet<&SyncPath> = errors
        .iter()
        .filter(|e| !opts.retry_now && e.retry_at > now)
        .map(|e| &e.path)
        .collect();
    let held: BTreeSet<usize> = report
        .plan
        .ops
        .iter()
        .enumerate()
        .filter(|(_, o)| waiting_paths.contains(op_path(&o.op)))
        .map(|(i, _)| i)
        .collect();
    report.waiting = held.len();

    let mut executor = Executor::new(remote, journal, &folder.root, opts.exec.clone())
        .with_local_names(local_names);
    if let Some(tx) = events {
        executor = executor.with_events(tx);
    }
    let outcome = executor.run(&report.plan, &held, cancel).await;
    record_errors(journal, &report.plan, &outcome, &errors, now)?;
    report.outcome = Some(outcome);
    report.elapsed = began.elapsed();
    Ok(report)
}

/// Hash the candidates and fill in their checksums. Files that changed while
/// hashed stay without one (they count as changed).
async fn hash_files(
    root: &Path,
    snap: &local::Snapshot,
    candidates: &[SyncPath],
    items: &mut [LocalItem],
) -> usize {
    if candidates.is_empty() {
        return 0;
    }
    let Ok(hasher) = Hasher::new(4) else { return 0 };
    let jobs = candidates.iter().filter_map(|p| {
        let entry = snap.get(p)?;
        let fut = hasher.hash(entry.local_path(root));
        Some(async move { (p.clone(), entry.size, entry.mtime_ns, fut.await) })
    });
    let results = futures::future::join_all(jobs).await;
    let mut sums: HashMap<SyncPath, String> = HashMap::new();
    for (p, size, mtime_ns, r) in results {
        match r {
            Ok(h) if h.size == size && h.mtime_ns == mtime_ns => {
                sums.insert(p, h.checksum);
            }
            Ok(_) => {}
            Err(e) => tracing::debug!(path = %p, "not hashed: {e}"),
        }
    }
    let n = sums.len();
    for item in items.iter_mut() {
        if let Some(sum) = sums.remove(&item.path) {
            item.checksum = Some(sum);
        }
    }
    n
}

/// Server paths of files created on both sides with the same size where
/// the server has no checksum to compare with.
fn twins_to_compare(plan: &Plan) -> Vec<SyncPath> {
    plan.conflicts
        .iter()
        .filter(|c| {
            matches!(
                c.kind,
                ConflictKind::BothCreated | ConflictKind::BothModified
            )
        })
        .filter_map(|c| {
            let (l, r) = (c.local.as_ref()?, c.remote.as_ref()?);
            let worth = l.kind == Kind::File
                && r.kind == Kind::File
                && l.size == r.size
                && l.checksum.is_some()
                && r.checksum.is_none();
            worth.then(|| r.path.clone())
        })
        .collect()
}

/// Download and hash server files, a few at a time. Failures are left out
/// (the conflict stays, and the next run tries again).
async fn remote_checksums<R: Remote>(
    remote: &R,
    paths: &[SyncPath],
    cancel: &CancellationToken,
) -> HashMap<SyncPath, (String, u64)> {
    use futures::StreamExt;
    futures::stream::iter(paths)
        .map(|p| async move {
            match exec::remote_checksum(remote, p).await {
                Ok(sum) => Some((p.clone(), sum)),
                Err(e) => {
                    tracing::debug!(path = %p, "not compared: {e}");
                    None
                }
            }
        })
        .buffer_unordered(4)
        .take_until(cancel.cancelled())
        .filter_map(std::future::ready)
        .collect()
        .await
}

/// The path an op is about, for errors and backoff.
pub fn op_path(op: &Op) -> &SyncPath {
    match op {
        Op::MkdirLocal { path, .. }
        | Op::MkdirRemote { path }
        | Op::Upload { path, .. }
        | Op::Download { path, .. }
        | Op::DeleteLocal { path, .. }
        | Op::DeleteRemote { path, .. }
        | Op::Forget { path } => path,
        Op::MoveLocal { from, .. } | Op::MoveRemote { from, .. } | Op::JournalMove { from, .. } => {
            from
        }
        Op::Record { item } => &item.path,
    }
}

/// Seconds to wait before retrying a path that failed `attempts` runs in a
/// row: 1 minute, doubling, at most 6 hours.
pub fn backoff(attempts: u32) -> i64 {
    (60i64 << attempts.saturating_sub(1).min(9)).min(6 * 3600)
}

/// Update the `errors` table: failed paths get (another) backoff, paths that
/// went through or that the plan no longer touches are cleared.
fn record_errors(
    journal: &Journal,
    plan: &Plan,
    outcome: &Outcome,
    old: &[PathError],
    now: i64,
) -> Result<(), journal::Error> {
    let old: HashMap<&SyncPath, &PathError> = old.iter().map(|e| (&e.path, e)).collect();
    let mut keep: BTreeSet<&SyncPath> = BTreeSet::new();
    let mut ops = Vec::new();
    for (planned, status) in plan.ops.iter().zip(&outcome.status) {
        let path = op_path(&planned.op);
        match status {
            OpStatus::Failed(e) if matches!(e.class, FailClass::Transient | FailClass::Item) => {
                let attempts = old.get(path).map_or(0, |o| o.attempts) + 1;
                keep.insert(path);
                ops.push(journal::Op::PutError(PathError {
                    path: path.clone(),
                    class: e.class.as_str().into(),
                    message: e.message.clone(),
                    attempts,
                    last_at: now,
                    retry_at: now + backoff(attempts),
                }));
            }
            OpStatus::Done | OpStatus::Failed(_) => {}
            // Not tried this time: whatever was recorded still stands.
            OpStatus::NotRun | OpStatus::Skipped { .. } | OpStatus::Held => {
                keep.insert(path);
            }
        }
    }
    for path in old.keys() {
        if !keep.contains(path) {
            ops.push(journal::Op::RemoveError((*path).clone()));
        }
    }
    if !ops.is_empty() {
        journal.write_blocking(ops)?;
    }
    Ok(())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_six_hours() {
        assert_eq!(backoff(1), 60);
        assert_eq!(backoff(2), 120);
        assert_eq!(backoff(5), 960);
        assert_eq!(backoff(50), 6 * 3600);
    }
}
