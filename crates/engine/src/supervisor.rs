//! Every configured folder kept in sync, behind an [`EngineHandle`]: the
//! one object the desktop app talks to.
//!
//! The engine runs on its own tokio runtime. Each folder gets a task that
//! opens its journal, connects (through a [`Backend`]), watches the local
//! folder and runs a [`FolderRunner`]. What the folders are doing is kept in
//! an [`EngineStatus`] snapshot, published on a `watch` channel whenever it
//! changes (transfer progress at most ten times a second). Things worth a
//! notification go out as [`EngineEvent`]s.
//!
//! The handle's methods return futures that work on any executor (GPUI's
//! included): the work runs on the engine's runtime and the answer comes
//! back over a oneshot channel. Changes to folders and accounts are saved
//! to `config.toml` at once, to the file as it is then (`bsync` writes it
//! too). Each running folder holds its [`FolderLock`], so `bsync` doesn't
//! sync it at the same time.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use journal::{ConflictRecord, Journal, PathError, Selection};
use sync_path::SyncPath;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{broadcast, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::backend::{Backend, ConnectError, DavBackend};
use crate::config::{Account, Config, ConfigError, FolderConfig};
use crate::conflicts::{self, Resolution, Resolved};
use crate::exec::{Event, FailClass, OpStatus, PlannedTransfer};
use crate::ignore::IgnoreRules;
use crate::local_folder::{self, FolderLock};
use crate::reconcile::{Guard, Op};
use crate::runner::{ADOPT_META, FolderRunner, RunEnd, RunnerEvent, RunnerOptions};
use crate::selective::{self, ExcludeCheck, LocalCopy, Subfolder};
use crate::sync::{Folder, Report, op_path};
use crate::watch::{LocalWatcher, Trigger};

/// How many recent activity entries the status keeps.
pub const ACTIVITY_KEPT: usize = 100;

/// How many of a folder's running transfers the status lists
/// ([`FolderStatus::transfers_total`] counts them all).
pub const TRANSFERS_SHOWN: usize = 10;

/// Transfers start, move and finish many times a second in a large sync:
/// the status they change goes out at most this often, so a UI following
/// it isn't woken for every file.
const TRANSFERS_PUBLISHED_EVERY: Duration = Duration::from_millis(100);

/// Where the engine keeps things.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// `config.toml`.
    pub config_file: PathBuf,
    /// Journals go in `<data_dir>/journals/<folder id>.db`, staged conflict
    /// versions in `<data_dir>/conflicts/<folder id>/`.
    pub data_dir: PathBuf,
    /// Extra ignore patterns for every folder (sync-exclude.lst format),
    /// read when a folder starts, if the file exists.
    pub ignore_file: Option<PathBuf>,
    /// Timing and settings of each folder's runner.
    pub runner: RunnerOptions,
    /// BetterSync's other folders (logs, cache). Like `data_dir`, no
    /// synced folder may be inside or around them, nor hold the config.
    pub own_dirs: Vec<PathBuf>,
    /// Leave symbolic links out of [`FolderStatus::not_synced`]. They still
    /// aren't synced or followed, and still keep their folder from being
    /// deleted. Changed later with [`EngineHandle::set_hide_symlinks`].
    pub hide_symlinks: bool,
}

impl EngineOptions {
    /// The defaults for these locations.
    pub fn new(config_file: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            config_file,
            data_dir,
            ignore_file: None,
            runner: RunnerOptions::default(),
            own_dirs: Vec::new(),
            hide_symlinks: false,
        }
    }

    /// BetterSync's own folders and files.
    fn own_paths(&self) -> Vec<PathBuf> {
        let mut own = vec![self.data_dir.clone(), self.config_file.clone()];
        own.extend(self.ignore_file.iter().cloned());
        own.extend(self.own_dirs.iter().cloned());
        own
    }

    fn journal_file(&self, folder: &str) -> PathBuf {
        self.data_dir.join("journals").join(format!("{folder}.db"))
    }

    fn stage_dir(&self, folder: &str) -> PathBuf {
        self.data_dir.join("conflicts").join(folder)
    }
}

/// Errors from engine commands, worded for the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// The engine has shut down.
    #[error("the sync engine has stopped")]
    Stopped,
    /// No folder or account with that id.
    #[error("no such {0}")]
    NotFound(&'static str),
    /// The folder isn't connected to its server yet.
    #[error("not connected to the server yet; try again in a moment")]
    NotConnected,
    /// It didn't work.
    #[error("{0}")]
    Failed(String),
}

fn failed(e: impl std::fmt::Display) -> EngineError {
    EngineError::Failed(e.to_string())
}

impl From<ConfigError> for EngineError {
    fn from(e: ConfigError) -> Self {
        match &e {
            ConfigError::Io { source, .. } => failed(format!("{e}: {source}")),
            ConfigError::Parse { .. } => failed(e),
        }
    }
}

// ---- Status -----------------------------------------------------------------

/// Everything the UI shows, as of now.
#[derive(Debug, Clone, Default)]
pub struct EngineStatus {
    /// Configured accounts.
    pub accounts: Vec<AccountStatus>,
    /// Configured folders, in config order.
    pub folders: Vec<FolderStatus>,
    /// Recent activity, newest first. Shared between statuses until it
    /// changes.
    pub activity: Arc<VecDeque<Activity>>,
    /// A problem with the engine as a whole (an unreadable config).
    pub problem: Option<String>,
    /// Changes whenever something other than the running transfers does.
    /// A view that doesn't show transfers can skip a status with the
    /// revision it last saw.
    pub revision: u64,
}

/// One account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountStatus {
    /// Its id.
    pub id: String,
    /// Server root URL.
    pub server: String,
    /// User id.
    pub user_id: String,
    /// Shown name.
    pub display_name: String,
    /// The app password was refused or is missing: log in again.
    pub needs_login: bool,
}

/// One folder.
#[derive(Debug, Clone)]
pub struct FolderStatus {
    /// Its id.
    pub id: String,
    /// Its account's id.
    pub account_id: String,
    /// The local folder.
    pub local_path: PathBuf,
    /// The server folder.
    pub remote_path: String,
    /// What it's doing.
    pub state: SyncState,
    /// When a run last finished (Unix seconds).
    pub last_synced: Option<i64>,
    /// How many runs have started since the folder did. A UI can tell from
    /// it when a run it asked for ([`EngineHandle::sync_now`],
    /// [`EngineHandle::confirm`], …) has begun.
    pub runs_started: u64,
    /// Conflicts waiting for the user.
    pub conflicts: usize,
    /// Paths that failed and are retried later.
    pub errors: usize,
    /// Of those, uploads that failed because the user's storage on the
    /// server is full.
    pub server_full: usize,
    /// Of those, downloads that failed because the disk here is full.
    pub disk_full: usize,
    /// New large server folders waiting for the user to include them.
    pub waiting: usize,
    /// Those folders, by path.
    pub waiting_folders: Vec<WaitingFolder>,
    /// A safety check stopped the last run; nothing was changed. The user
    /// confirms with [`EngineHandle::confirm`].
    pub guard: Option<Guard>,
    /// Transfers running now, those moving first, at most
    /// [`TRANSFERS_SHOWN`] of them.
    pub transfers: Vec<Transfer>,
    /// How many transfers are running in all.
    pub transfers_total: usize,
    /// Items that aren't synced until something about them changes (a
    /// name, a permission, a clash), at most [`NOT_SYNCED_SHOWN`] of them.
    /// Unlike errors, nothing here is retried. Shared between statuses
    /// until it changes.
    pub not_synced: Arc<[NotSynced]>,
    /// How many there are in all.
    pub not_synced_total: usize,
    /// Of those, how many are symbolic links (none while they're hidden:
    /// [`EngineHandle::set_hide_symlinks`]).
    pub not_synced_symlinks: usize,
    /// Something that doesn't stop syncing but makes it slower to notice
    /// changes: the file system watcher couldn't start, notify_push
    /// refused the login.
    pub warning: Option<String>,
}

/// A new large server folder waiting for the user: download it with
/// [`EngineHandle::include`] (all of a folder's with
/// [`EngineHandle::include_waiting`]), or leave it out with
/// [`EngineHandle::exclude`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingFolder {
    /// The folder, in the synced folder.
    pub path: SyncPath,
    /// Its size when it was found, if known.
    pub size: Option<u64>,
}

/// How many [`FolderStatus::not_synced`] entries are published.
pub const NOT_SYNCED_SHOWN: usize = 200;

/// The running transfers to list, those moving first: the ones with bytes
/// sent, then the ones about to send, then the files batched together (they
/// move all at once, when the server answers). In plan order within each,
/// at most [`TRANSFERS_SHOWN`].
fn transfers_shown(running: &BTreeMap<usize, Transfer>) -> Vec<Transfer> {
    let mut list: Vec<&Transfer> = running.values().collect();
    // Stable: plan order stays within each kind.
    list.sort_by_key(|t| (t.batched, t.done == 0));
    list.into_iter().take(TRANSFERS_SHOWN).cloned().collect()
}

/// An item that isn't synced, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotSynced {
    /// Where, as the user sees it (`/dir/name`).
    pub path: String,
    /// Whether it's only local, only on the server, or both.
    pub side: NotSyncedSide,
    /// Why, for the user.
    pub why: String,
}

/// Where a [`NotSynced`] item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotSyncedSide {
    /// On this computer.
    Local,
    /// On the server.
    Server,
    /// On both, or it's about the pair (a clash, a permission).
    Both,
}

/// The scanner's and the server's not-synced items, kept between runs
/// that only look at part of the folder.
#[derive(Debug, Default, Clone)]
struct NotSyncedParts {
    /// From the reconciler. A run only sees the problems where it looked.
    plan: Vec<PlanProblem>,
    /// From the scanner, with the path that places them, and whether it's
    /// a symbolic link.
    local: Vec<(SyncPath, NotSynced, bool)>,
    /// From server listings, with the directory listing them.
    remote: Vec<(SyncPath, NotSynced)>,
}

/// A reconciler problem, with where it is on each side.
#[derive(Debug, Clone)]
struct PlanProblem {
    path: SyncPath,
    local: Option<SyncPath>,
    remote: Option<SyncPath>,
    shown: NotSynced,
}

impl NotSyncedParts {
    fn update(&mut self, report: &Report) {
        // A scan replaces what it found under the folders it scanned.
        let scanned = |p: &SyncPath| {
            report
                .scanned_roots
                .iter()
                .any(|r| r == p || r.is_ancestor_of(p))
        };
        let listed = |p: &SyncPath| {
            p.parent()
                .is_some_and(|dir| report.listed_dirs.contains(&dir))
        };
        // The reconciler's problems: a run replaces those it could see, on
        // a side it looked at. (A targeted run, or a server folder that
        // didn't change, doesn't see the others again.)
        let new: Vec<PlanProblem> = report
            .plan
            .problems
            .iter()
            .map(|p| PlanProblem {
                path: p.path.clone(),
                local: p.local.clone(),
                remote: p.remote.clone(),
                shown: NotSynced {
                    path: p.path.to_string(),
                    side: match (&p.local, &p.remote) {
                        (Some(_), None) => NotSyncedSide::Local,
                        (None, Some(_)) => NotSyncedSide::Server,
                        _ => NotSyncedSide::Both,
                    },
                    why: p.kind.to_string(),
                },
            })
            .collect();
        self.plan.retain(|old| {
            let seen = old.local.as_ref().is_some_and(&scanned)
                || old.remote.as_ref().is_some_and(&listed);
            !seen && !new.iter().any(|n| n.path == old.path)
        });
        self.plan.extend(new);
        self.plan.sort_by(|a, b| a.path.cmp(&b.path));
        self.local.retain(|(p, ..)| !scanned(p));
        self.local.extend(report.local_problems.iter().map(|p| {
            (
                p.path().clone(),
                NotSynced {
                    path: p.shown_path(),
                    side: NotSyncedSide::Local,
                    why: p.describe(),
                },
                matches!(p, crate::local::Problem::Symlink { .. }),
            )
        }));
        // A listing replaces what it found in that directory.
        self.remote
            .retain(|(dir, _)| !report.listed_dirs.contains(dir));
        self.remote
            .extend(report.remote_unusable.iter().map(|(dir, u)| {
                (
                    dir.clone(),
                    NotSynced {
                        path: u
                            .path
                            .as_ref()
                            .map_or_else(|| format!("/{}", u.server_path), ToString::to_string),
                        side: NotSyncedSide::Server,
                        why: u.why.clone(),
                    },
                )
            }));
    }

    fn apply(&self, status: &mut FolderStatus, hide_symlinks: bool) {
        let local = self
            .local
            .iter()
            .filter(|(.., link)| !(hide_symlinks && *link));
        let symlinks = if hide_symlinks {
            0
        } else {
            self.local.iter().filter(|(.., link)| *link).count()
        };
        status.not_synced_total = self.plan.len() + local.clone().count() + self.remote.len();
        status.not_synced_symlinks = symlinks;
        status.not_synced = self
            .plan
            .iter()
            .map(|p| &p.shown)
            .chain(local.map(|(_, n, _)| n))
            .chain(self.remote.iter().map(|(_, n)| n))
            .take(NOT_SYNCED_SHOWN)
            .cloned()
            .collect::<Vec<_>>()
            .into();
    }
}

/// What a folder is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncState {
    /// Opening its journal and connecting.
    Starting,
    /// In sync, waiting for changes.
    Idle,
    /// A run is going on.
    Syncing,
    /// Paused by the user.
    Paused,
    /// Held back to save power ("the battery is low"); goes on by itself.
    Held(String),
    /// The last attempt failed (often: no network); it's tried again.
    Retrying(String),
    /// The account needs to log in again.
    NeedsLogin(String),
    /// Something the user has to fix; nothing is tried until then.
    Error(String),
}

/// A file being transferred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    /// The file.
    pub path: SyncPath,
    /// An upload (else a download).
    pub upload: bool,
    /// Bytes done.
    pub done: u64,
    /// Bytes in all.
    pub total: u64,
    /// Sent with other small files in one request: `done` stays 0 until
    /// the server answers for the whole batch.
    pub batched: bool,
}

/// Something that happened to a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    /// The folder's id.
    pub folder: String,
    /// The item.
    pub path: SyncPath,
    /// What happened.
    pub what: ActivityKind,
    /// When (Unix seconds).
    pub at: i64,
}

/// What happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityKind {
    /// Sent to the server.
    Uploaded,
    /// Fetched from the server.
    Downloaded,
    /// Moved to the trash here.
    DeletedHere,
    /// Deleted on the server (it's in the server's trash bin).
    DeletedOnServer,
    /// Moved or renamed here, to this path.
    MovedHere(SyncPath),
    /// Moved or renamed on the server, to this path.
    MovedOnServer(SyncPath),
    /// A folder was created here.
    FolderCreatedHere,
    /// A folder was created on the server.
    FolderCreatedOnServer,
    /// It failed; it's tried again later.
    Failed(String),
}

/// The whole picture in one word, for the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overall {
    /// Nothing is set up.
    NoFolders,
    /// Everything is in sync.
    Synced,
    /// Something is being synced.
    Syncing,
    /// Every folder is paused.
    Paused,
    /// No connection to the server; tried again.
    Offline,
    /// Conflicts wait for the user.
    Conflict,
    /// Something needs the user: a login, a safety check, a missing folder.
    Error,
}

impl EngineStatus {
    /// The tray icon's state. What needs the user comes first.
    pub fn overall(&self) -> Overall {
        if self.problem.is_some() {
            return Overall::Error;
        }
        if self.folders.is_empty() {
            return Overall::NoFolders;
        }
        let any = |f: &dyn Fn(&FolderStatus) -> bool| self.folders.iter().any(f);
        if any(&|f| {
            f.guard.is_some() || matches!(f.state, SyncState::Error(_) | SyncState::NeedsLogin(_))
        }) {
            Overall::Error
        } else if any(&|f| f.conflicts > 0) {
            Overall::Conflict
        } else if any(&|f| matches!(f.state, SyncState::Syncing | SyncState::Starting)) {
            Overall::Syncing
        } else if any(&|f| matches!(f.state, SyncState::Retrying(_))) {
            Overall::Offline
        } else if self
            .folders
            .iter()
            .all(|f| matches!(f.state, SyncState::Paused | SyncState::Held(_)))
        {
            Overall::Paused
        } else {
            Overall::Synced
        }
    }

    /// A folder by id.
    pub fn folder(&self, id: &str) -> Option<&FolderStatus> {
        self.folders.iter().find(|f| f.id == id)
    }
}

/// Things worth telling the user about (an OS notification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    /// A run found conflicts that weren't there before. One event per run,
    /// not per file.
    NewConflicts {
        /// The folder's id.
        folder: String,
        /// The new ones.
        paths: Vec<SyncPath>,
    },
    /// A safety check stopped a run.
    Guard {
        /// The folder's id.
        folder: String,
        /// Which check.
        guard: Guard,
    },
    /// An account has to log in again.
    NeedsLogin {
        /// The account's id.
        account: String,
    },
    /// A run found new large server folders; they wait for the user
    /// ([`FolderStatus::waiting_folders`]).
    NewLargeFolders {
        /// The folder's id.
        folder: String,
        /// The new ones, with their sizes.
        folders: Vec<WaitingFolder>,
    },
}

// ---- The handle -------------------------------------------------------------

/// The engine, for the UI. Cheap to clone.
pub struct EngineHandle<B: Backend = DavBackend> {
    shared: Arc<Shared<B>>,
    /// Owns the runtime when [`start`](Self::start) made one; dropped with
    /// the last handle.
    _runtime: Option<Arc<tokio::runtime::Runtime>>,
}

impl<B: Backend> Clone for EngineHandle<B> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            _runtime: self._runtime.clone(),
        }
    }
}

impl<B: Backend> std::fmt::Debug for EngineHandle<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineHandle").finish_non_exhaustive()
    }
}

/// A folder to add.
#[derive(Debug, Clone)]
pub struct NewFolder {
    /// The account.
    pub account_id: String,
    /// The local folder (absolute). Created if missing.
    pub local_path: PathBuf,
    /// The server folder (`/` for all files). Created if missing.
    pub remote_path: String,
    /// The local folder already has the files: take it over without
    /// downloading them again (from the official client's journal if it
    /// has one, else by size and modification time).
    pub adopt: bool,
    /// Server folders (relative to `remote_path`) to leave out from the
    /// start, so they are never downloaded.
    pub exclude: Vec<SyncPath>,
}

impl<B: Backend> EngineHandle<B> {
    /// Start the engine on a runtime of its own (two worker threads), and
    /// every folder in the config.
    pub fn start(backend: B, opts: EngineOptions) -> std::io::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("bettersync-engine")
            .enable_all()
            .build()?;
        let rt = Arc::new(rt);
        let mut handle = Self::start_on(rt.handle().clone(), backend, opts);
        handle._runtime = Some(rt);
        Ok(handle)
    }

    /// Start the engine on an existing runtime (tests, or a host that has
    /// one).
    pub fn start_on(rt: tokio::runtime::Handle, backend: B, opts: EngineOptions) -> Self {
        let (status, _) = watch::channel(Arc::new(EngineStatus::default()));
        let (events, _) = broadcast::channel(64);
        let shared = Arc::new(Shared {
            backend,
            hide_symlinks: opts.hide_symlinks.into(),
            opts,
            rt,
            status,
            events,
            cancel: CancellationToken::new(),
            state: Mutex::new(State::default()),
            adding: tokio::sync::Mutex::new(()),
            transfers_changed: Arc::default(),
        });
        shared.rt.spawn(publish_transfers(
            Arc::downgrade(&shared),
            shared.transfers_changed.clone(),
            shared.cancel.clone(),
        ));
        shared.load();
        Self {
            shared,
            _runtime: None,
        }
    }

    /// The status, as it changes.
    pub fn status(&self) -> watch::Receiver<Arc<EngineStatus>> {
        self.shared.status.subscribe()
    }

    /// The status now.
    pub fn status_now(&self) -> Arc<EngineStatus> {
        self.shared.status.borrow().clone()
    }

    /// Events worth a notification.
    pub fn events(&self) -> broadcast::Receiver<EngineEvent> {
        self.shared.events.subscribe()
    }

    /// The backend.
    pub fn backend(&self) -> &B {
        &self.shared.backend
    }

    /// The config as it is now.
    pub fn config(&self) -> Config {
        self.shared.lock().config.clone()
    }

    /// Run `f` on the engine's runtime (network calls need tokio) and
    /// await its result from any executor.
    pub fn spawn<T, F>(&self, f: F) -> impl Future<Output = Result<T, EngineError>> + use<T, F, B>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        self.shared.rt.spawn(async move {
            let _ = tx.send(f.await);
        });
        async move { rx.await.map_err(|_| EngineError::Stopped) }
    }

    fn call<T, F, Fut>(
        &self,
        f: F,
    ) -> impl Future<Output = Result<T, EngineError>> + use<T, F, Fut, B>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Shared<B>>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, EngineError>> + Send + 'static,
    {
        let shared = self.shared.clone();
        let done = self.spawn(async move { f(shared).await });
        async move { done.await? }
    }

    /// Sync `folder` (every folder for `None`) now, looking at everything.
    pub fn sync_now(&self, folder: Option<&str>) {
        self.shared.trigger(folder, Trigger::Full);
    }

    /// Go past the safety check that stopped `folder`'s last run, as shown
    /// in its status. If the next run would delete more, it stops again.
    pub fn confirm(&self, folder: &str) {
        let guard = self
            .shared
            .lock()
            .folders
            .get(folder)
            .and_then(|slot| slot.status.guard.clone());
        if let Some(guard) = guard {
            self.shared.trigger(Some(folder), Trigger::Confirm(guard));
        }
    }

    /// Trust `account`'s server certificate with fingerprint `fp` although
    /// the system doesn't (a self-signed one, for example), save that, and
    /// sync the account's folders again. See [`nc_api::trust_certificate`].
    pub fn trust_certificate(
        &self,
        account: String,
        fp: nc_api::Fingerprint,
    ) -> impl Future<Output = Result<(), EngineError>> + use<B> {
        self.call(move |s| async move { s.trust_certificate(&account, fp) })
    }

    /// Retry `folder`'s failed paths now.
    pub fn retry_now(&self, folder: &str) {
        self.shared.trigger(Some(folder), Trigger::RetryNow);
    }

    /// Leave symbolic links out of what can't be synced, or list them again
    /// ([`EngineOptions::hide_symlinks`]). Applies at once, to every folder.
    pub fn set_hide_symlinks(&self, hide: bool) {
        self.shared
            .hide_symlinks
            .store(hide, std::sync::atomic::Ordering::Relaxed);
        let mut state = self.shared.lock();
        for slot in state.folders.values_mut() {
            slot.not_synced.apply(&mut slot.status, hide);
        }
        self.shared.publish_locked(&mut state);
    }

    /// Pause or resume `folder` (every folder for `None`). Saved in the
    /// config, so it lasts across restarts.
    pub fn set_paused(
        &self,
        folder: Option<String>,
        paused: bool,
    ) -> impl Future<Output = Result<(), EngineError>> + use<B> {
        self.call(move |s| async move { s.set_paused(folder.as_deref(), paused) })
    }

    /// Add `account` (or update it, after logging in again) with its app
    /// password, and start its folders.
    pub fn add_account(
        &self,
        account: Account,
        app_password: String,
    ) -> impl Future<Output = Result<(), EngineError>> + use<B> {
        self.call(move |s| async move { s.add_account(account, app_password).await })
    }

    /// Stop and forget an account and its folders. The local files stay;
    /// the folders' journals are deleted. `revoke` revokes the app password
    /// on the server first (a failure there is ignored).
    pub fn remove_account<F>(
        &self,
        account: String,
        revoke: F,
    ) -> impl Future<Output = Result<(), EngineError>> + use<F, B>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.call(move |s| async move {
            revoke.await;
            s.remove_account(&account).await
        })
    }

    /// Whether `path` can be a sync folder: not the home folder or a whole
    /// disk, not around BetterSync's own files, not inside or around a
    /// synced folder (see [`local_folder::check`]). [`Self::add_folder`]
    /// checks the same; this lets a UI say so before the user goes on.
    /// Returns the folder's canonical path.
    pub fn check_local_folder(
        &self,
        path: PathBuf,
    ) -> impl Future<Output = Result<PathBuf, EngineError>> + use<B> {
        self.call(move |s| async move { s.check_folder(&path).await })
    }

    /// Add a folder and start syncing it. Returns its id.
    pub fn add_folder(
        &self,
        folder: NewFolder,
    ) -> impl Future<Output = Result<String, EngineError>> + use<B> {
        self.call(move |s| async move { s.add_folder(folder).await })
    }

    /// Stop syncing a folder and forget it. Its files stay where they are,
    /// on both sides; its journal is deleted.
    pub fn remove_folder(
        &self,
        folder: String,
    ) -> impl Future<Output = Result<(), EngineError>> + use<B> {
        self.call(move |s| async move { s.remove_folder(&folder).await })
    }

    /// `folder`'s conflicts, as its last run recorded them.
    pub fn conflicts(
        &self,
        folder: String,
    ) -> impl Future<Output = Result<Vec<ConflictRecord>, EngineError>> + use<B> {
        self.call(move |s| async move { s.read_journal(&folder, Journal::conflicts).await })
    }

    /// Settle a conflict; a run carries it out at once.
    pub fn resolve(
        &self,
        folder: String,
        path: SyncPath,
        choice: Resolution,
    ) -> impl Future<Output = Result<Resolved, EngineError>> + use<B> {
        self.call(move |s| async move { s.resolve(&folder, &path, choice).await })
    }

    /// `folder`'s failed paths.
    pub fn errors(
        &self,
        folder: String,
    ) -> impl Future<Output = Result<Vec<PathError>, EngineError>> + use<B> {
        self.call(move |s| async move { s.read_journal(&folder, Journal::errors).await })
    }

    /// The server folders inside `dir` of `folder`, with sizes and whether
    /// they are synced.
    pub fn subfolders(
        &self,
        folder: String,
        dir: SyncPath,
    ) -> impl Future<Output = Result<Vec<Subfolder>, EngineError>> + use<B> {
        self.call(move |s| async move {
            let (local, remote) = s.connected(&folder)?;
            selective::subfolders(&remote, &local.journal, &dir)
                .await
                .map_err(failed)
        })
    }

    /// The server folders inside `dir` of `remote_path` for `account`,
    /// before a folder syncs it: for choosing what to leave out. Empty if
    /// `remote_path` isn't on the server yet.
    pub fn browse(
        &self,
        account: String,
        remote_path: String,
        dir: SyncPath,
    ) -> impl Future<Output = Result<Vec<Subfolder>, EngineError>> + use<B> {
        self.call(move |s| async move {
            let account = s
                .lock()
                .config
                .account(&account)
                .ok_or(EngineError::NotFound("account"))?
                .clone();
            let folder = FolderConfig {
                id: String::new(),
                local_path: PathBuf::new(),
                remote_path,
                paused: false,
            };
            let (tx, _rx) = unbounded_channel();
            let remote = match s.backend.connect(&account, &folder, false, tx).await {
                Ok(c) => c.remote,
                Err(ConnectError::Missing(_)) => return Ok(Vec::new()),
                Err(e) => return Err(failed(e)),
            };
            selective::server_folders(&remote, &dir)
                .await
                .map_err(failed)
        })
    }

    /// What excluding `path` would do to its local copy.
    pub fn check_exclude(
        &self,
        folder: String,
        path: SyncPath,
    ) -> impl Future<Output = Result<ExcludeCheck, EngineError>> + use<B> {
        self.call(move |s| async move {
            let local = s.local(&folder)?;
            tokio::task::spawn_blocking(move || {
                selective::check_exclude(&local.root, &local.journal, &local.rules, &path)
            })
            .await
            .map_err(failed)?
            .map_err(failed)
        })
    }

    /// Stop syncing `path` of `folder`. With `trash_local`, its local copy
    /// goes to the trash unless something in it isn't synced; otherwise it
    /// stays. The local copy is checked ([`check_exclude`](Self::check_exclude))
    /// once no sync runs, right before it is left out, so a change made
    /// while waiting for a sync keeps it. Returns that check (the default
    /// without `trash_local`); the copy was trashed when it has
    /// `local_exists` and no `unsynced`.
    pub fn exclude(
        &self,
        folder: String,
        path: SyncPath,
        trash_local: bool,
    ) -> impl Future<Output = Result<ExcludeCheck, EngineError>> + use<B> {
        self.call(move |s| async move {
            let local = s.local(&folder)?;
            let check = {
                let _run = local.lock.lock().await;
                let check = if trash_local {
                    let l = local.clone();
                    let p = path.clone();
                    tokio::task::spawn_blocking(move || {
                        selective::check_exclude(&l.root, &l.journal, &l.rules, &p)
                    })
                    .await
                    .map_err(failed)?
                    .map_err(failed)?
                } else {
                    ExcludeCheck::default()
                };
                let copy = if check.local_exists && check.unsynced.is_empty() {
                    LocalCopy::Trash(s.opts.runner.sync.exec.trash.clone())
                } else {
                    LocalCopy::Keep
                };
                selective::exclude(&local.root, &local.journal, &path, copy)
                    .await
                    .map_err(failed)?;
                check
            };
            s.recount(&folder, &local.journal);
            s.trigger(Some(&folder), Trigger::Full);
            Ok(check)
        })
    }

    /// Sync `path` of `folder` again (or a new large folder waiting).
    pub fn include(
        &self,
        folder: String,
        path: SyncPath,
    ) -> impl Future<Output = Result<(), EngineError>> + use<B> {
        self.call(move |s| async move {
            let local = s.local(&folder)?;
            {
                let _run = local.lock.lock().await;
                selective::include(&local.journal, &path)
                    .await
                    .map_err(failed)?;
            }
            s.recount(&folder, &local.journal);
            s.trigger(Some(&folder), Trigger::Full);
            Ok(())
        })
    }

    /// Download every new large server folder waiting in `folder`
    /// ([`FolderStatus::waiting_folders`]). Returns how many there were.
    pub fn include_waiting(
        &self,
        folder: String,
    ) -> impl Future<Output = Result<usize, EngineError>> + use<B> {
        self.call(move |s| async move {
            let local = s.local(&folder)?;
            let count = {
                let _run = local.lock.lock().await;
                let waiting: Vec<SyncPath> = local
                    .journal
                    .selective()
                    .map_err(failed)?
                    .into_iter()
                    .filter(|e| e.selection == Selection::Undecided)
                    .map(|e| e.path)
                    .collect();
                for path in &waiting {
                    selective::include(&local.journal, path)
                        .await
                        .map_err(failed)?;
                }
                waiting.len()
            };
            if count > 0 {
                s.recount(&folder, &local.journal);
                s.trigger(Some(&folder), Trigger::Full);
            }
            Ok(count)
        })
    }

    /// Stop every folder. The handle answers [`EngineError::Stopped`]
    /// afterwards, more or less.
    pub fn shutdown(&self) {
        self.shared.cancel.cancel();
    }

    /// Stop every folder, like [`shutdown`](Self::shutdown), and wait up
    /// to `limit` for their tasks to end and their journals to close.
    ///
    /// Before the process exits: a run stops where it is either way (the
    /// next one picks up from there), but once it has ended, what it did is
    /// in the journal and its unfinished downloads are deleted, not left
    /// for a later scan to clear.
    pub fn stop(&self, limit: Duration) -> impl Future<Output = ()> + Send + use<B> {
        self.shared.cancel.cancel();
        let tasks: Vec<JoinHandle<()>> = std::mem::take(&mut self.shared.lock().folders)
            .into_values()
            .filter_map(|slot| slot.task)
            .collect();
        let waiting = self.shared.rt.spawn(async move {
            let _ = tokio::time::timeout(limit, futures::future::join_all(tasks)).await;
        });
        async move {
            let _ = waiting.await;
        }
    }
}

// ---- Inside -----------------------------------------------------------------

struct Shared<B: Backend> {
    backend: B,
    opts: EngineOptions,
    rt: tokio::runtime::Handle,
    status: watch::Sender<Arc<EngineStatus>>,
    events: broadcast::Sender<EngineEvent>,
    cancel: CancellationToken,
    state: Mutex<State<B::Remote>>,
    /// Held while a folder is added, so two adds can't both pass the
    /// check for overlapping folders.
    adding: tokio::sync::Mutex<()>,
    /// [`EngineOptions::hide_symlinks`], as changed since.
    hide_symlinks: std::sync::atomic::AtomicBool,
    /// Wakes the task that publishes transfer changes
    /// ([`TRANSFERS_PUBLISHED_EVERY`]).
    transfers_changed: Arc<tokio::sync::Notify>,
}

struct State<R> {
    config: Config,
    problem: Option<String>,
    folders: BTreeMap<String, Slot<R>>,
    needs_login: BTreeSet<String>,
    activity: Arc<VecDeque<Activity>>,
    /// Bumped by every publish but the transfer ones:
    /// [`EngineStatus::revision`].
    revision: u64,
    /// Bumped for every folder start, so a stopped task's late updates are
    /// ignored.
    generation: u64,
}

impl<R> Default for State<R> {
    fn default() -> Self {
        Self {
            config: Config::default(),
            problem: None,
            folders: BTreeMap::new(),
            needs_login: BTreeSet::new(),
            activity: Arc::default(),
            revision: 0,
            generation: 0,
        }
    }
}

struct Slot<R> {
    generation: u64,
    cancel: CancellationToken,
    triggers: UnboundedSender<Trigger>,
    task: Option<JoinHandle<()>>,
    local: Option<Arc<LocalSide>>,
    remote: Option<R>,
    status: FolderStatus,
    planned: HashMap<usize, PlannedTransfer>,
    running: BTreeMap<usize, Transfer>,
    conflict_paths: BTreeSet<SyncPath>,
    not_synced: NotSyncedParts,
    /// The file system watcher couldn't start.
    watch_problem: Option<String>,
    /// notify_push refused the login.
    push_problem: Option<String>,
}

impl<R> Slot<R> {
    fn show_warning(&mut self) {
        let parts: Vec<&str> = [&self.watch_problem, &self.push_problem]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        self.status.warning = (!parts.is_empty()).then(|| parts.join("; "));
    }
}

/// What a folder has locally, for commands.
struct LocalSide {
    root: PathBuf,
    journal: Arc<Journal>,
    rules: IgnoreRules,
    lock: Arc<tokio::sync::Mutex<()>>,
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn folder_status(account: &Account, f: &FolderConfig) -> FolderStatus {
    FolderStatus {
        id: f.id.clone(),
        account_id: account.id.clone(),
        local_path: f.local_path.clone(),
        remote_path: f.remote_path.clone(),
        state: if f.paused {
            SyncState::Paused
        } else {
            SyncState::Starting
        },
        last_synced: None,
        runs_started: 0,
        conflicts: 0,
        errors: 0,
        waiting: 0,
        waiting_folders: Vec::new(),
        guard: None,
        transfers: Vec::new(),
        transfers_total: 0,
        not_synced: Arc::default(),
        not_synced_total: 0,
        not_synced_symlinks: 0,
        server_full: 0,
        disk_full: 0,
        warning: None,
    }
}

impl<B: Backend> Shared<B> {
    fn hide_symlinks(&self) -> bool {
        self.hide_symlinks
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, State<B::Remote>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Load the config and start every folder.
    fn load(self: &Arc<Self>) {
        let config = match Config::load(&self.opts.config_file) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("{e}");
                self.lock().problem = Some(e.to_string());
                self.publish();
                return;
            }
        };
        let starts: Vec<(Account, FolderConfig)> = config
            .accounts
            .iter()
            .flat_map(|a| a.folders.iter().map(move |f| (a.clone(), f.clone())))
            .collect();
        self.lock().config = config;
        for (account, folder) in starts {
            self.start_folder(&account, &folder);
        }
        self.publish();
    }

    /// Change the config with `f` and save it. The file is read again
    /// first (`bsync login` may have changed it), and what's in memory
    /// becomes what was saved: folders that appeared in the file start,
    /// and those that went away stop.
    fn change_config<T>(
        self: &Arc<Self>,
        f: impl FnOnce(&mut Config) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let (out, appeared) = {
            let mut state = self.lock();
            // The config couldn't be read at startup, so what's in memory
            // is empty, and the folders aren't running.
            if let Some(problem) = &state.problem {
                return Err(failed(format!(
                    "not changing the settings, because they couldn't be read ({problem}). \
                     Fix or remove the settings file, then start BetterSync again"
                )));
            }
            let (config, out) = Config::update(&self.opts.config_file, f)?;
            let all: Vec<(Account, FolderConfig)> = config
                .accounts
                .iter()
                .flat_map(|a| a.folders.iter().map(move |f| (a.clone(), f.clone())))
                .collect();
            state.folders.retain(|id, slot| {
                let keep = all.iter().any(|(_, f)| &f.id == id);
                if !keep {
                    slot.cancel.cancel();
                }
                keep
            });
            let appeared: Vec<(Account, FolderConfig)> = all
                .into_iter()
                .filter(|(_, f)| !state.folders.contains_key(&f.id))
                .collect();
            state.config = config;
            (out, appeared)
        };
        for (account, folder) in &appeared {
            self.start_folder(account, folder);
        }
        self.publish();
        Ok(out)
    }

    /// See [`EngineHandle::check_local_folder`].
    async fn check_folder(&self, path: &Path) -> Result<PathBuf, EngineError> {
        let synced: Vec<PathBuf> = self
            .lock()
            .config
            .accounts
            .iter()
            .flat_map(|a| a.folders.iter().map(|f| f.local_path.clone()))
            .collect();
        let own = self.opts.own_paths();
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || local_folder::check(&path, &synced, &own))
            .await
            .map_err(failed)?
            .map_err(EngineError::Failed)
    }

    /// Read `folder`'s journal: the open one, or for a paused folder, the
    /// file (nothing yet if there is none).
    async fn read_journal<T: Default + Send + 'static>(
        &self,
        folder: &str,
        f: fn(&Journal) -> journal::Result<T>,
    ) -> Result<T, EngineError> {
        let (local, paused) = {
            let state = self.lock();
            let slot = state
                .folders
                .get(folder)
                .ok_or(EngineError::NotFound("folder"))?;
            (slot.local.clone(), slot.status.state == SyncState::Paused)
        };
        if let Some(local) = local {
            return f(&local.journal).map_err(failed);
        }
        if !paused {
            return Err(EngineError::NotConnected);
        }
        let file = self.opts.journal_file(folder);
        tokio::task::spawn_blocking(move || {
            if !file.exists() {
                return Ok(T::default());
            }
            f(&Journal::open(&file).map_err(failed)?).map_err(failed)
        })
        .await
        .map_err(failed)?
    }

    /// Publish the status: something other than the transfers changed.
    fn publish_locked(&self, state: &mut State<B::Remote>) {
        state.revision += 1;
        self.send_status(state);
    }

    /// Publish the status as it is, with the revision unchanged: only
    /// transfers changed.
    fn send_status(&self, state: &State<B::Remote>) {
        let mut folders = Vec::new();
        for a in &state.config.accounts {
            for f in &a.folders {
                let status = state.folders.get(&f.id).map_or_else(
                    || folder_status(a, f),
                    |slot| {
                        let mut s = slot.status.clone();
                        s.transfers = transfers_shown(&slot.running);
                        s.transfers_total = slot.running.len();
                        s
                    },
                );
                folders.push(status);
            }
        }
        let accounts = state
            .config
            .accounts
            .iter()
            .map(|a| AccountStatus {
                id: a.id.clone(),
                server: a.server.clone(),
                user_id: a.user_id.clone(),
                display_name: a.display_name.clone(),
                needs_login: state.needs_login.contains(&a.id),
            })
            .collect();
        let status = EngineStatus {
            accounts,
            folders,
            activity: state.activity.clone(),
            problem: state.problem.clone(),
            revision: state.revision,
        };
        self.status.send_replace(Arc::new(status));
    }

    fn publish(&self) {
        let mut state = self.lock();
        self.publish_locked(&mut state);
    }

    /// Change a folder's slot, if it still belongs to `generation`, and
    /// publish.
    fn update(&self, id: &str, generation: u64, f: impl FnOnce(&mut Slot<B::Remote>)) {
        let mut state = self.lock();
        if let Some(slot) = state
            .folders
            .get_mut(id)
            .filter(|s| s.generation == generation)
        {
            f(slot);
            self.publish_locked(&mut state);
        }
    }

    /// Read `folder`'s counts from `journal` again and publish them, after
    /// a change the next run would otherwise be the first to show.
    fn recount(&self, folder: &str, journal: &Journal) {
        let counts = Counts::read(journal);
        let mut state = self.lock();
        if let Some(slot) = state.folders.get_mut(folder) {
            counts.apply(&mut slot.status);
            slot.conflict_paths = counts.conflict_paths;
            self.publish_locked(&mut state);
        }
    }

    fn set_state(&self, id: &str, generation: u64, s: SyncState) {
        self.update(id, generation, |slot| slot.status.state = s);
    }

    fn trigger(&self, folder: Option<&str>, t: Trigger) {
        let state = self.lock();
        for (id, slot) in &state.folders {
            if folder.is_none_or(|f| f == id) {
                let _ = slot.triggers.send(t.clone());
            }
        }
    }

    fn local(&self, folder: &str) -> Result<Arc<LocalSide>, EngineError> {
        let state = self.lock();
        let slot = state
            .folders
            .get(folder)
            .ok_or(EngineError::NotFound("folder"))?;
        slot.local.clone().ok_or(EngineError::NotConnected)
    }

    fn connected(&self, folder: &str) -> Result<(Arc<LocalSide>, B::Remote), EngineError> {
        let state = self.lock();
        let slot = state
            .folders
            .get(folder)
            .ok_or(EngineError::NotFound("folder"))?;
        match (&slot.local, &slot.remote) {
            (Some(l), Some(r)) => Ok((l.clone(), r.clone())),
            _ => Err(EngineError::NotConnected),
        }
    }

    /// Start (or restart) a folder's task. A task that was running is
    /// stopped, and the new one waits for it to end (its journal closed,
    /// its folder lock released) before it starts.
    fn start_folder(self: &Arc<Self>, account: &Account, folder: &FolderConfig) {
        let mut state = self.lock();
        let old = state.folders.remove(&folder.id).and_then(|old| {
            old.cancel.cancel();
            old.task
        });
        state.generation += 1;
        let generation = state.generation;
        let cancel = self.cancel.child_token();
        let (tx, rx) = unbounded_channel();
        let mut slot = Slot {
            generation,
            cancel: cancel.clone(),
            triggers: tx.clone(),
            task: None,
            local: None,
            remote: None,
            status: folder_status(account, folder),
            planned: HashMap::new(),
            running: BTreeMap::new(),
            conflict_paths: BTreeSet::new(),
            not_synced: NotSyncedParts::default(),
            watch_problem: None,
            push_problem: None,
        };
        if folder.paused {
            // Not running, but its conflicts and errors are still shown.
            let shared = self.clone();
            let id = folder.id.clone();
            slot.task = Some(self.rt.spawn(async move {
                if let Some(old) = old {
                    let _ = old.await;
                }
                let file = shared.opts.journal_file(&id);
                let counts = tokio::task::spawn_blocking(move || {
                    file.exists()
                        .then(|| Journal::open(&file).ok().map(|j| Counts::read(&j)))
                        .flatten()
                })
                .await
                .ok()
                .flatten();
                if let Some(counts) = counts {
                    shared.update(&id, generation, |slot| {
                        counts.apply(&mut slot.status);
                        slot.conflict_paths = counts.conflict_paths.clone();
                    });
                }
            }));
        } else {
            let task = FolderTask {
                shared: self.clone(),
                account: account.clone(),
                folder: folder.clone(),
                generation,
                cancel,
                triggers: tx,
            };
            slot.task = Some(self.rt.spawn(task.run(rx, old)));
        }
        state.folders.insert(folder.id.clone(), slot);
        self.publish_locked(&mut state);
    }

    /// Stop a folder's task and wait for it to end (its journal closed).
    async fn stop_folder(&self, id: &str) {
        let task = {
            let mut state = self.lock();
            let Some(slot) = state.folders.remove(id) else {
                return;
            };
            slot.cancel.cancel();
            slot.task
        };
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    fn trust_certificate(
        self: &Arc<Self>,
        id: &str,
        fp: nc_api::Fingerprint,
    ) -> Result<(), EngineError> {
        let account = self.change_config(|config| {
            let account = config
                .accounts
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or(EngineError::NotFound("account"))?;
            account.trusted_certificate = Some(fp);
            Ok(account.clone())
        })?;
        account.trust_certificate();
        for f in &account.folders {
            self.trigger(Some(&f.id), Trigger::Full);
        }
        Ok(())
    }

    fn set_paused(self: &Arc<Self>, folder: Option<&str>, paused: bool) -> Result<(), EngineError> {
        let changed = self.change_config(|config| {
            let mut changed = Vec::new();
            let mut found = folder.is_none();
            for a in &mut config.accounts {
                let account = a.clone();
                for f in &mut a.folders {
                    if folder.is_none_or(|id| id == f.id) {
                        found = true;
                        if f.paused != paused {
                            f.paused = paused;
                            changed.push((account.clone(), f.clone()));
                        }
                    }
                }
            }
            if !found {
                return Err(EngineError::NotFound("folder"));
            }
            Ok(changed)
        })?;
        for (account, f) in changed {
            self.start_folder(&account, &f);
        }
        Ok(())
    }

    async fn add_account(
        self: &Arc<Self>,
        account: Account,
        password: String,
    ) -> Result<(), EngineError> {
        let id = account.id.clone();
        let folders = account.folders.clone();
        self.backend
            .store_password(&id, password)
            .await
            .map_err(EngineError::Failed)?;
        let running: BTreeSet<String> = self.lock().folders.keys().cloned().collect();
        let account = self.change_config(|config| {
            // Keep folders configured before (logging in again).
            let mut account = account;
            if let Some(old) = config.account(&id) {
                account.folders = old.folders.clone();
            } else {
                account.folders = folders;
            }
            config.upsert_account(account.clone());
            Ok(account)
        })?;
        self.lock().needs_login.remove(&id);
        // With the new password. (New ones started already.)
        for f in account.folders.iter().filter(|f| running.contains(&f.id)) {
            self.start_folder(&account, f);
        }
        self.publish();
        Ok(())
    }

    async fn remove_account(self: &Arc<Self>, id: &str) -> Result<(), EngineError> {
        let folders: Vec<String> = {
            let state = self.lock();
            let account = state
                .config
                .account(id)
                .ok_or(EngineError::NotFound("account"))?;
            account.folders.iter().map(|f| f.id.clone()).collect()
        };
        for f in &folders {
            self.stop_folder(f).await;
            self.forget_files(f);
        }
        self.backend.forget_password(id).await;
        self.change_config(|config| {
            config.remove_account(id);
            Ok(())
        })?;
        self.lock().needs_login.remove(id);
        self.publish();
        Ok(())
    }

    /// Delete a folder's journal and staged conflict versions.
    fn forget_files(&self, folder: &str) {
        let journal = self.opts.journal_file(folder);
        for suffix in ["", "-wal", "-shm"] {
            let mut name = journal.clone().into_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(name));
        }
        let _ = std::fs::remove_dir_all(self.opts.stage_dir(folder));
    }

    async fn add_folder(self: &Arc<Self>, new: NewFolder) -> Result<String, EngineError> {
        // One add at a time: the check below holds until the folder is in
        // the config.
        let _adding = self.adding.lock().await;
        let account = self
            .lock()
            .config
            .account(&new.account_id)
            .ok_or(EngineError::NotFound("account"))?
            .clone();
        self.check_folder(&new.local_path).await?;
        let remote_path = format!("/{}", nc_api::client::normalize_path(&new.remote_path));
        let folder = FolderConfig {
            id: crate::config::new_id(),
            local_path: new.local_path.clone(),
            remote_path,
            paused: false,
        };
        let mut adopt_by_size = false;
        if new.adopt {
            if platform::official_client_running() == Some(true) {
                return Err(failed(
                    "the official Nextcloud client is running. Quit it first, and remove this \
                     folder from it afterwards: two clients syncing one folder undo each \
                     other's work",
                ));
            }
            if let Some(db) = crate::adopt::find_official_journal(&new.local_path) {
                self.import_official(&account, &folder, &db).await?;
            } else {
                adopt_by_size = true;
            }
        }
        {
            let file = self.opts.journal_file(&folder.id);
            let written = async {
                let journal = tokio::task::spawn_blocking(move || Journal::open(&file))
                    .await
                    .map_err(failed)?
                    .map_err(failed)?;
                // The user chose what to sync: no new-folder limit until
                // the folder has been synced through once.
                journal
                    .write(vec![journal::Op::SetMeta {
                        key: crate::sync::FIRST_SYNC_META.into(),
                        value: Some("added".into()),
                    }])
                    .await
                    .map_err(failed)?;
                if adopt_by_size {
                    // Until a run gets through the whole folder, however
                    // many starts that takes (see the runner).
                    journal
                        .write(vec![journal::Op::SetMeta {
                            key: ADOPT_META.into(),
                            value: Some("size and modification time".into()),
                        }])
                        .await
                        .map_err(failed)?;
                }
                selective::exclude_new(&journal, &new.exclude)
                    .await
                    .map_err(failed)
            }
            .await;
            if let Err(e) = written {
                self.forget_files(&folder.id);
                return Err(e);
            }
        }
        // Checked again: the folder may have changed during the awaits
        // (made into a symlink, say).
        let added = match self.check_folder(&new.local_path).await {
            Ok(_) => self.change_config(|config| {
                let a = config
                    .accounts
                    .iter_mut()
                    .find(|a| a.id == account.id)
                    .ok_or(EngineError::NotFound("account"))?;
                a.folders.push(folder.clone());
                Ok(())
            }),
            Err(e) => Err(e),
        };
        // Started by `change_config`.
        if let Err(e) = added {
            self.forget_files(&folder.id);
            return Err(e);
        }
        Ok(folder.id)
    }

    /// Seed a new folder's journal from the official client's.
    async fn import_official(
        &self,
        account: &Account,
        folder: &FolderConfig,
        db: &Path,
    ) -> Result<(), EngineError> {
        let file = self.opts.journal_file(&folder.id);
        let root = folder.local_path.clone();
        let db = db.to_owned();
        let journal = tokio::task::spawn_blocking(move || {
            let journal = Journal::open(&file).map_err(failed)?;
            crate::adopt::import_official(&db, &root, &journal).map_err(failed)?;
            Ok::<_, EngineError>(journal)
        })
        .await
        .map_err(failed)??;
        let (tx, _rx) = unbounded_channel();
        let checked = match self.backend.connect(account, folder, false, tx).await {
            Ok(c) => crate::adopt::match_server(&c.remote, &journal)
                .await
                .map_err(failed),
            Err(e) => Err(failed(e)),
        };
        drop(journal);
        match checked {
            Ok(m) => match m.mismatch() {
                Some(why) => {
                    self.forget_files(&folder.id);
                    Err(failed(format!(
                        "the official client's journal in {} doesn't belong to {} on this \
                         server: {why}",
                        folder.local_path.display(),
                        folder.remote_path,
                    )))
                }
                None => Ok(()),
            },
            Err(e) => {
                self.forget_files(&folder.id);
                Err(e)
            }
        }
    }

    async fn remove_folder(self: &Arc<Self>, id: &str) -> Result<(), EngineError> {
        {
            let state = self.lock();
            if !state
                .config
                .accounts
                .iter()
                .any(|a| a.folders.iter().any(|f| f.id == id))
            {
                return Err(EngineError::NotFound("folder"));
            }
        }
        self.stop_folder(id).await;
        self.forget_files(id);
        self.change_config(|config| {
            for a in &mut config.accounts {
                a.folders.retain(|f| f.id != id);
            }
            Ok(())
        })?;
        let mut state = self.lock();
        Arc::make_mut(&mut state.activity).retain(|a| a.folder != id);
        self.publish_locked(&mut state);
        Ok(())
    }

    async fn resolve(
        &self,
        folder: &str,
        path: &SyncPath,
        choice: Resolution,
    ) -> Result<Resolved, EngineError> {
        let (local, remote) = self.connected(folder)?;
        let opts = crate::sync::SyncOptions {
            conflict_stage: Some(self.opts.stage_dir(folder)),
            ..self.opts.runner.sync.clone()
        };
        let done = {
            let _run = local.lock.lock().await;
            let f = Folder {
                root: local.root.clone(),
                journal: &local.journal,
                ignore: &local.rules,
            };
            // Boxed: rustc can't prove the generic future `Send` for every
            // lifetime otherwise (a known limitation with async traits).
            let run: futures::future::BoxFuture<'_, _> =
                Box::pin(conflicts::resolve(&f, &remote, &opts, path, choice));
            run.await.map_err(failed)?
        };
        self.trigger(Some(folder), Trigger::Full);
        Ok(done)
    }
}

/// One folder's life: open, connect, run until cancelled.
struct FolderTask<B: Backend> {
    shared: Arc<Shared<B>>,
    account: Account,
    folder: FolderConfig,
    generation: u64,
    cancel: CancellationToken,
    triggers: UnboundedSender<Trigger>,
}

/// A folder that stopped (its folder is missing, the server answered
/// something unusable) tries again after this, doubling up to
/// [`STOPPED_RETRY_MAX`], and at once on "Sync now".
const STOPPED_RETRY_FIRST: Duration = Duration::from_secs(30);
const STOPPED_RETRY_MAX: Duration = Duration::from_secs(15 * 60);

/// How often a folder that another process syncs checks whether it's done.
const LOCKED_RETRY: Duration = Duration::from_secs(2);

/// Without a file system watcher, the whole folder is scanned this often.
pub const SCAN_WITHOUT_WATCHER: Duration = Duration::from_secs(5 * 60);

/// Stops a spawned task when dropped.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The user asked for a sync ("Sync now", a confirmation, "Retry now").
fn is_asked(t: &Trigger) -> bool {
    matches!(t, Trigger::Full | Trigger::Confirm(_) | Trigger::RetryNow)
}

/// Wait for the user to ask for a sync. False when the triggers are gone.
async fn asked_to_sync(triggers: &mut UnboundedReceiver<Trigger>) -> bool {
    while let Some(t) = triggers.recv().await {
        if is_asked(&t) {
            return true;
        }
    }
    false
}

/// The user's ignore patterns from `file`: none if there's no such file.
/// An error, for the folder's state, if it can't be read or isn't UTF-8.
fn read_ignore_file(file: &Path) -> Result<String, String> {
    match std::fs::read(file) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| {
            format!(
                "the ignore patterns in {} aren't UTF-8 text; save the file as UTF-8",
                file.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!(
            "reading the ignore patterns in {}: {e}",
            file.display()
        )),
    }
}

impl<B: Backend> FolderTask<B> {
    fn set(&self, s: SyncState) {
        self.shared.set_state(&self.folder.id, self.generation, s);
    }

    /// Run until cancelled, after `after` (the folder's previous task) has
    /// ended.
    async fn run(self, mut triggers: UnboundedReceiver<Trigger>, after: Option<JoinHandle<()>>) {
        if let Some(old) = after {
            let _ = old.await;
        }
        let mut wait = STOPPED_RETRY_FIRST;
        loop {
            let result = self.run_inner(&mut triggers).await;
            if self.cancel.is_cancelled() {
                return;
            }
            let Err(state) = result else { return };
            tracing::warn!(folder = %self.folder.local_path.display(), ?state, "folder stopped");
            if let SyncState::NeedsLogin(_) = &state {
                // Logging in again starts the folder anew.
                let mut st = self.shared.lock();
                st.needs_login.insert(self.account.id.clone());
                drop(st);
                let _ = self.shared.events.send(EngineEvent::NeedsLogin {
                    account: self.account.id.clone(),
                });
                self.set(state);
                return;
            }
            // Something that may fix itself (a drive not mounted yet) or
            // that the user fixes: try again later, or at once when asked.
            self.set(state);
            tokio::select! {
                () = self.cancel.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
                asked = asked_to_sync(&mut triggers) => {
                    if !asked {
                        return;
                    }
                }
            }
            wait = (wait * 2).min(STOPPED_RETRY_MAX);
            self.set(SyncState::Starting);
        }
    }

    async fn run_inner(&self, triggers: &mut UnboundedReceiver<Trigger>) -> Result<(), SyncState> {
        // Owned, not borrowed from `self`: rustc can't yet prove a spawned
        // future `Send` with these references held across awaits.
        let opts = self.shared.opts.clone();
        let id = self.folder.id.clone();
        let root = self.folder.local_path.clone();

        // One process at a time: `bsync` may be syncing this folder.
        let _folder_lock = loop {
            let (data, folder) = (opts.data_dir.clone(), root.clone());
            let acquired =
                tokio::task::spawn_blocking(move || FolderLock::try_acquire(&data, &folder))
                    .await
                    .map_err(|e| SyncState::Error(e.to_string()))?
                    .map_err(|e| SyncState::Error(format!("locking the folder: {e}")))?;
            if let Some(lock) = acquired {
                break lock;
            }
            self.set(SyncState::Error(local_folder::BUSY.into()));
            tokio::select! {
                () = self.cancel.cancelled() => return Ok(()),
                () = tokio::time::sleep(LOCKED_RETRY) => {}
            }
        };
        self.set(SyncState::Starting);

        let file = opts.journal_file(&id);
        let journal = tokio::task::spawn_blocking(move || Journal::open(&file))
            .await
            .map_err(|e| SyncState::Error(e.to_string()))?
            .map_err(|e| SyncState::Error(format!("opening the journal: {e}")))?;
        let journal = Arc::new(journal);
        let first_sync = journal.count().unwrap_or(0) == 0;
        // Adopted by size and modification time, and no run got through
        // the whole folder yet.
        let adopt = journal.meta(ADOPT_META).ok().flatten().is_some();

        if !root.exists() {
            if !first_sync {
                return Err(SyncState::Error(format!(
                    "{} is missing, but it was synced before; is the drive mounted?",
                    root.display()
                )));
            }
            std::fs::create_dir_all(&root)
                .map_err(|e| SyncState::Error(format!("creating {}: {e}", root.display())))?;
        }
        // No file: no patterns of the user's. One that can't be read stops
        // the folder, as one with a bad pattern does: syncing without the
        // patterns would upload and download what they leave out, and
        // carry out deletions they kept back.
        let patterns = match &opts.ignore_file {
            Some(f) => read_ignore_file(f).map_err(SyncState::Error)?,
            None => String::new(),
        };
        let rules = IgnoreRules::new(&patterns)
            .map_err(|e| SyncState::Error(format!("the ignore patterns: {e}")))?;
        let local = Arc::new(LocalSide {
            root: root.clone(),
            journal: journal.clone(),
            rules: rules.clone(),
            lock: Arc::new(tokio::sync::Mutex::new(())),
        });
        let counts = Counts::read(&journal);
        self.shared.update(&id, self.generation, |slot| {
            slot.local = Some(local.clone());
            counts.apply(&mut slot.status);
            slot.conflict_paths = counts.conflict_paths.clone();
        });

        // notify_push's triggers pass through here, to show when it
        // refuses the login.
        let (push_tx, mut push_rx) = unbounded_channel::<Trigger>();
        let _push_forward = {
            let shared = self.shared.clone();
            let (id, generation, to) = (id.clone(), self.generation, self.triggers.clone());
            AbortOnDrop(tokio::spawn(async move {
                while let Some(t) = push_rx.recv().await {
                    let problem = match &t {
                        Trigger::PushRefused(why) => Some(Some(format!(
                            "notify_push refused the login ({why}); the server is checked \
                             for changes every {} s instead",
                            shared.opts.runner.poll_every.as_secs()
                        ))),
                        Trigger::PushConnected => Some(None),
                        _ => None,
                    };
                    if let Some(problem) = problem {
                        shared.update(&id, generation, |slot| {
                            slot.push_problem = problem;
                            slot.show_warning();
                        });
                    }
                    if to.send(t).is_err() {
                        break;
                    }
                }
            }))
        };

        // Connect, retrying while the server can't be reached: after a
        // growing delay, or at once when the user asks for a sync, the
        // network changes or the computer wakes. What the user asked for
        // is passed on to the runner once connected.
        let mut delay = opts.runner.retry;
        let mut system = platform::SystemWatch::new();
        let mut next_system = tokio::time::Instant::now() + opts.runner.system_every;
        let mut asked: Vec<Trigger> = Vec::new();
        let connected = loop {
            let attempt = self.shared.backend.connect(
                &self.account,
                &self.folder,
                first_sync,
                push_tx.clone(),
            );
            let result = tokio::select! {
                () = self.cancel.cancelled() => return Ok(()),
                r = attempt => r,
            };
            match result {
                Ok(c) => break c,
                Err(ConnectError::NeedsLogin(m)) => return Err(SyncState::NeedsLogin(m)),
                Err(ConnectError::Failed(m) | ConnectError::Missing(m)) => {
                    return Err(SyncState::Error(m));
                }
                Err(ConnectError::Unreachable(m)) => {
                    self.set(SyncState::Retrying(m));
                    let retry_at = tokio::time::Instant::now() + delay;
                    let mut triggers_open = true;
                    let woken = loop {
                        tokio::select! {
                            () = self.cancel.cancelled() => return Ok(()),
                            () = tokio::time::sleep_until(retry_at) => break false,
                            t = triggers.recv(), if triggers_open => match t {
                                None => triggers_open = false,
                                Some(t) => {
                                    let user = is_asked(&t);
                                    if !asked.contains(&t) {
                                        asked.push(t);
                                    }
                                    if user {
                                        break true;
                                    }
                                }
                            },
                            () = tokio::time::sleep_until(next_system) => {
                                next_system = tokio::time::Instant::now() + opts.runner.system_every;
                                let events = system.check();
                                if !events.is_empty() {
                                    tracing::info!(?events, "trying to connect again");
                                    break true;
                                }
                            }
                        }
                    };
                    delay = if woken {
                        opts.runner.retry
                    } else {
                        (delay * 2).min(opts.runner.max_retry)
                    };
                }
            }
        };
        for t in asked {
            let _ = self.triggers.send(t);
        }
        self.shared.update(&id, self.generation, |slot| {
            slot.remote = Some(connected.remote.clone());
            slot.status.state = SyncState::Syncing;
        });

        let mut runner_opts = opts.runner.clone();
        let _watcher = match LocalWatcher::start(&root, rules.clone(), self.triggers.clone()) {
            Ok(w) => {
                self.shared.update(&id, self.generation, |slot| {
                    slot.watch_problem = None;
                    slot.show_warning();
                });
                Some(w)
            }
            Err(e) => {
                // Local changes are found by scanning the whole folder
                // every few minutes instead.
                let every = runner_opts
                    .scan_without_watcher
                    .get_or_insert(SCAN_WITHOUT_WATCHER);
                let problem = format!(
                    "can't watch the folder for changes ({e}); it is scanned every {} min instead",
                    every.as_secs().div_ceil(60)
                );
                tracing::warn!("{}: {problem}", root.display());
                self.shared.update(&id, self.generation, |slot| {
                    slot.watch_problem = Some(problem);
                    slot.show_warning();
                });
                None
            }
        };
        runner_opts.sync.conflict_stage = Some(opts.stage_dir(&id));
        runner_opts.sync.adopt = adopt;
        let folder = Folder {
            root,
            journal: &journal,
            ignore: &rules,
        };
        let runner =
            FolderRunner::new(folder, &connected.remote, runner_opts).with_lock(local.lock.clone());
        let (ev_tx, ev_rx) = unbounded_channel();
        let events = self.handle_events(ev_rx, &journal);
        // Boxed, as in `resolve`.
        let run: futures::future::BoxFuture<'_, RunEnd> =
            Box::pin(runner.run_with(triggers, Some(ev_tx), &self.cancel));
        match tokio::join!(run, events).0 {
            RunEnd::Cancelled => Ok(()),
            // The password was revoked or expired after connecting.
            RunEnd::NeedsLogin(m) => Err(SyncState::NeedsLogin(m)),
        }
    }

    async fn handle_events(&self, mut rx: UnboundedReceiver<RunnerEvent>, journal: &Journal) {
        let id = self.folder.id.clone();
        // What to show after being held back: the retry still waiting, or
        // in sync.
        let mut retrying: Option<SyncState> = None;
        while let Some(event) = rx.recv().await {
            match event {
                RunnerEvent::Started { .. } => {
                    retrying = None;
                    self.shared.update(&id, self.generation, |slot| {
                        slot.status.state = SyncState::Syncing;
                        slot.status.runs_started += 1;
                        slot.planned.clear();
                        slot.running.clear();
                    });
                }
                RunnerEvent::Exec(e) => self.progress(&id, e),
                RunnerEvent::Finished(report) => {
                    retrying = None;
                    self.finished(&id, &report, journal);
                }
                RunnerEvent::Failed { error, retry_in } => {
                    let state = SyncState::Retrying(format!(
                        "{error}; trying again in {} s",
                        retry_in.as_secs()
                    ));
                    retrying = Some(state.clone());
                    self.set(state);
                }
                RunnerEvent::Held { why } => self.set(SyncState::Held(why)),
                RunnerEvent::Resumed => self.set(retrying.clone().unwrap_or(SyncState::Idle)),
                RunnerEvent::Guard(guard) => {
                    self.shared.update(&id, self.generation, |slot| {
                        slot.status.guard = Some(guard.clone());
                    });
                    let _ = self.shared.events.send(EngineEvent::Guard {
                        folder: id.clone(),
                        guard,
                    });
                }
            }
        }
    }

    fn progress(&self, id: &str, e: Event) {
        let mut state = self.shared.lock();
        let Some(slot) = state
            .folders
            .get_mut(id)
            .filter(|s| s.generation == self.generation)
        else {
            return;
        };
        match e {
            Event::Planned(list) => {
                slot.planned = list.into_iter().map(|t| (t.op, t)).collect();
                // Only a run past the safety check gets this far: the check
                // that stopped an earlier run is settled.
                if slot.status.guard.take().is_some() {
                    self.shared.publish_locked(&mut state);
                }
                return;
            }
            Event::Started { op, batched } => {
                let Some(t) = slot.planned.get(&op) else {
                    return;
                };
                slot.running.insert(
                    op,
                    Transfer {
                        path: t.path.clone(),
                        upload: t.upload,
                        done: 0,
                        total: t.size,
                        batched,
                    },
                );
            }
            Event::Progress { op, done, total } => {
                let Some(t) = slot.running.get_mut(&op) else {
                    return;
                };
                t.done = done;
                t.total = total;
            }
            Event::Finished { op, .. } => {
                if slot.running.remove(&op).is_none() {
                    return;
                }
            }
        }
        drop(state);
        self.shared.transfers_changed.notify_one();
    }

    fn finished(&self, id: &str, report: &Report, journal: &Journal) {
        let now = unix_now();
        let counts = Counts::read(journal);
        let mut activity = Vec::new();
        if let Some(outcome) = &report.outcome {
            for (planned, status) in report.plan.ops.iter().zip(&outcome.status) {
                let what = match status {
                    OpStatus::Done => match &planned.op {
                        Op::Upload { .. } => ActivityKind::Uploaded,
                        Op::Download { .. } => ActivityKind::Downloaded,
                        Op::DeleteLocal { .. } => ActivityKind::DeletedHere,
                        Op::DeleteRemote { .. } => ActivityKind::DeletedOnServer,
                        Op::MoveLocal { to, .. } => ActivityKind::MovedHere(to.clone()),
                        Op::MoveRemote { to, .. } => ActivityKind::MovedOnServer(to.clone()),
                        Op::MkdirLocal { .. } => ActivityKind::FolderCreatedHere,
                        Op::MkdirRemote { .. } => ActivityKind::FolderCreatedOnServer,
                        Op::Record { .. } | Op::JournalMove { .. } | Op::Forget { .. } => {
                            continue;
                        }
                    },
                    OpStatus::Failed(e) if e.class != FailClass::Changed => {
                        ActivityKind::Failed(e.to_string())
                    }
                    _ => continue,
                };
                activity.push(Activity {
                    folder: id.to_owned(),
                    path: op_path(&planned.op).clone(),
                    what,
                    at: now,
                });
            }
        }
        let mut new_conflicts = Vec::new();
        {
            let mut state = self.shared.lock();
            let Some(slot) = state
                .folders
                .get_mut(id)
                .filter(|s| s.generation == self.generation)
            else {
                return;
            };
            slot.status.state = SyncState::Idle;
            slot.status.last_synced = Some(now);
            if !report.stopped_by_guard() {
                slot.status.guard = None;
            }
            counts.apply(&mut slot.status);
            new_conflicts.extend(
                counts
                    .conflict_paths
                    .difference(&slot.conflict_paths)
                    .cloned(),
            );
            slot.conflict_paths = counts.conflict_paths;
            slot.not_synced.update(report);
            slot.not_synced
                .apply(&mut slot.status, self.shared.hide_symlinks());
            slot.planned.clear();
            slot.running.clear();
            if !activity.is_empty() {
                let list = Arc::make_mut(&mut state.activity);
                for a in activity {
                    list.push_front(a);
                }
                list.truncate(ACTIVITY_KEPT);
            }
            self.shared.publish_locked(&mut state);
        }
        if !new_conflicts.is_empty() {
            let _ = self.shared.events.send(EngineEvent::NewConflicts {
                folder: id.to_owned(),
                paths: new_conflicts,
            });
        }
        if !report.new_large_folders.is_empty() {
            let _ = self.shared.events.send(EngineEvent::NewLargeFolders {
                folder: id.to_owned(),
                folders: report
                    .new_large_folders
                    .iter()
                    .map(|(path, size)| WaitingFolder {
                        path: path.clone(),
                        size: Some(*size),
                    })
                    .collect(),
            });
        }
    }
}

/// Publish the status when transfers changed, at most every
/// [`TRANSFERS_PUBLISHED_EVERY`]: the changes in between go out together,
/// the last of them included.
async fn publish_transfers<B: Backend>(
    shared: std::sync::Weak<Shared<B>>,
    changed: Arc<tokio::sync::Notify>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = changed.notified() => {}
        }
        let Some(shared) = shared.upgrade() else {
            return;
        };
        {
            let state = shared.lock();
            shared.send_status(&state);
        }
        drop(shared);
        tokio::time::sleep(TRANSFERS_PUBLISHED_EVERY).await;
    }
}

/// What a folder's journal says needs the user.
struct Counts {
    conflict_paths: BTreeSet<SyncPath>,
    errors: usize,
    server_full: usize,
    disk_full: usize,
    waiting: Vec<WaitingFolder>,
}

impl Counts {
    fn read(journal: &Journal) -> Self {
        let errors = journal.errors().unwrap_or_default();
        let of_class = |c: FailClass| errors.iter().filter(|e| e.class == c.as_str()).count();
        Self {
            conflict_paths: journal
                .conflicts()
                .map(|c| c.into_iter().map(|c| c.path).collect())
                .unwrap_or_default(),
            errors: errors.len(),
            server_full: of_class(FailClass::QuotaFull),
            disk_full: of_class(FailClass::DiskFull),
            waiting: journal.selective().map_or_else(
                |_| Vec::new(),
                |s| {
                    s.into_iter()
                        .filter(|e| e.selection == Selection::Undecided)
                        .map(|e| WaitingFolder {
                            path: e.path,
                            size: e.size,
                        })
                        .collect()
                },
            ),
        }
    }

    fn apply(&self, status: &mut FolderStatus) {
        status.conflicts = self.conflict_paths.len();
        status.errors = self.errors;
        status.server_full = self.server_full;
        status.disk_full = self.disk_full;
        status.waiting = self.waiting.len();
        status.waiting_folders = self.waiting.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_transfers_come_first() {
        let t = |name: &str, done, batched| Transfer {
            path: SyncPath::new(name).unwrap(),
            upload: true,
            done,
            total: 100,
            batched,
        };
        let running: BTreeMap<usize, Transfer> = [
            t("small1", 0, true),
            t("small2", 0, true),
            t("next", 0, false),
            t("big", 40, false),
            t("bigger", 10, false),
        ]
        .into_iter()
        .enumerate()
        .collect();
        let names: Vec<String> = transfers_shown(&running)
            .iter()
            .map(|t| t.path.name().to_owned())
            .collect();
        assert_eq!(names, ["big", "bigger", "next", "small1", "small2"]);
    }
}
