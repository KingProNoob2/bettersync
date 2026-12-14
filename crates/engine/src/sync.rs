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
use crate::reconcile::{
    self, ConflictKind, Input, Kind, Known, LocalItem, Op, Options, Plan, RemoteItem, Sides,
};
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

/// Journal `meta` key: [`IgnoreRules::fingerprint`] of the rules the
/// journal's folder ETags were recorded under.
pub const IGNORE_META: &str = "ignore_rules";

/// Journal `meta` key: the folder hasn't been synced through yet. Set when
/// it is added, cleared after the first run that gets through the whole
/// folder. Until then [`SyncOptions::new_folder_limit`] doesn't apply: the
/// user chose this folder (and its subfolders) to sync.
pub const FIRST_SYNC_META: &str = "first_sync";

/// New server folders larger than this wait for the user (500 MB).
pub const DEFAULT_NEW_FOLDER_LIMIT: u64 = 500_000_000;

/// How to run.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// Executor settings.
    pub exec: ExecOptions,
    /// Run even if a safety guard trips (`--yes`, tests).
    pub confirmed: bool,
    /// The guard the user saw and accepted: a run whose guard is
    /// [within](crate::reconcile::Guard::within) it goes ahead; one that
    /// would delete more stops again.
    pub approved: Option<crate::reconcile::Guard>,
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
            approved: None,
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
    /// Local items the scanner couldn't use (unreadable folders, symlinks,
    /// names that can't be synced), in the folders it scanned.
    pub local_problems: Vec<crate::local::Problem>,
    /// The folders scanned, each with everything below it.
    pub scanned_roots: Vec<SyncPath>,
    /// Server items that can't be synced, with the directory listing them.
    pub remote_unusable: Vec<(SyncPath, crate::remote::Unusable)>,
    /// The server directories listed (each without its subdirectories).
    pub listed_dirs: Vec<SyncPath>,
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
    // Normally nothing to do, and quick when there is. A dry run changes
    // nothing, this included.
    let recovered = if opts.dry_run {
        0
    } else {
        exec::recover(journal, &folder.root)?
    };

    let scope = SyncPath::root();

    // Ignore rules changed since the folder ETags in the journal were
    // recorded: what the old rules hid has no rows in the journal, so a
    // folder whose ETag didn't change may still hold server items the
    // journal doesn't know. Forget those ETags (every folder is listed
    // again, and recorded again once in sync under these rules), and scan
    // everything. (A journal without a fingerprint, from before it was
    // kept or just adopted, gets one: the rules it was recorded under
    // aren't known.)
    let rules_print = folder.ignore.fingerprint();
    let stored_print = journal.meta(IGNORE_META)?;
    let rules_changed = stored_print.as_deref().is_some_and(|p| p != rules_print);
    if rules_changed {
        tracing::info!("the ignore rules changed: listing and scanning everything");
        if !opts.dry_run {
            let ops = forget_folder_etags(&journal.all()?);
            if !ops.is_empty() {
                journal.write(ops).await?;
            }
        }
    }
    let full = LocalScope::Full;
    let local_scope = if rules_changed {
        &full
    } else {
        &opts.local_scope
    };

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
                let synced = journal.get(&e.path)?.is_some_and(|i| i.remote.is_some());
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
    let (base, mut scan, mut remote_snap) = match local_scope {
        LocalScope::Full => {
            let base = journal.all()?;
            let (scan, remote) = tokio::join!(
                scan_local(folder, &base, vec![SyncPath::root()], opts.case_sensitive),
                discovery::discover(remote, journal, &scope, &excluded)
            );
            (base, scan?, remote?)
        }
        LocalScope::Dirs(dirty) => {
            let remote = discovery::discover(remote, journal, &scope, &excluded).await?;
            let mut dirs = dirty.clone();
            dirs.extend(remote_changed_dirs(journal, &remote)?);
            let dirs = scan_roots(journal, &folder.root, dirs)?;
            // A server folder that didn't change and isn't scanned here is
            // as in the journal on both sides: what is inside it can't
            // matter, and isn't read.
            let quiet: Vec<SyncPath> = remote
                .unchanged
                .iter()
                .filter(|u| {
                    !dirs
                        .iter()
                        .any(|d| d == *u || d.is_ancestor_of(u) || u.is_ancestor_of(d))
                })
                .cloned()
                .collect();
            let base = journal.all_except(&quiet)?;
            let scan = scan_local(folder, &base, dirs.clone(), opts.case_sensitive).await?;
            // Scanned more than planned (a folder went away, so it scanned
            // everything): then all of the journal is needed.
            let base = if scan.dirs == dirs || quiet.is_empty() {
                base
            } else {
                drop(base);
                journal.all()?
            };
            (base, scan, remote)
        }
    };
    // Exclusions inside folders the server moved apply at the new place.
    excluded.extend(remote_snap.moved_excluded.iter().cloned());
    // Folders that may have been deleted here, whose server contents were
    // taken from the journal: list them, so the reconciler sees what the
    // journal doesn't have (ignored items) before deleting them there.
    // Everything, when the ignore rules changed (a dry run couldn't forget
    // the ETags).
    let gone_here = if rules_changed {
        vec![SyncPath::root()]
    } else {
        unlisted_gone_here(&base, &scan, &remote_snap.unchanged)
    };
    if !gone_here.is_empty() {
        let moved = remote_snap.moved_excluded.len();
        discovery::list_unchanged(remote, journal, &mut remote_snap, &gone_here, &excluded).await?;
        excluded.extend(remote_snap.moved_excluded[moved..].iter().cloned());
    }
    let case_insensitive = !scan.case_sensitive;
    let scanned = scan.dirs.clone();
    let scanned_items = scan.entries.len();

    let local_names: HashMap<SyncPath, PathBuf> = scan
        .entries
        .iter()
        .filter_map(|e| e.local_rel.clone().map(|r| (e.path.clone(), r)))
        .collect();
    if !opts.dry_run {
        remove_stale_temps(&folder.root, &local_names, &scan.temps);
    }
    // Only what was scanned: outside the scanned folders, things are as
    // they were last synced, and `reconcile::trim` takes them from the
    // journal where they matter.
    let local_items: Vec<LocalItem> = std::mem::take(&mut scan.entries)
        .into_iter()
        .map(LocalItem::from)
        .collect();
    // A name the scanner can't use only keeps its folder from being
    // deleted here; everything else about the folder syncs.
    let (kept, unknown): (Vec<_>, Vec<_>) = scan
        .problems
        .iter()
        .partition(|p| matches!(p, crate::local::Problem::InvalidName { .. }));
    let local_unknown: Vec<SyncPath> = unknown.iter().map(|p| p.path().clone()).collect();
    let local_kept: Vec<SyncPath> = kept.iter().map(|p| p.path().clone()).collect();

    // Build output (a Rust project's target, a Gradle build folder),
    // recognised on any side, is hidden on all of them.
    let build_output: Vec<SyncPath> = {
        let mut found = crate::build_output::find(
            base.iter()
                .map(|i| (&i.path, i.kind == Kind::Dir))
                .chain(local_items.iter().map(|i| (&i.path, i.kind == Kind::Dir)))
                .chain(
                    remote_snap
                        .items
                        .iter()
                        .map(|i| (&i.path, i.kind == Kind::Dir)),
                ),
        );
        found.extend(scan.build_output.iter().cloned());
        let mut v: Vec<SyncPath> = found.into_iter().collect();
        v.sort();
        v
    };

    // New large server folders wait for the user, except in the folder's
    // first sync: the user just chose what to sync.
    let first_sync =
        journal.meta(FIRST_SYNC_META)?.is_some() || journal.children(&SyncPath::root())?.is_empty();
    let new_large_folders = match opts.new_folder_limit {
        Some(limit) if !first_sync => new_large_folders(
            &base,
            &local_items,
            &remote_snap.items,
            &excluded,
            &approved,
            limit,
        ),
        _ => Vec::new(),
    };
    // Build output isn't synced, so it doesn't wait either.
    let new_large_folders: Vec<_> = new_large_folders
        .into_iter()
        .filter(|(path, _)| {
            !build_output
                .iter()
                .any(|b| b == path || b.is_ancestor_of(path))
        })
        .collect();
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
    ropts.build_output = &build_output;
    ropts.case_insensitive = case_insensitive;
    ropts.trust_size_and_mtime = opts.adopt;
    ropts.mass_delete = opts.mass_delete;
    ropts.windows_names = cfg!(windows);
    ropts.server_names = remote.name_rules();
    let journal_total = match local_scope {
        LocalScope::Full => base.len(),
        LocalScope::Dirs(_) => usize::try_from(journal.count()?).unwrap_or(usize::MAX),
    };

    // Leave out what is settled on every side, fill in what is as in the
    // journal. From here on, the three sides hold only what can matter.
    let frozen: Vec<SyncPath> = local_unknown
        .iter()
        .chain(&local_kept)
        .chain(&remote_snap.unknown)
        .cloned()
        .collect();
    let Sides {
        base,
        local: mut local_items,
        remote: mut remote_items,
    } = reconcile::trim(
        Sides {
            base,
            local: local_items,
            remote: std::mem::take(&mut remote_snap.items),
        },
        &Known {
            local_scanned: &scanned,
            remote_unchanged: &remote_snap.unchanged,
            frozen: &frozen,
        },
    );

    // First pass: which files are worth hashing.
    let candidates = {
        let input = Input {
            scope: &scope,
            base: &base,
            local: &local_items,
            local_unknown: &local_unknown,
            local_ignored: &scan.ignored_in,
            remote: &remote_items,
            remote_unknown: &remote_snap.unknown,
            local_kept: &local_kept,
            remote_scope_permissions: &remote_snap.scope.permissions,
            journal_total,
        };
        reconcile::hash_candidates(&input, &ropts)
    };
    let hashed = hash_files(&folder.root, &local_names, &candidates, &mut local_items).await;

    let plan_with = |remote: &[RemoteItem]| {
        let input = Input {
            scope: &scope,
            base: &base,
            local: &local_items,
            local_unknown: &local_unknown,
            local_ignored: &scan.ignored_in,
            remote,
            remote_unknown: &remote_snap.unknown,
            local_kept: &local_kept,
            remote_scope_permissions: &remote_snap.scope.permissions,
            journal_total,
        };
        reconcile::reconcile(&input, &ropts)
    };
    let mut plan = plan_with(&remote_items);

    // Third pass: a file created on both sides with the same size, whose
    // server copy has no checksum (bulk and browser uploads store none, and
    // an upload whose answer was lost looks like this): download it and
    // compare, so identical files don't become conflicts.
    let compare = twins_to_compare(&plan);
    let mut compared = 0;
    if !compare.is_empty() {
        // A conflict found before has the server version staged: compare
        // with that while the server still has that version.
        let mut sums = staged_checksums(journal, &remote_items, &compare).await?;
        let fetch: Vec<SyncPath> = compare
            .into_iter()
            .filter(|p| !sums.contains_key(p))
            .collect();
        let fetched = remote_checksums(remote, &fetch, cancel).await;
        compared = fetched.len();
        sums.extend(fetched);
        if !sums.is_empty() {
            for item in &mut remote_items {
                if let Some((sum, len)) = sums.get(&item.path)
                    && *len == item.size
                {
                    item.checksum = Some(sum.clone());
                }
            }
            plan = plan_with(&remote_items);
        }
    }
    let mut report = Report {
        plan,
        outcome: None,
        recovered,
        scanned: scanned_items,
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
        local_problems: scan.problems.clone(),
        scanned_roots: scan.dirs.clone(),
        remote_unusable: std::mem::take(&mut remote_snap.unusable),
        listed_dirs: std::mem::take(&mut remote_snap.listed_dirs),
    };
    if opts.dry_run {
        report.elapsed = began.elapsed();
        return Ok(report);
    }
    let conflicts = crate::conflicts::record(journal, &report.plan, unix_now()).await?;
    if let Some(guard) = &report.plan.guard
        && !opts.confirmed
        && !opts.approved.as_ref().is_some_and(|ok| guard.within(ok))
    {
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
    if stored_print.as_deref() != Some(rules_print) {
        // From now on, folder ETags are recorded under these rules.
        journal
            .write(vec![journal::Op::SetMeta {
                key: IGNORE_META.into(),
                value: Some(rules_print.to_owned()),
            }])
            .await?;
    }
    let whole = matches!(local_scope, LocalScope::Full)
        && outcome.stopped.is_none()
        && !cancel.is_cancelled();
    if whole && journal.meta(FIRST_SYNC_META)?.is_some() {
        journal
            .write(vec![journal::Op::SetMeta {
                key: FIRST_SYNC_META.into(),
                value: None,
            }])
            .await?;
    }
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
    /// The executor's temporary download files found: (folder, name).
    temps: Vec<(SyncPath, String)>,
    /// Folders directly holding ignored items not marked deletable (`]`),
    /// sorted, without duplicates.
    ignored_in: Vec<SyncPath>,
    /// Build output folders the scanner skipped.
    build_output: Vec<SyncPath>,
}

/// A temporary download file this old is left over from a run that
/// crashed (one that is still being written is newer).
const STALE_TEMP_AGE: Duration = Duration::from_secs(3600);

/// Remove temporary download files left over by runs that crashed. (Those
/// of a run that was stopped are removed as it stops, and those that were
/// about to be put in place are [`exec::recover`]ed.)
fn remove_stale_temps(
    root: &Path,
    local_names: &HashMap<SyncPath, PathBuf>,
    temps: &[(SyncPath, String)],
) {
    for (dir, name) in temps {
        let path = exec::local_path(root, local_names, dir).join(name);
        let stale = std::fs::symlink_metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > STALE_TEMP_AGE));
        if stale {
            tracing::info!(path = %path.display(), "removing a temporary file left by an interrupted download");
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The executor's temporary files among what the ignore rules skipped.
fn temps_in(ignored: &[crate::local::Ignored]) -> impl Iterator<Item = (SyncPath, String)> + '_ {
    ignored
        .iter()
        .filter(|i| !i.is_dir && exec::is_temp_name(&i.name))
        .map(|i| (i.parent.clone(), i.name.clone()))
}

/// The folders holding ignored items that keep a folder from being deleted
/// with them: those not marked deletable (`]`). BetterSync's own temporary
/// files don't count.
fn ignored_in(ignored: &[crate::local::Ignored]) -> impl Iterator<Item = SyncPath> + '_ {
    ignored
        .iter()
        .filter(|i| !i.deletable && !exec::is_temp_name(&i.name))
        .map(|i| i.parent.clone())
}

/// Scan `dirs` (topmost folders, none inside another). If a folder can't be
/// scanned (it went away since), scan everything instead. `base` (the
/// journal) says how many entries to expect.
async fn scan_local(
    folder: &Folder<'_>,
    base: &[Item],
    dirs: Vec<SyncPath>,
    case_sensitive: Option<bool>,
) -> Result<LocalScan, SyncError> {
    let root = folder.root.clone();
    let rules = folder.ignore.clone();
    // `base` is sorted by path, so each folder's contents are one run of it.
    let local_in = |items: &[Item]| items.iter().filter(|i| i.local.is_some()).count();
    let expected: Vec<usize> = dirs
        .iter()
        .map(|d| {
            if d.is_root() {
                return local_in(base);
            }
            // Strictly inside `d`: from "d/" up to "d0" ('0' follows '/').
            let (lo, hi) = (format!("{}/", d.as_str()), format!("{}0", d.as_str()));
            let from = base.partition_point(|i| i.path.as_str() < lo.as_str());
            let to = base.partition_point(|i| i.path.as_str() < hi.as_str());
            local_in(&base[from..to.max(from)])
        })
        .collect();
    let everything = if dirs.iter().any(SyncPath::is_root) {
        0
    } else {
        local_in(base)
    };
    let job = tokio::task::spawn_blocking(move || -> Result<LocalScan, SyncError> {
        let mut opts = ScanOptions::default();
        let mut scan = LocalScan {
            dirs: Vec::new(),
            entries: Vec::new(),
            problems: Vec::new(),
            case_sensitive: false,
            temps: Vec::new(),
            ignored_in: Vec::new(),
            build_output: Vec::new(),
        };
        for (dir, expected) in dirs.iter().zip(expected) {
            // A few more than last time, so some new files fit too.
            opts.expected = expected + expected / 64;
            match local::scan(&root, dir, &rules, &opts) {
                Ok(snap) => {
                    // Not `extend` into an empty list: that copies, and for
                    // a full scan holds every entry twice.
                    if scan.entries.is_empty() {
                        scan.entries = snap.entries;
                    } else {
                        scan.entries.extend(snap.entries);
                    }
                    scan.problems.extend(snap.problems);
                    scan.temps.extend(temps_in(&snap.ignored));
                    scan.ignored_in.extend(ignored_in(&snap.ignored));
                    scan.build_output.extend(snap.build_output);
                }
                Err(e) if dir.is_root() => return Err(e.into()),
                Err(e) => {
                    tracing::debug!(dir = %dir, "scanning everything instead: {e}");
                    opts.expected = everything + everything / 64;
                    let snap = local::scan(&root, &SyncPath::root(), &rules, &opts)?;
                    scan.entries = snap.entries;
                    scan.problems = snap.problems;
                    scan.temps = temps_in(&snap.ignored).collect();
                    scan.ignored_in = ignored_in(&snap.ignored).collect();
                    scan.build_output = snap.build_output;
                    scan.dirs = vec![SyncPath::root()];
                    break;
                }
            }
            scan.dirs.push(dir.clone());
        }
        scan.ignored_in.sort();
        scan.ignored_in.dedup();
        // A single scan is sorted already; sorting would only take memory.
        if !scan.entries.is_sorted_by(|a, b| a.path <= b.path) {
            scan.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        }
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
/// changed only because something inside it did isn't one.) Only listed
/// folders can have such contents: the others are unchanged.
fn remote_changed_dirs(
    journal: &Journal,
    snap: &RemoteSnapshot,
) -> Result<BTreeSet<SyncPath>, journal::Error> {
    let mut now: HashMap<&str, Vec<&RemoteItem>> = HashMap::new();
    for r in &snap.items {
        let p = r.path.as_str();
        now.entry(p.rfind('/').map_or("", |i| &p[..i]))
            .or_default()
            .push(r);
    }
    let mut out = BTreeSet::new();
    for dir in &snap.listed_dirs {
        let known = journal.children(dir)?;
        let listed = now.get(dir.as_str()).map_or(&[][..], Vec::as_slice);
        // New, changed or moved here.
        let changed = listed.iter().any(|r| {
            !find(&known, &r.path).is_some_and(|item| {
                item.remote.as_ref().is_some_and(|k| {
                    item.kind == r.kind
                        && k.file_id == r.file_id
                        && (r.kind == Kind::Dir || (k.etag == r.etag && k.size == r.size))
                })
            })
        });
        // Gone: on the server when last synced, not in the listing now.
        // (Inside a deleted folder, the folder is enough.)
        let gone = || {
            known.iter().any(|item| {
                item.remote.is_some()
                    && !listed.iter().any(|r| r.path == item.path)
                    && !snap
                        .unknown
                        .iter()
                        .any(|u| *u == item.path || u.is_ancestor_of(&item.path))
            })
        };
        if changed || gone() {
            out.insert(dir.clone());
        }
    }
    Ok(out)
}

/// Journal ops that clear every folder's recorded server ETag, so that
/// discovery lists it again.
fn forget_folder_etags(base: &[Item]) -> Vec<journal::Op> {
    base.iter()
        .filter(|i| i.kind == Kind::Dir && i.remote.as_ref().is_some_and(|r| !r.etag.is_empty()))
        .map(|i| {
            let mut item = i.clone();
            if let Some(r) = &mut item.remote {
                r.etag.clear();
            }
            journal::Op::Put(item)
        })
        .collect()
}

/// Synced folders inside the scanned local folders that aren't there as
/// folders any more (deleted here, or moved), whose server contents weren't
/// listed: at or inside a folder whose ETag didn't change. Top-most only.
fn unlisted_gone_here(base: &[Item], scan: &LocalScan, unchanged: &[SyncPath]) -> Vec<SyncPath> {
    if unchanged.is_empty() {
        return Vec::new();
    }
    let unchanged: HashSet<&str> = unchanged.iter().map(SyncPath::as_str).collect();
    let not_listed = |p: &SyncPath| {
        let mut cur = Some(p.clone());
        while let Some(c) = cur {
            if c.is_root() {
                return false;
            }
            if unchanged.contains(c.as_str()) {
                return true;
            }
            cur = c.parent();
        }
        false
    };
    let scanned = |p: &SyncPath| scan.dirs.iter().any(|d| d.is_ancestor_of(p));
    let here = |p: &SyncPath| {
        scan.entries
            .binary_search_by(|e| e.path.cmp(p))
            .is_ok_and(|i| scan.entries[i].kind == Kind::Dir)
    };
    let mut out: Vec<SyncPath> = Vec::new();
    for item in base {
        if item.kind != Kind::Dir || item.remote.is_none() || item.local.is_none() {
            continue;
        }
        if out.last().is_some_and(|o| o.is_ancestor_of(&item.path)) {
            continue;
        }
        if scanned(&item.path) && !here(&item.path) && not_listed(&item.path) {
            out.push(item.path.clone());
        }
    }
    out
}

/// The item at `path` in `items` (sorted by path).
fn find<'a>(items: &'a [Item], path: &SyncPath) -> Option<&'a Item> {
    items
        .binary_search_by(|i| i.path.cmp(path))
        .ok()
        .map(|i| &items[i])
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
    let in_local = |p: &SyncPath| local.binary_search_by(|i| i.path.cmp(p)).is_ok();
    let maybe_new: Vec<&RemoteItem> = remote
        .iter()
        .filter(|r| {
            r.kind == Kind::Dir
                && !r.path.is_root()
                && find(base, &r.path).is_none()
                && !in_local(&r.path)
        })
        .collect();
    if maybe_new.is_empty() {
        return Vec::new();
    }
    // Not moved from a synced place.
    let known_ids: HashSet<&str> = base
        .iter()
        .filter_map(|i| Some(i.remote.as_ref()?.file_id.as_str()))
        .collect();
    let new: HashSet<&SyncPath> = maybe_new
        .into_iter()
        .filter(|r| !known_ids.contains(r.file_id.as_str()))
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
fn scan_roots(
    journal: &Journal,
    root: &Path,
    dirs: BTreeSet<SyncPath>,
) -> Result<Vec<SyncPath>, journal::Error> {
    let synced = |d: &SyncPath| -> Result<bool, journal::Error> {
        Ok(journal
            .get(d)?
            .is_some_and(|i| i.kind == Kind::Dir && i.local.is_some()))
    };
    let mut found = BTreeSet::new();
    for mut d in dirs {
        while !d.is_root() && !(synced(&d)? && d.to_local(root).is_dir()) {
            d = d.parent().unwrap_or_else(SyncPath::root);
        }
        found.insert(d);
    }
    Ok(found
        .iter()
        .filter(|d| !found.iter().any(|o| o.is_ancestor_of(d)))
        .cloned()
        .collect())
}

/// Hash the candidates and fill in their checksums. Files that changed while
/// hashed stay without one (they count as changed). `items` is sorted by
/// path; `local_names` has the on-disk names that differ from the paths.
async fn hash_files(
    root: &Path,
    local_names: &HashMap<SyncPath, PathBuf>,
    candidates: &[SyncPath],
    items: &mut [LocalItem],
) -> usize {
    if candidates.is_empty() {
        return 0;
    }
    let Ok(hasher) = Hasher::new(4) else { return 0 };
    let jobs = candidates.iter().filter_map(|p| {
        let item = items
            .binary_search_by(|i| i.path.cmp(p))
            .ok()
            .map(|i| &items[i])?;
        let (size, mtime_ns) = (item.size, item.mtime_ns);
        let on_disk = local_names
            .get(p)
            .map_or_else(|| p.to_local(root), |rel| root.join(rel));
        let fut = hasher.hash(on_disk);
        Some(async move { (p.clone(), size, mtime_ns, fut.await) })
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

/// Checksums of the server files at `paths` from the copies staged for
/// their conflicts, where the server's ETag and size are still those of
/// the staged copy.
async fn staged_checksums(
    journal: &Journal,
    remote: &[RemoteItem],
    paths: &[SyncPath],
) -> Result<HashMap<SyncPath, (String, u64)>, SyncError> {
    let mut files = Vec::new();
    for c in journal.conflicts()? {
        let (Some(staged), Some(etag), Some(side)) = (&c.staged, &c.staged_etag, &c.remote) else {
            continue;
        };
        if !paths.contains(&side.path) {
            continue;
        }
        let Some(now) = remote.iter().find(|r| r.path == side.path) else {
            continue;
        };
        if now.etag == *etag && now.size == side.size {
            files.push((side.path.clone(), staged.clone(), side.size));
        }
    }
    if files.is_empty() {
        return Ok(HashMap::new());
    }
    tokio::task::spawn_blocking(move || {
        files
            .into_iter()
            .filter_map(|(path, staged, size)| {
                let h = crate::hash::hash_file(&staged).ok()?;
                (h.size == size).then_some((path, (h.checksum, h.size)))
            })
            .collect()
    })
    .await
    .map_err(|e| SyncError::Local(format!("hashing staged copies: {e}")))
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
    let (first, most) = match class {
        FailClass::Transient => (10, 6 * 3600),
        // Space is often freed soon after: don't wait hours to notice.
        FailClass::QuotaFull | FailClass::DiskFull => (60, 30 * 60),
        _ => (60, 6 * 3600),
    };
    (first << attempts.saturating_sub(1).min(12)).min(most)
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
            OpStatus::Failed(e)
                if matches!(
                    e.class,
                    FailClass::Transient
                        | FailClass::Item
                        | FailClass::QuotaFull
                        | FailClass::DiskFull
                ) =>
            {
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
        assert_eq!(backoff(FailClass::QuotaFull, 1), 60);
        assert_eq!(backoff(FailClass::DiskFull, 50), 30 * 60);
    }
}
