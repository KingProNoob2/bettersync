//! One sync run of a folder: recover, scan and discover, reconcile, execute,
//! record errors.
//!
//! [`sync_once`] is what `bsync sync` runs, and what the continuous sync of
//! Phase 5 will run for each batch of changes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use journal::{Item, Journal, PathError, Selection, SelectiveEntry};
use sync_path::SyncPath;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::discovery::RemoteSnapshot;
use crate::discovery::{self, DiscoveryError};
use crate::exec::{self, Event, ExecOptions, Executor, FailClass, OpStatus, Outcome};
use crate::hash::Hasher;
use crate::ignore::IgnoreRules;
use crate::local::{self, LocalEntry, Problem, ScanError, ScanOptions};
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
}

/// New server folders larger than this wait for the user (500 MB).
pub const DEFAULT_NEW_FOLDER_LIMIT: u64 = 500_000_000;

/// How to run.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// Executor settings.
    pub exec: ExecOptions,
    /// Run even if a safety guard trips (the user confirmed).
    pub confirmed: bool,
    /// Plan only; change nothing.
    pub dry_run: bool,
    /// Retry paths that are waiting for their backoff to pass.
    pub retry_now: bool,
    /// Which local folders to scan.
    pub local_scope: LocalScope,
    /// Upload a file only once it hasn't been modified for this long (it may
    /// still be being written). Zero uploads at once.
    pub min_age: Duration,
    /// Whether the local file system is case-sensitive, if known already
    /// (from an earlier run's [`Report::case_sensitive`]). `None` probes.
    pub case_sensitive: Option<bool>,
    /// A folder that is new on the server, larger than this, and not on
    /// this computer isn't downloaded: it is left out as undecided until the
    /// user lets it in ([`crate::selective::include`]). `None`: no limit.
    pub new_folder_limit: Option<u64>,
    /// Adopting a folder that already has the files (synced by another
    /// client, or copied): a file on both sides with the same size and
    /// modification time is the same file when no checksum says otherwise.
    pub adopt: bool,
    /// Download the server version of conflicted files into this folder,
    /// so the user can compare (see [`crate::conflicts`]). `None`: don't.
    pub conflict_stage: Option<PathBuf>,
    /// When the mass-delete guard stops a run.
    pub mass_delete: crate::reconcile::MassDelete,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            exec: ExecOptions::default(),
            confirmed: false,
            dry_run: false,
            retry_now: false,
            local_scope: LocalScope::default(),
            min_age: Duration::ZERO,
            case_sensitive: None,
            new_folder_limit: Some(DEFAULT_NEW_FOLDER_LIMIT),
            adopt: false,
            conflict_stage: None,
            mass_delete: crate::reconcile::MassDelete::default(),
        }
    }
}

/// Which local folders a run scans.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LocalScope {
    /// The whole folder.
    #[default]
    Full,
    /// These folders (with everything inside), plus the folders whose
    /// contents changed on the server. Everything else is taken from the
    /// journal as it was when last synced. The executor's guards still check
    /// the real files before changing them, so a change nobody reported is
    /// never overwritten; it waits for the next full run.
    Dirs(BTreeSet<SyncPath>),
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
    /// Local folders scanned (1 for a full scan, which scans the root).
    pub scanned_dirs: usize,
    /// Whether the local file system is case-sensitive.
    pub case_sensitive: bool,
    /// Server directories listed.
    pub listed: usize,
    /// The server folder's ETag when it was listed.
    pub remote_etag: String,
    /// Local files hashed.
    pub hashed: usize,
    /// Server files downloaded to compare them with a local file.
    pub compared: usize,
    /// Ops not started because their path waits for a retry.
    pub waiting: usize,
    /// Files not uploaded because they were modified less than
    /// [`SyncOptions::min_age`] ago.
    pub unstable: Vec<SyncPath>,
    /// New server folders over [`SyncOptions::new_folder_limit`] found by
    /// this run, with their sizes. They are left out until the user decides
    /// (the journal lists them as undecided).
    pub new_large_folders: Vec<(SyncPath, u64)>,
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

    let scope = SyncPath::root();
    let base = journal.all()?;

    // Selective sync: excluded and undecided folders are left out.
    // Approvals are needed only until the folder has been synced once.
    let selective = journal.selective()?;
    let mut excluded: Vec<SyncPath> = Vec::new();
    let mut approved: Vec<SyncPath> = Vec::new();
    let mut done_approvals = Vec::new();
    for e in selective {
        match e.selection {
            Selection::Excluded | Selection::Undecided => excluded.push(e.path),
            Selection::Approved => {
                let synced = base.iter().any(|i| i.path == e.path && i.remote.is_some());
                if synced {
                    done_approvals.push(journal::Op::RemoveSelective(e.path));
                } else {
                    approved.push(e.path);
                }
            }
        }
    }
    if !done_approvals.is_empty() && !opts.dry_run {
        journal.write(done_approvals).await?;
    }

    // Full: scan and list at the same time. Targeted: list first (cheap,
    // thanks to ETags), then scan the dirty folders plus those whose
    // contents changed on the server.
    let (scan, mut remote_snap) = match &opts.local_scope {
        LocalScope::Full => {
            let (scan, remote) = tokio::join!(
                scan_local(folder, vec![SyncPath::root()], opts.case_sensitive),
                discovery::discover(remote, journal, &scope, &excluded)
            );
            (scan?, remote?)
        }
        LocalScope::Dirs(dirty) => {
            let remote = discovery::discover(remote, journal, &scope, &excluded).await?;
            let mut dirs = dirty.clone();
            dirs.extend(remote_changed_dirs(&base, &remote));
            let dirs = scan_roots(&folder.root, &base, dirs);
            (scan_local(folder, dirs, opts.case_sensitive).await?, remote)
        }
    };
    let case_insensitive = !scan.case_sensitive;
    let scanned = scan.dirs.clone();

    let mut local_items: Vec<LocalItem> = scan.entries.iter().map(LocalItem::from).collect();
    if !scan.dirs.iter().any(SyncPath::is_root) {
        // Outside the scanned folders, things are as they were last synced.
        for item in &base {
            let Some(state) = &item.local else { continue };
            if item.path.is_root() || scan.dirs.iter().any(|d| d.is_ancestor_of(&item.path)) {
                continue;
            }
            local_items.push(LocalItem {
                path: item.path.clone(),
                kind: item.kind,
                size: state.size,
                mtime_ns: state.mtime_ns,
                device: state.device,
                inode: state.inode,
                checksum: item.checksum.clone(),
            });
        }
        local_items.sort_by(|a, b| a.path.cmp(&b.path));
    }
    let local_names: HashMap<SyncPath, PathBuf> = scan
        .entries
        .iter()
        .filter_map(|e| e.local_rel.clone().map(|r| (e.path.clone(), r)))
        .collect();
    let local_unknown: Vec<SyncPath> = scan.problems.iter().map(|p| p.path().clone()).collect();

    // New large server folders wait for the user.
    let new_large_folders = match opts.new_folder_limit {
        Some(limit) => new_large_folders(
            &base,
            &local_items,
            &remote_snap.items,
            &excluded,
            &approved,
            limit,
        ),
        None => Vec::new(),
    };
    if !new_large_folders.is_empty() {
        for (path, size) in &new_large_folders {
            tracing::info!(folder = %path, size, "new large server folder: waiting for the user");
            excluded.push(path.clone());
        }
        if !opts.dry_run {
            let ops = new_large_folders
                .iter()
                .map(|(path, size)| {
                    journal::Op::PutSelective(SelectiveEntry {
                        path: path.clone(),
                        selection: Selection::Undecided,
                        size: Some(*size),
                    })
                })
                .collect();
            journal.write(ops).await?;
        }
    }

    let mut ropts = Options::new(folder.ignore);
    ropts.excluded = &excluded;
    ropts.case_insensitive = case_insensitive;
    ropts.trust_size_and_mtime = opts.adopt;
    ropts.mass_delete = opts.mass_delete;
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
    let hashed = hash_files(&folder.root, &scan.entries, &candidates, &mut local_items).await;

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
        scanned: scan.entries.len(),
        scanned_dirs: scan.dirs.len(),
        case_sensitive: scan.case_sensitive,
        listed: remote_snap.listed,
        remote_etag: remote_snap.scope.etag.clone(),
        hashed,
        compared,
        waiting: 0,
        unstable: Vec::new(),
        new_large_folders,
        elapsed: Duration::ZERO,
    };
    if opts.dry_run {
        report.elapsed = began.elapsed();
        return Ok(report);
    }
    let conflicts = crate::conflicts::record(journal, &report.plan, unix_now()).await?;
    if report.plan.guard.is_some() && !opts.confirmed {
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
    let mut held: BTreeSet<usize> = report
        .plan
        .ops
        .iter()
        .enumerate()
        .filter(|(_, o)| waiting_paths.contains(op_path(&o.op)))
        .map(|(i, _)| i)
        .collect();
    report.waiting = held.len();
    // Files written to just now may still be being written: wait.
    if !opts.min_age.is_zero() {
        let now_ns = unix_now_ns();
        let young = now_ns - i64::try_from(opts.min_age.as_nanos()).unwrap_or(i64::MAX);
        let future = now_ns + 5_000_000_000;
        for (i, o) in report.plan.ops.iter().enumerate() {
            if let Op::Upload { local, .. } = &o.op
                && local.mtime_ns > young
                && local.mtime_ns < future
                && held.insert(i)
            {
                report.unstable.push(op_path(&o.op).clone());
            }
        }
    }

    let mut executor = Executor::new(remote, journal, &folder.root, opts.exec.clone())
        .with_local_names(local_names);
    if let Some(tx) = events {
        let transfers = report
            .plan
            .ops
            .iter()
            .enumerate()
            .filter(|(i, _)| !held.contains(i))
            .filter_map(|(op, o)| match &o.op {
                Op::Upload { path, local, .. } => Some(crate::exec::PlannedTransfer {
                    op,
                    path: path.clone(),
                    upload: true,
                    size: local.size,
                }),
                Op::Download { path, remote, .. } => Some(crate::exec::PlannedTransfer {
                    op,
                    path: path.clone(),
                    upload: false,
                    size: remote.size,
                }),
                _ => None,
            })
            .collect();
        let _ = tx.send(Event::Planned(transfers));
        executor = executor.with_events(tx);
    }
    let outcome = executor.run(&report.plan, &held, cancel).await;
    record_errors(journal, &report.plan, &outcome, &errors, &scanned, now)?;
    if let Some(dir) = &opts.conflict_stage {
        crate::conflicts::stage(journal, remote, dir, conflicts, cancel).await;
    }
    report.outcome = Some(outcome);
    report.elapsed = began.elapsed();
    Ok(report)
}

/// What the local scan found.
struct LocalScan {
    /// The folders scanned (the root for a full scan).
    dirs: Vec<SyncPath>,
    /// Everything below them, sorted by path.
    entries: Vec<LocalEntry>,
    problems: Vec<Problem>,
    case_sensitive: bool,
}

/// Scan `dirs` (topmost folders, none inside another). If a folder can't be
/// scanned (it went away since), scan everything instead.
async fn scan_local(
    folder: &Folder<'_>,
    dirs: Vec<SyncPath>,
    case_sensitive: Option<bool>,
) -> Result<LocalScan, SyncError> {
    let root = folder.root.clone();
    let rules = folder.ignore.clone();
    let job = tokio::task::spawn_blocking(move || -> Result<LocalScan, SyncError> {
        let opts = ScanOptions::default();
        let mut scan = LocalScan {
            dirs: Vec::new(),
            entries: Vec::new(),
            problems: Vec::new(),
            case_sensitive: false,
        };
        for dir in &dirs {
            match local::scan(&root, dir, &rules, &opts) {
                Ok(snap) => {
                    scan.entries.extend(snap.entries);
                    scan.problems.extend(snap.problems);
                }
                Err(e) if dir.is_root() => return Err(e.into()),
                Err(e) => {
                    tracing::debug!(dir = %dir, "scanning everything instead: {e}");
                    let snap = local::scan(&root, &SyncPath::root(), &rules, &opts)?;
                    scan.entries = snap.entries;
                    scan.problems = snap.problems;
                    scan.dirs = vec![SyncPath::root()];
                    break;
                }
            }
            scan.dirs.push(dir.clone());
        }
        scan.entries.sort_by(|a, b| a.path.cmp(&b.path));
        scan.case_sensitive = match case_sensitive {
            Some(c) => c,
            None => platform::is_case_sensitive(&root)
                .map_err(|e| SyncError::Local(format!("probing {}: {e}", root.display())))?,
        };
        Ok(scan)
    });
    job.await
        .map_err(|e| SyncError::Local(format!("scanner failed: {e}")))?
}

/// Folders whose contents changed on the server since the last sync: the
/// parents of new, changed, moved and deleted items. (A folder whose ETag
/// changed only because something inside it did isn't one.)
fn remote_changed_dirs(base: &[Item], snap: &RemoteSnapshot) -> BTreeSet<SyncPath> {
    let known: HashMap<&SyncPath, (&Item, &journal::RemoteState)> = base
        .iter()
        .filter_map(|i| Some((&i.path, (i, i.remote.as_ref()?))))
        .collect();
    let parent = |p: &SyncPath| p.parent().unwrap_or_else(SyncPath::root);
    let mut out = BTreeSet::new();
    let mut seen: HashSet<&SyncPath> = HashSet::new();
    for r in &snap.items {
        seen.insert(&r.path);
        let same = known.get(&r.path).is_some_and(|(item, k)| {
            item.kind == r.kind
                && k.file_id == r.file_id
                && (r.kind == Kind::Dir || k.etag == r.etag)
        });
        if !same {
            out.insert(parent(&r.path));
        }
    }
    for path in known.keys() {
        let gone = !path.is_root()
            && !seen.contains(path)
            && !snap
                .unknown
                .iter()
                .any(|u| u == *path || u.is_ancestor_of(path));
        if gone {
            out.insert(parent(path));
        }
    }
    out
}

/// Server folders that are new (not synced before, not moved from a synced
/// place, not on this computer), larger than `limit` and not approved, with
/// their sizes. Only the topmost new folder of a new tree counts: its size
/// includes everything inside.
fn new_large_folders(
    base: &[Item],
    local: &[LocalItem],
    remote: &[RemoteItem],
    excluded: &[SyncPath],
    approved: &[SyncPath],
    limit: u64,
) -> Vec<(SyncPath, u64)> {
    let in_base: HashSet<&SyncPath> = base.iter().map(|i| &i.path).collect();
    let known_ids: HashSet<&str> = base
        .iter()
        .filter_map(|i| Some(i.remote.as_ref()?.file_id.as_str()))
        .collect();
    let in_local: HashSet<&SyncPath> = local.iter().map(|i| &i.path).collect();
    let new: HashSet<&SyncPath> = remote
        .iter()
        .filter(|r| {
            r.kind == Kind::Dir
                && !r.path.is_root()
                && !in_base.contains(&r.path)
                && !in_local.contains(&r.path)
                && !known_ids.contains(r.file_id.as_str())
        })
        .map(|r| &r.path)
        .collect();
    let under =
        |p: &SyncPath, list: &[SyncPath]| list.iter().any(|e| e == p || e.is_ancestor_of(p));
    remote
        .iter()
        .filter(|r| {
            new.contains(&r.path)
                && r.size > limit
                && !r.path.parent().is_some_and(|parent| new.contains(&parent))
                && !under(&r.path, excluded)
                && !under(&r.path, approved)
        })
        .map(|r| (r.path.clone(), r.size))
        .collect()
}

/// The folders to scan for `dirs`: each one, or its nearest ancestor that
/// was synced as a folder and still is one, keeping only the topmost.
fn scan_roots(root: &Path, base: &[Item], dirs: BTreeSet<SyncPath>) -> Vec<SyncPath> {
    let synced: HashSet<&SyncPath> = base
        .iter()
        .filter(|i| i.kind == Kind::Dir && i.local.is_some())
        .map(|i| &i.path)
        .collect();
    let mut found = BTreeSet::new();
    for mut d in dirs {
        while !d.is_root() && !(synced.contains(&d) && d.to_local(root).is_dir()) {
            d = d.parent().unwrap_or_else(SyncPath::root);
        }
        found.insert(d);
    }
    found
        .iter()
        .filter(|d| !found.iter().any(|o| o.is_ancestor_of(d)))
        .cloned()
        .collect()
}

/// Hash the candidates and fill in their checksums. Files that changed while
/// hashed stay without one (they count as changed).
async fn hash_files(
    root: &Path,
    entries: &[LocalEntry],
    candidates: &[SyncPath],
    items: &mut [LocalItem],
) -> usize {
    if candidates.is_empty() {
        return 0;
    }
    let Ok(hasher) = Hasher::new(4) else { return 0 };
    let jobs = candidates.iter().filter_map(|p| {
        let entry = entries
            .binary_search_by(|e| e.path.cmp(p))
            .ok()
            .map(|i| &entries[i])?;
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
    use futures::stream::FuturesUnordered;
    // A named async fn over owned paths, not a closure over borrowed ones:
    // rustc can't prove the latter `Send` inside a spawned task.
    async fn one<R: Remote>(remote: &R, p: SyncPath) -> Option<(SyncPath, (String, u64))> {
        match exec::remote_checksum(remote, &p).await {
            Ok(sum) => Some((p, sum)),
            Err(e) => {
                tracing::debug!(path = %p, "not compared: {e}");
                None
            }
        }
    }
    let mut out = HashMap::new();
    let mut todo = paths.iter();
    let mut running = FuturesUnordered::new();
    loop {
        while running.len() < 4 {
            let Some(p) = todo.next() else { break };
            running.push(one(remote, p.clone()));
        }
        let next = tokio::select! {
            () = cancel.cancelled() => break,
            next = running.next() => next,
        };
        match next {
            Some(Some((p, sum))) => {
                out.insert(p, sum);
            }
            Some(None) => {}
            None => break,
        }
    }
    out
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
/// row. Transient errors (a lock, a 5xx, the network) usually clear soon:
/// 10 seconds, doubling. Item errors (quota, permissions) need someone to
/// act: 1 minute, doubling. At most 6 hours either way.
pub fn backoff(class: FailClass, attempts: u32) -> i64 {
    let first = if class == FailClass::Transient {
        10
    } else {
        60
    };
    (first << attempts.saturating_sub(1).min(12)).min(6 * 3600)
}

/// Update the `errors` table: failed paths get (another) backoff, paths that
/// went through are cleared, and so are paths the plan no longer touches,
/// if this run looked at them (`scanned`: the local folders it scanned). A
/// targeted run that didn't look leaves their errors and backoffs as they are.
fn record_errors(
    journal: &Journal,
    plan: &Plan,
    outcome: &Outcome,
    old: &[PathError],
    scanned: &[SyncPath],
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
                    retry_at: now + backoff(e.class, attempts),
                }));
            }
            OpStatus::Done | OpStatus::Failed(_) => {}
            // Not tried this time: whatever was recorded still stands.
            OpStatus::NotRun | OpStatus::Skipped { .. } | OpStatus::Held => {
                keep.insert(path);
            }
        }
    }
    let looked_at = |p: &SyncPath| scanned.iter().any(|d| d.is_root() || d.is_ancestor_of(p));
    for path in old.keys() {
        if !keep.contains(path) && looked_at(path) {
            ops.push(journal::Op::RemoveError((*path).clone()));
        }
    }
    if !ops.is_empty() {
        journal.write_blocking(ops)?;
    }
    Ok(())
}

fn unix_now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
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
        assert_eq!(backoff(FailClass::Item, 1), 60);
        assert_eq!(backoff(FailClass::Item, 2), 120);
        assert_eq!(backoff(FailClass::Item, 5), 960);
        assert_eq!(backoff(FailClass::Item, 50), 6 * 3600);
        assert_eq!(backoff(FailClass::Transient, 1), 10);
        assert_eq!(backoff(FailClass::Transient, 3), 40);
        assert_eq!(backoff(FailClass::Transient, 50), 6 * 3600);
    }
}
