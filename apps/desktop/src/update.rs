//! Updates from GitHub Releases, through cargo-packager's updater.
//!
//! - A release has a `latest.json` (written by the release workflow) that
//!   names, per platform, the update file and its signature: the
//!   `.app.tar.gz` on macOS, the setup `.exe` on Windows, the `.AppImage` on
//!   Linux. The updater refuses a file whose signature doesn't match the
//!   public key built into the app ([`PUBKEY`]).
//! - Checked a minute after start and then daily, and from the tray menu.
//!   Nothing is installed without the user choosing "Install … and
//!   restart" there.
//! - Installing: the file is downloaded and verified while syncing goes on,
//!   then the engine stops, the app is replaced and started again (with
//!   `--hidden`). On Windows the installer does the replacing and restarts
//!   the app itself.
//! - Off in debug builds, in builds without a public key, and when the app
//!   doesn't run from an installed package (`cargo run`).
//!
//! The updater blocks, so checks and downloads run on their own threads and
//! report back through a channel.

use std::time::Duration;

use cargo_packager_updater::semver::Version;
use cargo_packager_updater::url::Url;
use cargo_packager_updater::{Config, Update, UpdaterBuilder};
use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{App, Global};

use crate::app;

/// Where the newest release says what it has.
const ENDPOINT: &str =
    "https://github.com/KingProNoob2/bettersync/releases/latest/download/latest.json";

/// The public half of the update signing key (`cargo packager signer
/// generate`; see docs/RELEASING.md). Empty: updates are off in this build.
const PUBKEY: &str = include_str!("../updater-key.pub");

const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);

/// Where updating stands, for the tray menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateState {
    /// Not offered in this build.
    Off,
    /// Nothing known yet, or nothing newer.
    Idle {
        /// The last check found nothing newer.
        up_to_date: bool,
    },
    Checking,
    /// This version can be installed.
    Available(String),
    /// Downloading, then installing.
    Installing,
    /// The last thing tried failed (shown; the details are in the log).
    Failed,
}

struct Updates {
    state: UpdateState,
    found: Option<Update>,
    tx: mpsc::UnboundedSender<Msg>,
}

impl Global for Updates {}

enum Msg {
    Checked {
        result: Result<Option<Box<Update>>, String>,
        /// Asked for from the menu: a failure is shown.
        asked: bool,
    },
    Downloaded(Result<Vec<u8>, String>),
    Installed(Result<(), String>),
}

/// The state now.
pub(crate) fn state(cx: &App) -> UpdateState {
    cx.try_global::<Updates>()
        .map_or(UpdateState::Off, |u| u.state.clone())
}

/// Start checking, if updates are on. Call once, after the tray is up.
pub(crate) fn install(cx: &mut App) {
    if let Err(why) = available() {
        tracing::info!("updates are off: {why}");
        return;
    }
    let (tx, mut rx) = mpsc::unbounded::<Msg>();
    cx.set_global(Updates {
        state: UpdateState::Idle { up_to_date: false },
        found: None,
        tx,
    });
    cx.spawn(async move |cx| {
        while let Some(msg) = rx.next().await {
            cx.update(|cx| handle(msg, cx));
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        let mut wait = FIRST_CHECK;
        loop {
            cx.background_executor().timer(wait).await;
            wait = CHECK_EVERY;
            cx.update(|cx| {
                // Not while something else is going on.
                if matches!(state(cx), UpdateState::Idle { .. } | UpdateState::Failed) {
                    check(false, cx);
                }
            });
        }
    })
    .detach();
}

/// The tray menu's update item was chosen.
pub(crate) fn menu_chosen(cx: &mut App) {
    match state(cx) {
        UpdateState::Available(_) => download(cx),
        UpdateState::Idle { .. } | UpdateState::Failed => check(true, cx),
        UpdateState::Off | UpdateState::Checking | UpdateState::Installing => {}
    }
}

/// Why updates can't work in this build, if they can't.
fn available() -> Result<(), String> {
    if cfg!(debug_assertions) {
        return Err("a debug build".into());
    }
    if PUBKEY.trim().is_empty() {
        return Err("no update key in this build".into());
    }
    updater().map(|_| ())
}

fn updater() -> Result<cargo_packager_updater::Updater, String> {
    let current = Version::parse(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?;
    let config = Config {
        endpoints: vec![Url::parse(ENDPOINT).map_err(|e| e.to_string())?],
        pubkey: PUBKEY.trim().to_owned(),
        windows: None,
    };
    UpdaterBuilder::new(current, config)
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("not an installed app ({e})"))
}

fn set(state: UpdateState, cx: &mut App) {
    if let Some(u) = cx.try_global::<Updates>()
        && u.state == state
    {
        return;
    }
    cx.global_mut::<Updates>().state = state;
    crate::tray::refresh(cx);
}

fn sender(cx: &App) -> mpsc::UnboundedSender<Msg> {
    cx.global::<Updates>().tx.clone()
}

fn check(asked: bool, cx: &mut App) {
    set(UpdateState::Checking, cx);
    let tx = sender(cx);
    std::thread::spawn(move || {
        let result = updater().and_then(|u| {
            u.check()
                .map(|found| found.map(Box::new))
                .map_err(|e| e.to_string())
        });
        let _ = tx.unbounded_send(Msg::Checked { result, asked });
    });
}

fn download(cx: &mut App) {
    let Some(update) = cx.global::<Updates>().found.clone() else {
        return;
    };
    set(UpdateState::Installing, cx);
    let tx = sender(cx);
    std::thread::spawn(move || {
        // Verified against the signature before it's returned.
        let bytes = update.download().map_err(|e| e.to_string());
        let _ = tx.unbounded_send(Msg::Downloaded(bytes));
    });
}

fn handle(msg: Msg, cx: &mut App) {
    match msg {
        Msg::Checked { result, asked } => match result {
            Ok(Some(update)) => {
                tracing::info!(version = %update.version, "an update is available");
                let version = update.version.clone();
                cx.global_mut::<Updates>().found = Some(*update);
                set(UpdateState::Available(version), cx);
            }
            Ok(None) => {
                tracing::info!("no update available");
                set(UpdateState::Idle { up_to_date: true }, cx);
            }
            Err(e) => {
                tracing::warn!("checking for updates: {e}");
                // A failed background check (offline) isn't worth showing.
                let shown = if asked {
                    UpdateState::Failed
                } else {
                    UpdateState::Idle { up_to_date: false }
                };
                set(shown, cx);
            }
        },
        Msg::Downloaded(Err(e)) => {
            tracing::error!("downloading the update: {e}");
            set(UpdateState::Failed, cx);
        }
        Msg::Downloaded(Ok(bytes)) => {
            let Some(update) = cx.global::<Updates>().found.clone() else {
                return;
            };
            tracing::info!(version = %update.version, "installing the update");
            // Stop syncing first: on Windows the installer ends this process.
            app::engine(cx).shutdown();
            let tx = sender(cx);
            std::thread::spawn(move || {
                // Let the runs that were going unwind.
                std::thread::sleep(Duration::from_millis(500));
                let result = update
                    .install(bytes)
                    .map_err(|e| e.to_string())
                    .and_then(|()| relaunch_when_gone(&update));
                let _ = tx.unbounded_send(Msg::Installed(result));
            });
        }
        Msg::Installed(Ok(())) => {
            tracing::info!("update installed; restarting");
            crate::quit(cx);
        }
        Msg::Installed(Err(e)) => {
            // Syncing has stopped: the user has to start the app again.
            tracing::error!("installing the update: {e}");
            set(UpdateState::Failed, cx);
        }
    }
}

/// Start the updated app once this process has exited (only one may run).
fn relaunch_when_gone(update: &Update) -> Result<(), String> {
    let pid = std::process::id().to_string();
    let wait = r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done"#;
    let script = if cfg!(target_os = "macos") {
        format!(r#"{wait}; exec open "$0" --args --hidden"#)
    } else if cfg!(target_os = "linux") {
        format!(r#"{wait}; exec "$0" --hidden"#)
    } else {
        // Windows: the installer starts the new version.
        return Ok(());
    };
    // macOS: the .app; Linux: the AppImage.
    let target = std::env::var_os("APPIMAGE")
        .filter(|_| cfg!(target_os = "linux"))
        .map_or_else(|| update.extract_path.clone(), Into::into);
    std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg(target)
        .arg(pid)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("restarting: {e}"))
}
