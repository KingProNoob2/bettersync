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
//! - **Server changes** come from notify_push. Without it (not installed, or
//!   disconnected), the runner polls the server folder's ETag every
//!   [`RunnerOptions::poll_every`].
//! - **Follow-ups:** files too new to upload, ops that found something
//!   changed, and paths waiting for an error backoff each get another run
//!   when they're due. A run that couldn't start (the server is unreachable)
//!   is retried with a growing delay.
//!
//! Idle, the runner wakes only for its timers: the system check once a
//! minute, and the poll when notify_push isn't connected.

use std::collections::BTreeSet;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sync_path::SyncPath;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::sleep_until;
use tokio_util::sync::CancellationToken;

use crate::exec::{Event, FailClass, OpStatus};
use crate::reconcile::Guard;
use crate::remote::Remote;
use crate::sync::{Folder, LocalScope, Report, SyncError, SyncOptions, op_path, sync_once};
use crate::watch::Trigger;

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
    /// How often to look for a wake from sleep or a network change.
    pub system_every: Duration,
    /// First delay before retrying a run that couldn't start; it doubles up
    /// to `max_retry`.
    pub retry: Duration,
    /// Longest delay between retries.
    pub max_retry: Duration,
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
            system_every: Duration::from_secs(60),
            retry: Duration::from_secs(15),
            max_retry: Duration::from_secs(600),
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
    /// Progress of the running run's ops.
    Exec(Event),
}

/// What the next run has to look at.
#[derive(Debug, Default)]
struct Pending {
    full: Option<&'static str>,
    /// Go past a safety guard ([`Trigger::Confirm`]).
    confirm: bool,
    /// Retry failed paths now ([`Trigger::RetryNow`]).
    retry_now: bool,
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
        self.confirm |= other.confirm;
        self.retry_now |= other.retry_now;
        self.dirs.extend(other.dirs);
        self.remote |= other.remote;
        self.touch(now);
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
    /// applies to the first run that succeeds only. `push` says whether
    /// notify_push is expected (a [`PushWatcher`](crate::watch::PushWatcher)
    /// is running); until it sends [`Trigger::PushConnected`] the server is
    /// polled.
    pub async fn run(
        &self,
        mut triggers: UnboundedReceiver<Trigger>,
        events: Option<UnboundedSender<RunnerEvent>>,
        cancel: &CancellationToken,
    ) {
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
        let mut next_poll = now + o.poll_every;
        let mut next_system = now + o.system_every;
        // A run that failed as a whole (or stopped): no run before this,
        // unless the user asks for one.
        let mut retry_at: Option<Instant> = None;
        // Follow-ups due later (settling files, paths in an error backoff).
        // They wait on their own, so new triggers still run as usual.
        let mut later = Pending::default();
        let mut later_at: Option<Instant> = None;
        let mut failures = 0u32;
        // Startup runs at once; later runs wait for the triggers to settle.
        let mut immediate = true;
        let mut adopt = o.sync.adopt;

        loop {
            let run_at = (!pending.is_empty() && retry_at.is_none()).then(|| {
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
                () = cancel.cancelled() => return,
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
                            pending.full("asked for", now);
                        }
                        Some(Trigger::Confirm) => {
                            retry_at = None;
                            pending.confirm = true;
                            pending.full("confirmed past a safety check", now);
                        }
                        Some(Trigger::RetryNow) => {
                            retry_at = None;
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
                    }
                }
                () = sleep_until(run_at.unwrap_or(now).into()), if run_at.is_some() => {
                    immediate = false;
                    let job = std::mem::take(&mut pending);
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
                        confirmed: o.sync.confirmed || job.confirm,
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
                        return;
                    }
                    match result {
                        Ok(report) => {
                            failures = 0;
                            adopt = false;
                            case_sensitive = Some(report.case_sensitive);
                            server_etag = Some(report.remote_etag.clone());
                            if report.stopped_by_guard() {
                                if let Some(g) = &report.plan.guard {
                                    emit(RunnerEvent::Guard(g.clone()));
                                }
                            } else {
                                self.follow_up(&report, &mut later, &mut later_at, &mut retry_at);
                            }
                            emit(RunnerEvent::Finished(Box::new(report)));
                        }
                        Err(e) => {
                            failures += 1;
                            let delay = retry_delay(o, failures);
                            emit(RunnerEvent::Failed { error: error_text(&e), retry_in: delay });
                            pending.full.get_or_insert("retrying after an error");
                            pending.touch(Instant::now());
                            retry_at = Some(Instant::now() + delay);
                        }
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
                () = sleep_until(next_poll.into()), if !push_up => {
                    next_poll = Instant::now() + o.poll_every;
                    match self.remote.stat(&SyncPath::root()).await {
                        Ok(root) if server_etag.as_deref() != Some(root.etag.as_str()) => {
                            pending.remote = true;
                            pending.touch(Instant::now());
                        }
                        Ok(_) => {}
                        Err(e) => tracing::debug!("polling the server: {e}"),
                    }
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
        for (planned, status) in report.plan.ops.iter().zip(&outcome.status) {
            match status {
                // Something changed under the op: look again soon.
                OpStatus::Failed(e) if e.class == FailClass::Changed => {
                    later.dirs.insert(parent(op_path(&planned.op)));
                    later.remote = true;
                    soonest(now + self.opts.debounce);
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
        if let Ok(errors) = self.folder.journal.errors() {
            let wall = unix_now();
            if let Some(due) = errors.iter().map(|e| e.retry_at).min() {
                let wait = Duration::from_secs(u64::try_from(due - wall).unwrap_or(0));
                for e in &errors {
                    later.dirs.insert(parent(&e.path));
                }
                later.remote = true;
                soonest(now + wait);
            }
        }
        if outcome.stopped.is_some() {
            // Auth or a fatal error: don't hammer the server.
            later.full.get_or_insert("retrying after the run stopped");
            let at = now + self.opts.retry;
            soonest(at);
            *retry_at = Some(retry_at.map_or(at, |r| r.min(at)));
        }
        if let Some(at) = again {
            later.touch(now);
            *later_at = Some(later_at.map_or(at, |l| l.min(at)));
        }
    }
}

fn retry_delay(o: &RunnerOptions, failures: u32) -> Duration {
    o.retry
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(o.max_retry)
}

fn error_text(e: &SyncError) -> String {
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
