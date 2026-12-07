//! What every window shares: the engine, its status as a GPUI entity, the
//! desktop preferences, and one window of each kind.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use engine::supervisor::{EngineHandle, EngineStatus};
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
    });
    cx.set_global(StatusModel(model.clone()));
    let mut rx = engine.status();
    cx.spawn(async move |cx| {
        while rx.changed().await.is_ok() {
            let now = rx.borrow_and_update().clone();
            model.update(cx, |m, cx| {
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
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            notifications: true,
            mass_delete_max: engine::reconcile::MassDelete::default().max_items,
            new_folder_limit_mb: engine::sync::DEFAULT_NEW_FOLDER_LIMIT / 1_000_000,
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
    }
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

    pub(crate) fn save(&self) {
        let text = match toml::to_string_pretty(&self.prefs) {
            Ok(t) => t,
            Err(e) => return tracing::error!("saving preferences: {e}"),
        };
        if let Err(e) = std::fs::write(&self.file, text) {
            tracing::error!("saving preferences to {}: {e}", self.file.display());
        }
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
struct Windows(HashMap<Kind, AnyWindowHandle>);

impl Global for Windows {}

/// The open window of `kind`, if any.
pub(crate) fn window_of(kind: Kind, cx: &mut App) -> Option<AnyWindowHandle> {
    let handle = *cx.try_global::<Windows>()?.0.get(&kind)?;
    // A closed window's handle fails to update.
    handle.update(cx, |_, _, _| ()).ok().map(|()| handle)
}

/// Close the window of `kind`, if open.
pub(crate) fn close(kind: Kind, cx: &mut App) {
    if let Some(h) = window_of(kind, cx) {
        let _ = h.update(cx, |_, window, _| window.remove_window());
    }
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
        let _ = h.update(cx, |_, window, _| window.activate_window());
        cx.activate(true);
        return true;
    }
    let opening = cx.open_window(options, move |window, cx| {
        let view = build(window, cx);
        cx.new(|cx| Root::new(view, window, cx))
    });
    cx.spawn(async move |cx| match opening.await {
        Ok(handle) => cx.update(|cx| {
            cx.default_global::<Windows>().0.insert(kind, handle.into());
            cx.activate(true);
        }),
        Err(e) => tracing::error!("opening the {kind:?} window: {e}"),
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

/// Open a folder in the file manager.
pub(crate) fn open_path(path: &Path) {
    if let Err(e) = open::that_detached(path) {
        tracing::error!("opening {}: {e}", path.display());
    }
}

/// Show a file in the file manager, selected where the platform can.
pub(crate) fn reveal(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        open_path(path.parent().unwrap_or(path));
    }
}

/// Open a web address.
pub(crate) fn open_url(url: &str) {
    if let Err(e) = open::that_detached(url) {
        tracing::error!("opening {url}: {e}");
    }
}
