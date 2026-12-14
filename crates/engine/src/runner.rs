//! Continuous sync of one folder: [`FolderRunner`] turns [`Trigger`]s into
//! sync runs.
//!
//! - **Debounce:** a run starts once triggers have been quiet for
//!   [`RunnerOptions::debounce`], or [`RunnerOptions::max_delay`] after the
//!   first one at the latest. One run at a time; triggers that arrive during
//!   a run are collected for the next one.
//! - **Targeted runs:** local triggers name folders, and a run scans only
//!   those (plus whatever changed on the server, see
//!   [`LocalScope::Dirs`]). A full run happens at startup, when the watcher
//!   lost events, after a wake or a network change, every
//!   [`RunnerOptions::full_every`], and when asked for.
//! - **Server changes** come from notify_push. Without it (not installed,
//!   disconnected, or refusing the login), the runner polls the server
//!   folder's ETag every [`RunnerOptions::poll_every`]. A poll never holds up
//!   runs; one without an answer in [`POLL_TIMEOUT`] is dropped.
//! - **Without a file system watcher** (it couldn't start), the whole local
//!   folder is scanned every [`RunnerOptions::scan_without_watcher`].
//! - **Follow-ups:** files too new to upload, ops that found something
//!   changed, and paths waiting for an error backoff each get another run
//!   when they're due. A run that couldn't start (the server is unreachable)
//!   is retried with a growing delay.
//!
//! - **Power:** while the battery is low (or macOS Low Power Mode is on),
//!   runs are held back and their triggers collected; checked with the
//!   system check. "Sync now" still runs. See [`PowerCheck`].
//!
//! Idle, the runner wakes only for its timers: the system check once a
//! minute, and the poll when notify_push isn't connected.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sync_path::SyncPath;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::sleep_until;
use tokio_util::sync::CancellationToken;

use crate::exec::{Event, FailClass, OpStatus};
use crate::reconcile::{Guard, RemoteItem};
use crate::remote::Remote;
use crate::sync::{Folder, LocalScope, Report, SyncError, SyncOptions, op_path, sync_once};
use crate::watch::Trigger;

/// The journal `meta` key that says a folder is being adopted by size and
/// modification time ([`SyncOptions::adopt`]): set when the folder is
/// added, cleared by the runner once a run got through the whole folder.
pub const ADOPT_META: &str = "adopt";

/// A poll of the server without an answer by then is dropped (and tried
/// again at the next poll).
pub const POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// Timing of a [`FolderRunner`].
#[derive(Debug, Clone)]
pub struct RunnerOptions {
    /// Settings for each run. `local_scope`, `min_age` and `case_sensitive`
    /// are set by the runner.
    pub sync: SyncOptions,
    /// Quiet time after the last trigger before a run starts.
    pub debounce: Duration,
    /// Longest wait after the first trigger, even if triggers keep coming.
    pub max_delay: Duration,
    /// Upload a file only once it hasn't changed for this long.
    pub min_age: Duration,
    /// How often to check the server when notify_push isn't connected.
    pub poll_every: Duration,
    /// How often to run a full sync anyway, in case an event was missed.
    pub full_every: Duration,
    /// No file system watcher runs (it couldn't start): scan the whole
    /// local folder this often. `None`: a watcher sends the changes.
    pub scan_without_watcher: Option<Duration>,
    /// How often to look for a wake from sleep or a network change.
    pub system_every: Duration,
    /// First delay before retrying a run that couldn't start; it doubles up
    /// to `max_retry`.
    pub retry: Duration,
    /// Longest delay between retries.
    pub max_retry: Duration,
    /// Whether to hold runs back to save power; asked at startup and with
    /// each system check.
    pub power: PowerCheck,
}

/// Whether syncing should wait to save power, and why ("the battery is
/// low"). Called on a blocking thread.
#[derive(Clone)]
pub struct PowerCheck(std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>);

impl PowerCheck {
    /// Ask `f`.
    pub fn new(f: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(f))
    }

    /// Never hold (tests, or a user who turned it off).
    pub fn never() -> Self {
        Self::new(|| None)
    }

    /// This computer's power source: hold while on battery at `low` percent
    /// or less, and in Low Power Mode.
    pub fn battery(low: u8) -> Self {
        Self::new(move || platform::power::read()?.hold_reason(low).map(str::to_owned))
    }

    async fn check(&self) -> Option<String> {
        let f = self.0.clone();
        tokio::task::spawn_blocking(move || f())
            .await
            .ok()
            .flatten()
    }
}

impl std::fmt::Debug for PowerCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PowerCheck")
    }
}

impl Default for RunnerOptions {
    fn default() -> Self {
        Self {
            sync: SyncOptions::default(),
            debounce: Duration::from_secs(1),
            max_delay: Duration::from_secs(10),
            min_age: Duration::from_secs(2),
            poll_every: Duration::from_secs(30),
            full_every: Duration::from_secs(6 * 3600),
            scan_without_watcher: None,
            system_every: Duration::from_secs(60),
            retry: Duration::from_secs(15),
            max_retry: Duration::from_secs(600),
            power: PowerCheck::battery(20),
        }
    }
}

/// What the runner is doing, for a UI or a log.
#[derive(Debug, Clone)]
pub enum RunnerEvent {
    /// A run started.
    Started {
        /// A full run (else targeted).
        full: bool,
        /// Why, for logs.
        why: String,
    },
    /// A run ended.
    Finished(Box<Report>),
    /// A run couldn't start or was stopped; it's retried in `retry_in`.
    Failed {
        /// What went wrong.
        error: String,
        /// When the next attempt is.
        retry_in: Duration,
    },
    /// A safety guard stopped a run; nothing was changed. Runs continue
    /// when there's a new reason to sync, and stop at the guard again while
    /// it still applies, until a [`Trigger::Confirm`].
    Guard(Guard),
    /// Runs are held back to save power (until [`RunnerEvent::Resumed`]);
    /// what changes meanwhile is synced then. Also sent again after a run
    /// the user asked for while held.
    Held {
        /// Why: "the battery is low", "Low Power Mode is on".
        why: String,
    },
    /// Power is back: held runs go ahead.
    Resumed,
    /// Progress of the running run's ops.
    Exec(Event),
}

/// Why [`FolderRunner::run`] returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    /// The cancellation token fired.
    Cancelled,
    /// The server refused the credentials. Nothing more is tried with
    /// them: no runs, no polling. Start a new runner after logging in again.
    NeedsLogin(String),
}

/// What the next run has to look at.
#[derive(Debug, Default)]
struct Pending {
    full: Option<&'static str>,
    /// The safety guard the user accepted ([`Trigger::Confirm`]).
    approved: Option<Guard>,
    /// Retry failed paths now ([`Trigger::RetryNow`]).
    retry_now: bool,
    /// The user asked: runs even while held back for power.
    forced: bool,
    dirs: BTreeSet<SyncPath>,
    remote: bool,
    /// When the first and the latest trigger arrived.
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Pending {
    fn touch(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    fn full(&mut self, why: &'static str, now: Instant) {
        self.full.get_or_insert(why);
        self.touch(now);
    }

    fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// Add `other`'s work to this, as triggered `now`.
    fn merge(&mut self, other: Pending, now: Instant) {
        if let Some(why) = other.full {
            self.full.get_or_insert(why);
        }
        if other.approved.is_some() {
            self.approved = other.approved;
        }
        self.retry_now |= other.retry_now;
        self.forced |= other.forced;
        self.dirs.extend(other.dirs);
        self.remote |= other.remote;
        self.touch(now);
    }
}

/// What the user asked of a run, beyond what to look at: kept for its retry
/// when it fails or stops.
#[derive(Debug)]
struct Asked {
    approved: Option<Guard>,
    retry_now: bool,
    forced: bool,
}

impl Asked {
    /// Add this to `to`, unless `to` has a newer confirmation already.
    fn keep(&self, to: &mut Pending) {
        if to.approved.is_none() {
            to.approved.clone_from(&self.approved);
        }
        to.retry_now |= self.retry_now;
        to.forced |= self.forced;
    }
}

/// Keeps one folder in sync.
#[derive(Debug)]
pub struct FolderRunner<'a, R> {
    folder: Folder<'a>,
    remote: &'a R,
    opts: RunnerOptions,
    lock: Option<std::sync::Arc<tokio::sync::Mutex<()>>>,
}

impl<'a, R: Remote> FolderRunner<'a, R> {
    /// A runner for `folder`.
    pub fn new(folder: Folder<'a>, remote: &'a R, opts: RunnerOptions) -> Self {
        Self {
            folder,
            remote,
            opts,
            lock: None,
        }
    }

    /// Hold `lock` during every run, so whoever else holds it (resolving a
    /// conflict, excluding a folder) never overlaps one.
    #[must_use]
    pub fn with_lock(mut self, lock: std::sync::Arc<tokio::sync::Mutex<()>>) -> Self {
        self.lock = Some(lock);
        self
    }

    /// Run until `cancel`. Starts with a full sync. [`SyncOptions::adopt`]
    /// applies until a full run gets through without stopping; then
    /// [`ADOPT_META`] is cleared in the journal. `push` says whether
    /// notify_push is expected (a [`PushWatcher`](crate::watch::PushWatcher)
    /// is running); until it sends [`Trigger::PushConnected`] the server is
    /// polled.
    ///
    /// Returns when `cancel` fires, or when the server refuses the login
    /// ([`RunEnd::NeedsLogin`]): retrying with credentials the server
    /// rejects only gets the client throttled.
    pub async fn run(
        &self,
        mut triggers: UnboundedReceiver<Trigger>,
        events: Option<UnboundedSender<RunnerEvent>>,
        cancel: &CancellationToken,
    ) -> RunEnd {
        self.run_with(&mut triggers, events, cancel).await
    }

    /// [`run`](Self::run), borrowing the triggers, so the caller keeps them
    /// afterwards.
    pub async fn run_with(
        &self,
        triggers: &mut UnboundedReceiver<Trigger>,
        events: Option<UnboundedSender<RunnerEvent>>,
        cancel: &CancellationToken,
    ) -> RunEnd {
        let emit = |e: RunnerEvent| {
            if let Some(tx) = &events {
                let _ = tx.send(e);
            }
        };
        let o = &self.opts;
        let now = Instant::now();
        let mut pending = Pending::default();
        pending.full("startup", now);
        let mut push_up = false;
        let mut triggers_open = true;
        let mut case_sensitive = None;
        let mut server_etag: Option<String> = None;
        let mut system = platform::SystemWatch::new();
        let mut next_full = now + o.full_every;
        let mut next_scan = o.scan_without_watcher.map(|every| now + every);
        let mut next_poll = now + o.poll_every;
        // A poll of the server in flight. It is polled in the loop below,
        // so it never holds up triggers, runs or cancelling.
        let mut poll: Option<Pin<Box<dyn Future<Output = PollResult> + Send + '_>>> = None;
        let mut next_system = now + o.system_every;
        // A run that failed as a whole (or stopped): no run before this,
        // unless the user asks for one.
        let mut retry_at: Option<Instant> = None;
        // Follow-ups due later (settling files, paths in an error backoff).
        // They wait on their own, so new triggers still run as usual.
        let mut later = Pending::default();
        let mut later_at: Option<Instant> = None;
        // The work of runs a safety guard stopped (the folders they were to
        // scan): it rides along with the next run there's a new reason for,
        // so it isn't lost when the guard goes away without a confirmation.
        // Not a reason to run by itself, or the runs would just stop at the
        // guard again.
        let mut stalled = Pending::default();
        let mut failures = 0u32;
        // Runs in a row that stopped (a fatal error): their retry backs off.
        let mut stops = 0u32;
        // Startup runs at once; later runs wait for the triggers to settle.
        let mut immediate = true;
        // Held back to save power, and why.
        let mut held = o.power.check().await;
        if let Some(why) = &held {
            tracing::info!("holding syncs back: {why}");
            emit(RunnerEvent::Held { why: why.clone() });
        }
        let mut adopt = o.sync.adopt;

        loop {
            let may_run = held.is_none() || pending.forced;
            let run_at = (!pending.is_empty() && retry_at.is_none() && may_run).then(|| {
                if immediate {
                    Instant::now()
                } else {
                    let quiet = pending.last.unwrap_or(now) + o.debounce;
                    let cap = pending.first.unwrap_or(now) + o.max_delay;
                    quiet.min(cap)
                }
            });
            tokio::select! {
                biased;
                () = cancel.cancelled() => return RunEnd::Cancelled,
                t = triggers.recv(), if triggers_open => {
                    let now = Instant::now();
                    match t {
                        None => triggers_open = false,
                        Some(Trigger::Local(dir)) => {
                            pending.dirs.insert(dir);
                            pending.touch(now);
                        }
                        Some(Trigger::LocalRescan) => pending.full("the file system watcher lost track", now),
                        // The user asked: an error backoff doesn't hold these.
                        Some(Trigger::Full) => {
                            retry_at = None;
                            pending.forced = true;
                            pending.full("asked for", now);
                        }
                        Some(Trigger::Confirm(guard)) => {
                            retry_at = None;
                            pending.forced = true;
                            pending.approved = Some(guard);
                            pending.full("confirmed past a safety check", now);
                        }
                        Some(Trigger::RetryNow) => {
                            retry_at = None;
                            pending.forced = true;
                            pending.retry_now = true;
                            pending.full("retrying failed items", now);
                        }
                        Some(Trigger::Remote) => {
                            pending.remote = true;
                            pending.touch(now);
                        }
                        Some(Trigger::PushConnected) => {
                            push_up = true;
                            pending.remote = true;
                            pending.touch(now);
                        }
                        Some(Trigger::PushDisconnected) => {
                            push_up = false;
                            next_poll = now + o.poll_every;
                        }
                        // Check the server now: if it refuses the login
                        // too, the runner stops for it.
                        Some(Trigger::PushRefused(why)) => {
                            tracing::warn!("notify_push refused the login: {why}");
                            push_up = false;
                            next_poll = now;
                        }
                    }
                }
                () = sleep_until(run_at.unwrap_or(now).into()), if run_at.is_some() => {
                    immediate = false;
                    let mut job = std::mem::take(&mut stalled);
                    job.merge(std::mem::take(&mut pending), Instant::now());
                    // What the user asked for, kept for a retry of this run.
                    let asked = Asked {
                        approved: job.approved.clone(),
                        retry_now: job.retry_now,
                        forced: job.forced,
                    };
                    let kept_dirs = job.dirs.clone();
                    let kept_remote = job.remote;
                    let full = job.full.is_some();
                    let why = job.full.map_or_else(
                        || {
                            let mut parts = Vec::new();
                            if !job.dirs.is_empty() {
                                parts.push(format!("{} local folder(s) changed", job.dirs.len()));
                            }
                            if job.remote {
                                parts.push("the server changed".to_owned());
                            }
                            parts.join(", ")
                        },
                        str::to_owned,
                    );
                    emit(RunnerEvent::Started { full, why });
                    let opts = SyncOptions {
                        local_scope: if full { LocalScope::Full } else { LocalScope::Dirs(job.dirs) },
                        min_age: o.min_age,
                        case_sensitive,
                        adopt,
                        approved: job.approved.or_else(|| o.sync.approved.clone()),
                        retry_now: o.sync.retry_now || job.retry_now,
                        ..o.sync.clone()
                    };
                    let result = {
                        let _held = match &self.lock {
                            Some(lock) => Some(lock.lock().await),
                            None => None,
                        };
                        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                        let run = sync_once(&self.folder, self.remote, &opts, cancel, events.is_some().then_some(tx));
                        let forward = async {
                            while let Some(e) = rx.recv().await {
                                emit(RunnerEvent::Exec(e));
                            }
                        };
                        tokio::join!(run, forward).0
                    };
                    if cancel.is_cancelled() {
                        return RunEnd::Cancelled;
                    }
                    match result {
                        Ok(report) => {
                            failures = 0;
                            let whole = full
                                && !o.sync.dry_run
                                && report.outcome.as_ref().is_some_and(|o| o.stopped.is_none());
                            if adopt && whole {
                                adopt = false;
                                let cleared = self.folder.journal.write(vec![journal::Op::SetMeta {
                                    key: ADOPT_META.into(),
                                    value: None,
                                }]);
                                if let Err(e) = cleared.await {
                                    tracing::warn!("clearing the adoption mark: {e}");
                                }
                            }
                            if whole {
                                match crate::adopt::finish_placeholders(&self.folder.root, self.folder.journal).await {
                                    Ok(0) => {}
                                    Ok(n) => tracing::info!("removed {n} virtual-file placeholder(s)"),
                                    Err(e) => tracing::warn!("removing virtual-file placeholders: {e}"),
                                }
                            }
                            case_sensitive = Some(report.case_sensitive);
                            server_etag = Some(report.remote_etag.clone());
                            let stop = report.outcome.as_ref().and_then(|o| o.stopped.clone());
                            stops = if stop.is_some() { stops + 1 } else { 0 };
                            let wait = retry_delay(o, stops);
                            if report.stopped_by_guard() {
                                if let Some(g) = &report.plan.guard {
                                    emit(RunnerEvent::Guard(g.clone()));
                                }
                                // Nothing ran: what this run was to look at
                                // still needs a look.
                                stalled.full = stalled.full.or(job.full);
                                stalled.dirs.extend(kept_dirs);
                                stalled.remote |= kept_remote;
                                stalled.retry_now |= asked.retry_now;
                                stalled.touch(Instant::now());
                            } else {
                                if stop.is_some() {
                                    // Retried: what the user asked for still holds.
                                    asked.keep(&mut later);
                                }
                                self.follow_up(&report, wait, &mut later, &mut later_at, &mut retry_at);
                            }
                            emit(RunnerEvent::Finished(Box::new(report)));
                            match stop {
                                Some(e) if e.class == FailClass::Auth => {
                                    return RunEnd::NeedsLogin(e.message);
                                }
                                // Shown as "retrying", not as in sync.
                                Some(e) => emit(RunnerEvent::Failed { error: e.message, retry_in: wait }),
                                None => {}
                            }
                        }
                        Err(e) => {
                            if let Some(m) = auth_failure(&e) {
                                return RunEnd::NeedsLogin(m);
                            }
                            failures += 1;
                            let delay = retry_delay(o, failures);
                            emit(RunnerEvent::Failed { error: error_text(&e), retry_in: delay });
                            pending.full.get_or_insert("retrying after an error");
                            // The retry is what the user asked for, too: a
                            // confirmed guard, retrying failed paths now,
                            // running while held for power.
                            asked.keep(&mut pending);
                            pending.touch(Instant::now());
                            retry_at = Some(Instant::now() + delay);
                        }
                    }
                    // A run the user asked for while held: still held.
                    if let Some(why) = &held {
                        emit(RunnerEvent::Held { why: why.clone() });
                    }
                }
                () = sleep_until(retry_at.unwrap_or(now).into()), if retry_at.is_some() => {
                    retry_at = None;
                    immediate = true;
                }
                () = sleep_until(later_at.unwrap_or(now).into()), if later_at.is_some() => {
                    later_at = None;
                    pending.merge(std::mem::take(&mut later), Instant::now());
                    // It has waited already.
                    immediate = true;
                }
                () = sleep_until(next_poll.into()), if !push_up && poll.is_none() => {
                    next_poll = Instant::now() + o.poll_every;
                    let remote = self.remote;
                    poll = Some(Box::pin(async move {
                        tokio::time::timeout(POLL_TIMEOUT, remote.stat(&SyncPath::root())).await
                    }));
                }
                polled = async { poll.as_mut().expect("checked").as_mut().await }, if poll.is_some() => {
                    poll = None;
                    match polled {
                        Ok(Ok(root)) if server_etag.as_deref() != Some(root.etag.as_str()) => {
                            pending.remote = true;
                            pending.touch(Instant::now());
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) if e.class() == nc_api::ErrorClass::Auth => {
                            return RunEnd::NeedsLogin(e.to_string());
                        }
                        Ok(Err(e)) => tracing::debug!("polling the server: {e}"),
                        Err(_) => tracing::debug!("polling the server: no answer in time"),
                    }
                }
                () = sleep_until(next_scan.unwrap_or(now).into()), if next_scan.is_some() => {
                    next_scan = o.scan_without_watcher.map(|every| Instant::now() + every);
                    pending.full("no file system watcher: scanning for changes", Instant::now());
                }
                () = sleep_until(next_full.into()) => {
                    next_full = Instant::now() + o.full_every;
                    pending.full("periodic full sync", Instant::now());
                }
                () = sleep_until(next_system.into()) => {
                    next_system = Instant::now() + o.system_every;
                    for e in system.check() {
                        let why = match e {
                            platform::SystemEvent::Woke { .. } => "woke from sleep",
                            platform::SystemEvent::NetworkChanged => "the network changed",
                        };
                        tracing::info!("{why}: full sync");
                        // A network error's backoff no longer applies.
                        retry_at = None;
                        failures = 0;
                        pending.full(why, Instant::now());
                    }
                    let now_held = o.power.check().await;
                    if now_held != held {
                        match &now_held {
                            Some(why) => {
                                tracing::info!("holding syncs back: {why}");
                                emit(RunnerEvent::Held { why: why.clone() });
                            }
                            None => {
                                tracing::info!("power is back: syncing");
                                emit(RunnerEvent::Resumed);
                                // What waited has waited long enough.
                                immediate = true;
                            }
                        }
                        held = now_held;
                    }
                }
            }
        }
    }

    /// Schedule what a run left for later.
    /// Note what the run left for later in `later`, due at `later_at`. A
    /// stopped run also holds back every run until `retry_at`.
    fn follow_up(
        &self,
        report: &Report,
        stop_wait: Duration,
        later: &mut Pending,
        later_at: &mut Option<Instant>,
        retry_at: &mut Option<Instant>,
    ) {
        let now = Instant::now();
        let parent = |p: &SyncPath| p.parent().unwrap_or_else(SyncPath::root);
        let mut again: Option<Instant> = None;
        let mut soonest = |at: Instant| again = Some(again.map_or(at, |a: Instant| a.min(at)));
        let Some(outcome) = &report.outcome else {
            return;
        };
        // Paths whose op this run didn't try: held (too new, say), skipped
        // after another op failed, or not run.
        let mut untried: BTreeSet<&SyncPath> = BTreeSet::new();
        for (planned, status) in report.plan.ops.iter().zip(&outcome.status) {
            match status {
                // Something changed under the op: look again soon.
                OpStatus::Failed(e) if e.class == FailClass::Changed => {
                    later.dirs.insert(parent(op_path(&planned.op)));
                    later.remote = true;
                    soonest(now + self.opts.debounce);
                }
                OpStatus::Held | OpStatus::Skipped { .. } | OpStatus::NotRun => {
                    untried.insert(op_path(&planned.op));
                }
                _ => {}
            }
        }
        // Files too new to upload: when they have settled.
        for path in &report.unstable {
            later.dirs.insert(parent(path));
            soonest(now + self.opts.min_age + Duration::from_millis(100));
        }
        // Paths waiting for an error backoff: when the first one is due.
        // One due already was left out of this run (its folder wasn't
        // scanned), so the next run looks at once. Unless this run had an
        // op for it and didn't try it: what held it back brings it back
        // (the file settling, the op it waits for), or else the retry delay
        // does. Running at once would only hold it back again, run after
        // run.
        if let Ok(errors) = self.folder.journal.errors() {
            let wall = unix_now();
            let wait = |e: &journal::PathError| match u64::try_from(e.retry_at - wall) {
                Ok(secs) if secs > 0 => Duration::from_secs(secs),
                _ if untried.contains(&e.path) => self.opts.retry,
                _ => Duration::ZERO,
            };
            if let Some(wait) = errors.iter().map(wait).min() {
                for e in &errors {
                    later.dirs.insert(parent(&e.path));
                }
                later.remote = true;
                soonest(now + wait);
            }
        }
        if outcome.stopped.is_some() {
            // A fatal error: don't hammer the server. (Auth ends the runner.)
            later.full.get_or_insert("retrying after the run stopped");
            let at = now + stop_wait;
            soonest(at);
            *retry_at = Some(retry_at.map_or(at, |r| r.min(at)));
        }
        if let Some(at) = again {
            later.touch(now);
            *later_at = Some(later_at.map_or(at, |l| l.min(at)));
        }
    }
}

/// What a poll of the server got.
type PollResult = Result<Result<RemoteItem, nc_api::Error>, tokio::time::error::Elapsed>;

fn retry_delay(o: &RunnerOptions, failures: u32) -> Duration {
    o.retry
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(o.max_retry)
}

/// The server's message, if `e` is the server refusing the login.
fn auth_failure(e: &SyncError) -> Option<String> {
    match e {
        SyncError::Discovery(crate::discovery::DiscoveryError::Remote(r))
            if r.class() == nc_api::ErrorClass::Auth =>
        {
            Some(r.to_string())
        }
        _ => None,
    }
}

fn error_text(e: &SyncError) -> String {
    if let SyncError::Discovery(crate::discovery::DiscoveryError::Remote(r)) = e
        && r.is_maintenance()
    {
        return "the server is in maintenance mode".into();
    }
    let mut s = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(inner) = source {
        s.push_str(": ");
        s.push_str(&inner.to_string());
        source = inner.source();
    }
    s
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}
