//! BetterSync desktop app: a tray icon, a popover and a few windows around
//! the sync engine.
//!
//! One process: the engine runs on its own tokio runtime behind an
//! [`EngineHandle`](engine::EngineHandle); GPUI owns the main thread. The
//! app lives in the tray (no Dock icon on macOS); windows are opened on
//! demand and removed when closed.

// No extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod debug_bundle;
mod folder_tree;
mod format;
mod issues;
mod latest;
mod notify;
mod popover;
mod settings;
mod setup;
mod tray;
mod tray_image;
mod update;

use std::io::Write;
use std::process::ExitCode;

use engine::backend::DavBackend;
use engine::supervisor::{EngineHandle, EngineOptions};
use gpui::{App, KeyBinding, actions};
use platform::{AppDirs, LogOptions, Secrets};

actions!(bettersync, [Quit, CloseWindow]);

/// Longest the app waits for syncing to stop when it quits (GPUI allows
/// its quit hooks less than this).
const QUIT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

fn main() -> ExitCode {
    let dirs = match AppDirs::resolve() {
        Ok(d) => d,
        Err(err) => return fail(&format!("could not resolve app directories: {err}")),
    };
    if let Err(err) = dirs.ensure() {
        return fail(&format!("could not create app directories: {err}"));
    }

    let mut log_opts = LogOptions::new(&dirs.logs, "bettersync");
    if cfg!(debug_assertions) {
        log_opts.stderr_filter = Some("info".into());
    }
    let log_guard = match platform::logging::init(&log_opts) {
        Ok(g) => g,
        Err(err) => return fail(&format!("could not set up logging: {err}")),
    };
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        ?dirs,
        "BetterSync starting"
    );

    // One app per user: a second start shows the running one.
    let instance = match platform::instance::acquire(&dirs.data) {
        Ok(platform::instance::Acquired::First(i)) => i,
        Ok(platform::instance::Acquired::Running) => {
            tracing::info!("BetterSync is running already; asked it to show itself");
            return ExitCode::SUCCESS;
        }
        Err(err) => return fail(&format!("could not check for a running BetterSync: {err}")),
    };

    let prefs = app::PrefsGlobal::load(dirs.config.join("desktop.toml"));
    let ignore_file = dirs.config.join("sync-exclude.lst");
    let mut opts = EngineOptions::new(dirs.config_file(), dirs.data.clone());
    opts.ignore_file = Some(ignore_file.clone());
    // No synced folder may hold these (nor the config and data folders).
    opts.own_dirs = vec![dirs.logs.clone(), dirs.cache.clone()];
    prefs.prefs.apply(&mut opts);
    let engine = match EngineHandle::start(DavBackend::new(Secrets::for_dirs(&dirs)), opts) {
        Ok(e) => e,
        Err(err) => return fail(&format!("could not start the sync engine: {err}")),
    };

    let start_hidden = std::env::args().skip(1).any(|a| a == "--hidden");
    let paths = app::Paths {
        config_dir: dirs.config.clone(),
        data_dir: dirs.data.clone(),
        log_dir: dirs.logs.clone(),
        ignore_file,
    };

    let application = gpui_platform::application().with_assets(gpui_kit_assets::Assets);
    application.run(move |cx: &mut App| {
        // On macOS the process ends inside the platform's terminate handler,
        // so `run` never returns and nothing after it runs. Stop the engine
        // and flush the log here, in GPUI's quit hook. GPUI waits for it a
        // short while only (200 ms): a run that doesn't end in time is cut
        // off, as in a crash, and the next one recovers.
        let mut log_guard = Some(log_guard);
        let stopping = engine.clone();
        cx.on_app_quit(move |_| {
            tracing::info!("BetterSync exiting");
            let stopped = stopping.stop(QUIT_WAIT);
            let log_guard = log_guard.take();
            async move {
                stopped.await;
                tracing::info!("syncing stopped");
                drop(log_guard);
            }
        })
        .detach();

        // A tray app: no Dock icon or app menu on macOS. Debug builds can
        // stay a regular app, for UI automation that only sees those.
        if cfg!(debug_assertions) && std::env::var_os("BETTERSYNC_IN_DOCK").is_some() {
            cx.set_activation_policy(gpui::ActivationPolicy::Regular);
        } else {
            cx.set_activation_policy(gpui::ActivationPolicy::Accessory);
        }

        gpui_component::init(cx);
        // Light or dark, as the system is; windows follow later changes.
        gpui_component::Theme::sync_system_appearance(None, cx);
        cx.set_global(paths);
        cx.set_global(prefs);
        app::follow_status(&engine, cx);
        cx.set_global(app::Engine(engine.clone()));

        // ⌘ on macOS, Ctrl elsewhere. (gpui's `secondary-` needs the OS
        // passed in, which `KeyBinding::new` doesn't.)
        let (quit_key, close_key) = if cfg!(target_os = "macos") {
            ("cmd-q", "cmd-w")
        } else {
            ("ctrl-q", "ctrl-w")
        };
        cx.bind_keys([
            KeyBinding::new(quit_key, Quit, None),
            KeyBinding::new(close_key, CloseWindow, None),
        ]);
        cx.on_action(|_: &Quit, cx| quit(cx));
        cx.on_action(|_: &CloseWindow, cx| {
            if let Some(w) = cx.active_window() {
                // The window is busy with the key press until this returns.
                app::close_window(w, cx);
            }
        });

        // Before the tray, which offers updates only if they're on.
        update::install(cx);
        let tray = match tray::install(cx) {
            Ok(()) => {
                tracing::info!("tray icon installed");
                true
            }
            Err(err) => {
                tracing::error!(%err, "could not create the tray icon");
                false
            }
        };
        notify::install(&engine, cx);

        // Another start of the app shows this one.
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
        instance.listen(move || {
            let _ = tx.unbounded_send(());
        });
        cx.spawn(async move |cx| {
            use futures::StreamExt;
            while rx.next().await.is_some() {
                cx.update(show_main);
            }
        })
        .detach();

        // `--hidden` (start at login): the tray only, unless setup is due,
        // or there's no tray icon to open anything from.
        let unset = engine.config().accounts.is_empty();
        if unset || !start_hidden || !tray {
            show_main(cx);
        }
    });

    ExitCode::SUCCESS
}

/// What "open BetterSync" shows: the setup wizard until there's a folder,
/// then the settings.
fn show_main(cx: &mut App) {
    let cfg = app::engine(cx).config();
    if cfg.accounts.iter().all(|a| a.folders.is_empty()) {
        setup::open(cx);
    } else {
        settings::open(cx);
    }
}

pub(crate) fn quit(cx: &mut App) {
    tracing::info!("quit requested");
    cx.quit();
}

fn fail(msg: &str) -> ExitCode {
    // stderr is the only channel left if logging itself failed.
    let _ = writeln!(std::io::stderr(), "error: {msg}");
    ExitCode::FAILURE
}
