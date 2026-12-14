//! What every window shares: the engine, its status as a GPUI entity, the
//! desktop preferences, and one window of each kind.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use engine::supervisor::{EngineHandle, EngineStatus, FolderStatus, SyncState};
use gpui::{AnyWindowHandle, App, AppContext, Entity, Global, Render, Window, WindowOptions};
use gpui_component::Root;
use serde::{Deserialize, Serialize};

/// The engine.
pub(crate) struct Engine(pub(crate) EngineHandle);

impl Global for Engine {}

/// The engine of this app.
pub(crate) fn engine(cx: &App) -> EngineHandle {
    cx.global::<Engine>().0.clone()
}

/// The engine's status, kept current. Views observe it to re-render.
pub(crate) struct Status {
    pub(crate) now: Arc<EngineStatus>,
    /// What the user asked of each folder that the status doesn't show yet.
    asked: HashMap<String, Asked>,
    /// Bumped whenever `asked` changes.
    asked_revision: u64,
}

impl Status {
    /// Changes whenever something but the running transfers does. In a
    /// large sync the status changes ten times a second, nearly always
    /// only in its transfers: a view that doesn't show them skips the
    /// changes where this stays the same, and isn't redrawn for them.
    pub(crate) fn revision(&self) -> (u64, u64) {
        (self.now.revision, self.asked_revision)
    }
}

/// Something the user asked a folder to do, shown as under way from the
/// click until the run it asked for is over (the engine only shows a run
/// once it starts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ask {
    /// Sync now.
    Sync,
    /// Retry the failed items now.
    Retry,
    /// Go past the safety check.
    SyncAnyway,
}

#[derive(Debug, Clone, Copy)]
struct Asked {
    what: Ask,
    /// The folder's `runs_started` when asked: the next run is the one.
    runs: u64,
}

impl Asked {
    /// Whether it's still to come or going on.
    fn waiting(&self, f: &FolderStatus) -> bool {
        // A folder that can't run now says why itself (for one waiting to
        // retry, a run it was asked for starts at once, if it can).
        if matches!(
            f.state,
            SyncState::Paused
                | SyncState::Held(_)
                | SyncState::Retrying(_)
                | SyncState::NeedsLogin(_)
                | SyncState::Error(_)
        ) {
            return false;
        }
        let to_start = f.runs_started == self.runs;
        let running = f.runs_started == self.runs + 1 && f.state == SyncState::Syncing;
        (to_start || running) && (self.what != Ask::SyncAnyway || f.guard.is_some())
    }
}

/// What the user asked of `f` that's still under way, if anything.
pub(crate) fn asked(f: &FolderStatus, cx: &App) -> Option<Ask> {
    status_model(cx)
        .read(cx)
        .asked
        .get(&f.id)
        .filter(|a| a.waiting(f))
        .map(|a| a.what)
}

/// Note that the user asked `what` of these folders (every folder for
/// `None`), and show it.
fn note_asked(what: Ask, folder: Option<&str>, cx: &mut App) {
    status_model(cx).update(cx, |m, cx| {
        for f in m.now.folders.iter() {
            if folder.is_none_or(|id| id == f.id) {
                m.asked.insert(
                    f.id.clone(),
                    Asked {
                        what,
                        runs: f.runs_started,
                    },
                );
            }
        }
        m.asked_revision += 1;
        cx.notify();
    });
}

/// A pause that ends by itself ([`pause_for`]). Any other pause or resume
/// cancels it.
#[derive(Default)]
struct TimedPause {
    /// Bumped by every pause and resume: a timer whose number is no longer
    /// this one was overtaken.
    generation: u64,
}

impl Global for TimedPause {}

/// Pause every folder for `how_long`, then resume them (unless the user
/// paused or resumed meanwhile).
pub(crate) fn pause_for(how_long: std::time::Duration, cx: &mut App) {
    set_all_paused(true, cx);
    let generation = cx.default_global::<TimedPause>().generation;
    let timer = cx.background_executor().timer(how_long);
    cx.spawn(async move |cx| {
        timer.await;
        cx.update(|cx| {
            if cx.default_global::<TimedPause>().generation == generation {
                tracing::info!("the timed pause is over: resuming");
                set_all_paused(false, cx);
            }
        });
    })
    .detach();
}

/// Pause or resume every folder; a failure is shown.
pub(crate) fn set_all_paused(paused: bool, cx: &mut App) {
    cx.default_global::<TimedPause>().generation += 1;
    let done = engine(cx).set_paused(None, paused);
    cx.spawn(async move |cx| {
        if let Err(e) = done.await {
            tracing::error!("pausing: {e}");
            let what = if paused { "pause" } else { "resume" };
            cx.update(|cx| {
                crate::notify::tell(
                    "pause",
                    format!("Couldn't {what} syncing"),
                    e.to_string(),
                    cx,
                );
            });
        }
    })
    .detach();
}

/// Sync `folder` (every folder for `None`) now.
pub(crate) fn sync_now(folder: Option<&str>, cx: &mut App) {
    engine(cx).sync_now(folder);
    note_asked(Ask::Sync, folder, cx);
}

/// Retry `folder`'s failed items now.
pub(crate) fn retry_now(folder: &str, cx: &mut App) {
    engine(cx).retry_now(folder);
    note_asked(Ask::Retry, Some(folder), cx);
}

/// Sync `folder` past the safety check that stopped it.
pub(crate) fn sync_anyway(folder: &str, cx: &mut App) {
    engine(cx).confirm(folder);
    note_asked(Ask::SyncAnyway, Some(folder), cx);
}

/// Download every new large folder waiting in `folder` (every folder for
/// `None`); a failure is shown.
pub(crate) fn download_waiting(folder: Option<&str>, cx: &mut App) {
    let engine = engine(cx);
    let folders: Vec<String> = status(cx)
        .folders
        .iter()
        .filter(|f| f.waiting > 0 && folder.is_none_or(|id| id == f.id))
        .map(|f| f.id.clone())
        .collect();
    cx.spawn(async move |cx| {
        for id in folders {
            if let Err(e) = engine.include_waiting(id).await {
                tracing::error!("downloading waiting folders: {e}");
                cx.update(|cx| {
                    crate::notify::tell(
                        "waiting",
                        "Couldn't download the waiting folders".into(),
                        e.to_string(),
                        cx,
                    );
                });
            }
        }
    })
    .detach();
}

/// The status entity.
pub(crate) struct StatusModel(pub(crate) Entity<Status>);

impl Global for StatusModel {}

pub(crate) fn status_model(cx: &App) -> Entity<Status> {
    cx.global::<StatusModel>().0.clone()
}

/// The status now.
pub(crate) fn status(cx: &App) -> Arc<EngineStatus> {
    status_model(cx).read(cx).now.clone()
}

/// Follow the engine's status: every change updates the entity, which
/// notifies its observers. No polling.
pub(crate) fn follow_status(engine: &EngineHandle, cx: &mut App) {
    let model = cx.new(|_| Status {
        now: engine.status_now(),
        asked: HashMap::new(),
        asked_revision: 0,
    });
    cx.set_global(StatusModel(model.clone()));
    let mut rx = engine.status();
    cx.spawn(async move |cx| {
        while rx.changed().await.is_ok() {
            let now = rx.borrow_and_update().clone();
            model.update(cx, |m, cx| {
                let asked = m.asked.len();
                m.asked
                    .retain(|id, a| now.folder(id).is_some_and(|f| a.waiting(f)));
                if m.asked.len() != asked {
                    m.asked_revision += 1;
                }
                m.now = now;
                cx.notify();
            });
        }
    })
    .detach();
}

/// Desktop settings that aren't the engine's (`<config>/desktop.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Prefs {
    /// Show OS notifications for conflicts and problems.
    pub(crate) notifications: bool,
    /// Stop a sync that would delete more than this many items on one side
    /// until the user confirms.
    pub(crate) mass_delete_max: usize,
    /// New server folders larger than this (MB) wait for the user before
    /// they are downloaded. 0: no limit.
    pub(crate) new_folder_limit_mb: u64,
    /// Don't list symbolic links as items that can't be synced (they still
    /// aren't synced).
    pub(crate) hide_symlinks: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            notifications: true,
            mass_delete_max: engine::reconcile::MassDelete::default().max_items,
            new_folder_limit_mb: engine::sync::DEFAULT_NEW_FOLDER_LIMIT / 1_000_000,
            hide_symlinks: false,
        }
    }
}

impl Prefs {
    /// Apply the engine settings to `opts`.
    pub(crate) fn apply(&self, opts: &mut engine::supervisor::EngineOptions) {
        let sync = &mut opts.runner.sync;
        sync.mass_delete.max_items = self.mass_delete_max.max(1);
        sync.new_folder_limit =
            (self.new_folder_limit_mb > 0).then(|| self.new_folder_limit_mb * 1_000_000);
        opts.hide_symlinks = self.hide_symlinks;
    }
}

/// Stop listing symbolic links as items that can't be synced, or list them
/// again: applied at once, and saved (the error is for the user).
pub(crate) fn set_hide_symlinks(hide: bool, cx: &mut App) -> Result<(), String> {
    engine(cx).set_hide_symlinks(hide);
    let prefs = cx.global_mut::<PrefsGlobal>();
    prefs.prefs.hide_symlinks = hide;
    prefs.save()
}

/// The preferences and where they're saved.
pub(crate) struct PrefsGlobal {
    pub(crate) prefs: Prefs,
    pub(crate) file: PathBuf,
}

impl Global for PrefsGlobal {}

impl PrefsGlobal {
    pub(crate) fn load(file: PathBuf) -> Self {
        let prefs = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default();
        Self { prefs, file }
    }

    /// Save them; the error says what went wrong, for the user.
    pub(crate) fn save(&self) -> Result<(), String> {
        let saved = toml::to_string_pretty(&self.prefs)
            .map_err(|e| e.to_string())
            .and_then(|text| std::fs::write(&self.file, text).map_err(|e| e.to_string()));
        saved.map_err(|e| {
            tracing::error!("saving preferences to {}: {e}", self.file.display());
            format!("Couldn't save the settings in {}: {e}", self.file.display())
        })
    }
}

/// Where things are, for the About section and the debug bundle.
#[derive(Debug, Clone)]
pub(crate) struct Paths {
    pub(crate) config_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) log_dir: PathBuf,
    /// Extra ignore patterns for every folder.
    pub(crate) ignore_file: PathBuf,
}

impl Global for Paths {}

/// The kinds of windows; at most one of each is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Popover,
    Setup,
    Settings,
    Conflicts,
    Errors,
}

#[derive(Default)]
struct Windows {
    open: HashMap<Kind, AnyWindowHandle>,
    /// Being opened (opening is async): not opened a second time meanwhile.
    opening: HashSet<Kind>,
}

impl Global for Windows {}

/// The open window of `kind`, if any.
pub(crate) fn window_of(kind: Kind, cx: &mut App) -> Option<AnyWindowHandle> {
    let handle = *cx.try_global::<Windows>()?.open.get(&kind)?;
    // Listed until it is removed, also while it is being updated (when a
    // click in it calls this), unlike a handle's `update`, which fails then.
    cx.windows()
        .iter()
        .any(|w| w.window_id() == handle.window_id())
        .then_some(handle)
}

/// Close the window of `kind`, if open. Also from inside that window (its
/// own buttons): GPUI can't update a window while it is handling an event,
/// so the closing waits until that's over.
pub(crate) fn close(kind: Kind, cx: &mut App) {
    if let Some(h) = window_of(kind, cx) {
        // Forgotten at once: a window of this kind opened right after is a
        // new one, not this one on its way out.
        cx.default_global::<Windows>().open.remove(&kind);
        close_window(h, cx);
    }
}

/// Close `window` once the event being handled, if any, is over.
pub(crate) fn close_window(window: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = window.update(cx, |_, window, _| window.remove_window());
    });
}

/// Bring the window of `kind` to the front, or open it with `build`.
/// Returns whether it was open already.
pub(crate) fn show<V: Render + 'static>(
    kind: Kind,
    options: WindowOptions,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
) -> bool {
    if let Some(h) = window_of(kind, cx) {
        cx.defer(move |cx| {
            let _ = h.update(cx, |_, window, _| window.activate_window());
            cx.activate(true);
        });
        return true;
    }
    if !cx.default_global::<Windows>().opening.insert(kind) {
        // It's coming.
        return true;
    }
    let opening = cx.open_window(options, move |window, cx| {
        let view = build(window, cx);
        cx.new(|cx| Root::new(view, window, cx))
    });
    cx.spawn(async move |cx| {
        let opened = opening.await;
        cx.update(|cx| {
            let windows = cx.default_global::<Windows>();
            windows.opening.remove(&kind);
            match opened {
                Ok(handle) => {
                    windows.open.insert(kind, handle.into());
                    cx.activate(true);
                }
                Err(e) => tracing::error!("opening the {kind:?} window: {e}"),
            }
        });
    })
    .detach();
    false
}

/// A normal titled window of `w` × `h`, centred.
pub(crate) fn window_options(title: &str, w: f32, h: f32, cx: &App) -> WindowOptions {
    WindowOptions {
        titlebar: Some(gpui::TitlebarOptions {
            title: Some(title.to_owned().into()),
            ..Default::default()
        }),
        window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::centered(
            None,
            gpui::size(gpui::px(w), gpui::px(h)),
            cx,
        ))),
        window_min_size: Some(gpui::size(gpui::px(w * 0.75), gpui::px(h * 0.75))),
        focus: true,
        show: true,
        ..Default::default()
    }
}

/// Open a folder or file with its default app; a failure is shown.
pub(crate) fn open_path(path: &Path, cx: &mut App) {
    if let Err(e) = open::that_detached(path) {
        couldnt_open(&path.display().to_string(), &e.to_string(), cx);
    }
}

/// Whether something is at `path`: a symlink counts even when what it
/// points at is gone, unlike [`Path::exists`].
pub(crate) fn is_there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Show a file in the file manager, selected where the platform can; a
/// failure is shown.
pub(crate) fn reveal(path: &Path, cx: &mut App) {
    if !is_there(path) {
        return couldnt_open(&path.display().to_string(), "it isn't there any more", cx);
    }
    #[cfg(target_os = "macos")]
    let started = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn()
        .map(drop);
    #[cfg(windows)]
    let started = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn()
        .map(drop);
    #[cfg(all(unix, not(target_os = "macos")))]
    let started = open::that_detached(path.parent().unwrap_or(path));
    if let Err(e) = started {
        couldnt_open(&path.display().to_string(), &e.to_string(), cx);
    }
}

/// Open a web address in the browser; a failure is shown.
pub(crate) fn open_url(url: &str, cx: &mut App) {
    if let Err(e) = open::that_detached(url) {
        couldnt_open(url, &e.to_string(), cx);
    }
}

fn couldnt_open(what: &str, why: &str, cx: &mut App) {
    tracing::error!("opening {what}: {why}");
    crate::notify::tell("open", format!("Couldn't open {what}"), why.to_owned(), cx);
}
