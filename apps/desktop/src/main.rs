//! BetterSync desktop app: a GPUI window and a tray icon around the sync engine.
//!
//! Phase 0 proves the plumbing: logging, a GPUI window, a tray icon whose menu
//! drives the app, and closing the window without quitting (the app lives in
//! the tray). The engine handle and real screens arrive in Phase 8.

// No extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod main_window;
mod tray;
mod tray_image;

use std::io::Write;
use std::process::ExitCode;

use gpui::{App, Application, Global, KeyBinding, Menu, MenuItem, SharedString, actions};
use platform::{AppDirs, LogOptions};

actions!(bettersync, [Quit, CloseWindow]);

/// Static information about the running app, shown in the main window.
#[derive(Debug, Clone)]
pub(crate) struct AppInfo {
    pub(crate) version: SharedString,
    pub(crate) user_agent: SharedString,
    pub(crate) log_dir: SharedString,
}

impl Global for AppInfo {}

fn main() -> ExitCode {
    let dirs = match AppDirs::resolve() {
        Ok(d) => d,
        Err(err) => return fail(&format!("could not resolve app directories: {err}")),
    };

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

    let info = AppInfo {
        version: env!("CARGO_PKG_VERSION").into(),
        user_agent: nc_api::user_agent().into(),
        log_dir: dirs.logs.display().to_string().into(),
    };

    let start_hidden = std::env::args().skip(1).any(|a| a == "--hidden");

    let app = Application::new();
    // Closing the last window keeps the app running in the tray. Clicking
    // the Dock icon (macOS) brings the window back.
    app.on_reopen(main_window::open_or_focus);
    app.run(move |cx: &mut App| {
        cx.set_global(info);

        // On macOS the process ends inside the platform's terminate handler,
        // so `run` never returns and nothing after it runs. Flush the log
        // here, in GPUI's quit hook, or the last lines are lost.
        let mut log_guard = Some(log_guard);
        cx.on_app_quit(move |_| {
            tracing::info!("BetterSync exiting");
            drop(log_guard.take());
            async {}
        })
        .detach();

        cx.bind_keys([
            KeyBinding::new("secondary-q", Quit, None),
            KeyBinding::new("secondary-w", CloseWindow, None),
        ]);
        cx.on_action(|_: &Quit, cx| quit(cx));
        cx.set_menus(vec![Menu {
            name: "BetterSync".into(),
            items: vec![MenuItem::action("Quit BetterSync", Quit)],
        }]);

        match tray::install(cx) {
            Ok(()) => tracing::info!("tray icon installed"),
            // Not fatal: the window still works, and Quit is in the app menu.
            Err(err) => tracing::error!(%err, "could not create the tray icon"),
        }

        // `--hidden`: start in the tray only (used for start at login).
        if !start_hidden {
            main_window::open_or_focus(cx);
        }
    });

    ExitCode::SUCCESS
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
