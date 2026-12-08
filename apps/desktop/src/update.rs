//! Updates from GitHub Releases, through cargo-packager's updater.
//!
//! - A release has a `latest.json` (written by the release workflow) that
//!   names, per platform, the update file and its signature: the
//!   `.app.tar.gz` on macOS, the setup `.exe` on Windows, the `.AppImage` on
//!   Linux. The updater refuses a file whose signature doesn't match the
//!   public key built into the app ([`PUBKEY`]).
//! - Checked a minute after start and then daily, and from the tray menu.
//!   Nothing is installed without the user choosing "Install … and
//!   restart" there. A found update doesn't stop the daily checks: a newer
//!   release replaces it.
//! - Installing: the file is downloaded, verified and put in place while
//!   syncing goes on; then the app quits (stopping the engine) and starts
//!   again (with `--hidden`). On Windows the engine stops first, and the
//!   installer does the replacing and restarts the app. If the install
//!   fails there, the app starts again (so syncing does) and shows the
//!   failure in the tray menu.
//! - Off in debug builds, in builds without a public key, and unless the
//!   app runs from an installed package ([`installed`]): a `.app` outside
//!   the disk image on macOS, the AppImage on Linux, the installer's folder
//!   on Windows.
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

/// Passed to the app started again after a failed install on Windows: it
/// starts with the update shown as failed.
pub(crate) const UPDATE_FAILED_ARG: &str = "--update-failed";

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
    let failed_before = std::env::args().skip(1).any(|a| a == UPDATE_FAILED_ARG);
    cx.set_global(Updates {
        state: if failed_before {
            UpdateState::Failed
        } else {
            UpdateState::Idle { up_to_date: false }
        },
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
            cx.update(|cx| match state(cx) {
                UpdateState::Idle { .. } | UpdateState::Failed => check(false, cx),
                // A newer release may be out since: look again, quietly.
                UpdateState::Available(_) => check_quietly(cx),
                // Not while something else is going on.
                UpdateState::Off | UpdateState::Checking | UpdateState::Installing => {}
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
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    installed(
        &exe,
        std::env::var_os("APPIMAGE")
            .filter(|a| !a.is_empty())
            .is_some(),
    )?;
    updater().map(|_| ())
}

/// Whether `exe` runs from a package the updater can replace. Anything
/// else is refused: the updater replaces the executable's whole folder
/// (macOS), so a bare build in `target/release` or `~/.cargo/bin` would
/// lose that folder.
fn installed(exe: &std::path::Path, appimage: bool) -> Result<(), String> {
    let path = exe.to_string_lossy();
    if cfg!(target_os = "macos") {
        if !path.contains(".app/Contents/MacOS/") {
            return Err("not running from BetterSync.app".into());
        }
        // Read-only places: the disk image, or Gatekeeper's copy of an app
        // that wasn't moved out of Downloads.
        if path.starts_with("/Volumes/") || path.contains("/AppTranslocation/") {
            return Err("running from the disk image or a temporary copy; \
                        move BetterSync to Applications"
                .into());
        }
    } else if cfg!(target_os = "linux") {
        if !appimage {
            return Err(
                "not running from the AppImage (a .deb is updated with its package)".into(),
            );
        }
    } else if cfg!(windows) {
        let uninstaller = exe.parent().map(|d| d.join("uninstall.exe"));
        if !uninstaller.is_some_and(|u| u.is_file()) {
            return Err("not installed with the installer".into());
        }
    }
    Ok(())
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
    start_check(asked, cx);
}

/// Check without showing it: the found update stays offered meanwhile.
fn check_quietly(cx: &mut App) {
    start_check(false, cx);
}

fn start_check(asked: bool, cx: &mut App) {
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
        Msg::Checked { result, asked } => {
            let found = match &result {
                Ok(Some(update)) => {
                    tracing::info!(version = %update.version, "an update is available");
                    Found::Version(update.version.clone())
                }
                Ok(None) => {
                    tracing::info!("no update available");
                    Found::Nothing
                }
                Err(e) => {
                    tracing::warn!("checking for updates: {e}");
                    Found::Error
                }
            };
            // Asked for from the menu, which is closed by now: say how it
            // went.
            if asked {
                let (title, body) = match (&found, &result) {
                    (Found::Version(v), _) => (
                        format!("BetterSync {v} is available"),
                        format!(
                            "Choose \u{201c}Install BetterSync {v} and restart\u{201d} in the \
                             menu bar menu."
                        ),
                    ),
                    (Found::Nothing, _) => (
                        "BetterSync is up to date".to_owned(),
                        format!("You have version {}.", env!("CARGO_PKG_VERSION")),
                    ),
                    (Found::Error, Err(e)) => ("Couldn't check for updates".to_owned(), e.clone()),
                    (Found::Error, Ok(_)) => {
                        ("Couldn't check for updates".to_owned(), String::new())
                    }
                };
                crate::notify::tell("update", title, body, cx);
            }
            let Some(next) = after_check(&state(cx), found, asked) else {
                return;
            };
            if let (UpdateState::Available(_), Ok(Some(update))) = (&next, result) {
                cx.global_mut::<Updates>().found = Some(*update);
            }
            set(next, cx);
        }
        Msg::Downloaded(Err(e)) => {
            tracing::error!("downloading the update: {e}");
            crate::notify::tell(
                "update",
                "The update couldn't be downloaded".into(),
                format!("{e}. Syncing goes on with this version."),
                cx,
            );
            set(UpdateState::Failed, cx);
        }
        Msg::Downloaded(Ok(bytes)) => {
            let Some(update) = cx.global::<Updates>().found.clone() else {
                return;
            };
            tracing::info!(version = %update.version, "installing the update");
            // On Windows the installer ends this process: stop syncing
            // first. Elsewhere the files are replaced while syncing goes on,
            // and it stops when the app quits, so a failed install leaves
            // it running.
            let stopped = cfg!(windows).then(|| app::engine(cx).stop(Duration::from_secs(5)));
            let tx = sender(cx);
            std::thread::spawn(move || {
                if let Some(stopped) = stopped {
                    // Let the runs that were going end, their journals
                    // closed.
                    futures::executor::block_on(stopped);
                }
                // The Windows install panics if PowerShell doesn't start:
                // report that as a failure too.
                let installed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    update.install(bytes).map_err(|e| e.to_string())
                }))
                .unwrap_or_else(|_| Err("the installer didn't start".into()));
                let result = installed.and_then(|()| relaunch_when_gone(&update));
                let _ = tx.unbounded_send(Msg::Installed(result));
            });
        }
        Msg::Installed(Ok(())) => {
            tracing::info!("update installed; restarting");
            crate::quit(cx);
        }
        Msg::Installed(Err(e)) => {
            tracing::error!("installing the update: {e}");
            // Syncing goes on, except on Windows, where it stopped for the
            // installer. The engine can't start again in this process:
            // start the app again, which shows that the update failed.
            if cfg!(windows) {
                match restart_after_failed_install() {
                    Ok(()) => return crate::quit(cx),
                    Err(e) => tracing::error!("syncing stays stopped until restart: {e}"),
                }
            }
            crate::notify::tell(
                "update",
                "The update couldn't be installed".into(),
                if cfg!(windows) {
                    format!("{e}. Start BetterSync again to keep syncing.")
                } else {
                    format!("{e}. Syncing goes on with this version.")
                },
                cx,
            );
            set(UpdateState::Failed, cx);
        }
    }
}

/// What a check found, without the update itself.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    Version(String),
    Nothing,
    Error,
}

/// The state after a check, or `None` to leave it as it is.
fn after_check(now: &UpdateState, found: Found, asked: bool) -> Option<UpdateState> {
    match (now, found) {
        // An install began meanwhile: it goes on with what it has.
        (UpdateState::Installing | UpdateState::Off, _) => None,
        (_, Found::Version(v)) => Some(UpdateState::Available(v)),
        // A quiet check of an offered update: keep offering it. (Nothing
        // newer can mean the release was pulled, but the found one is
        // still signed and newer than this version.)
        (UpdateState::Available(_), Found::Nothing | Found::Error) => None,
        (_, Found::Nothing) => Some(UpdateState::Idle { up_to_date: true }),
        // A failed background check (offline) isn't worth showing.
        (_, Found::Error) if asked => Some(UpdateState::Failed),
        (_, Found::Error) => Some(UpdateState::Idle { up_to_date: false }),
    }
}

/// Windows, after a failed install: start this app again once this
/// process has exited (only one may run), showing the update as failed.
fn restart_after_failed_install() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let powershell = std::env::var("SYSTEMROOT").map_or_else(
        |_| "powershell.exe".to_owned(),
        |root| format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
    );
    let mut cmd = std::process::Command::new(powershell);
    cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command"])
        .arg(restart_script(&exe, std::process::id()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("starting the app again: {e}"))
}

/// The PowerShell that waits for process `pid` to end (a minute at most)
/// and starts `exe` hidden, with the update shown as failed.
fn restart_script(exe: &std::path::Path, pid: u32) -> String {
    // In single quotes, PowerShell takes everything literally but `'`,
    // which is written twice.
    let exe = exe.to_string_lossy().replace('\'', "''");
    format!(
        "Wait-Process -Id {pid} -Timeout 60 -ErrorAction SilentlyContinue; \
         Start-Process -FilePath '{exe}' -ArgumentList '--hidden','{UPDATE_FAILED_ARG}'"
    )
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use super::installed;
    use super::{Found, UpdateState, after_check, restart_script};

    #[test]
    fn a_found_update_is_replaced_by_a_newer_one() {
        let offered = UpdateState::Available("1.1.0".into());
        assert_eq!(
            after_check(&offered, Found::Version("1.2.0".into()), false),
            Some(UpdateState::Available("1.2.0".into()))
        );
        // Offline, or nothing newer: the found one stays offered.
        assert_eq!(after_check(&offered, Found::Error, false), None);
        assert_eq!(after_check(&offered, Found::Nothing, false), None);
    }

    #[test]
    fn a_check_doesnt_disturb_an_install() {
        let found = Found::Version("1.2.0".into());
        assert_eq!(after_check(&UpdateState::Installing, found, false), None);
    }

    #[test]
    fn check_results() {
        let checking = UpdateState::Checking;
        assert_eq!(
            after_check(&checking, Found::Nothing, false),
            Some(UpdateState::Idle { up_to_date: true })
        );
        assert_eq!(
            after_check(&checking, Found::Error, true),
            Some(UpdateState::Failed)
        );
        assert_eq!(
            after_check(&checking, Found::Error, false),
            Some(UpdateState::Idle { up_to_date: false })
        );
    }

    #[test]
    fn the_restart_script_quotes_the_path() {
        let script = restart_script(Path::new(r"C:\Users\O'Neil\BetterSync\bettersync.exe"), 42);
        assert!(script.starts_with("Wait-Process -Id 42 "));
        assert!(script.contains(r"-FilePath 'C:\Users\O''Neil\BetterSync\bettersync.exe'"));
        assert!(script.ends_with("-ArgumentList '--hidden','--update-failed'"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn only_an_installed_app_updates() {
        let ok = |p: &str| installed(Path::new(p), false).is_ok();
        assert!(ok("/Applications/BetterSync.app/Contents/MacOS/bettersync"));
        assert!(ok(
            "/Users/a/Applications/BetterSync.app/Contents/MacOS/bettersync"
        ));
        assert!(!ok("/Users/a/src/bettersync/target/release/bettersync"));
        assert!(!ok("/Users/a/.cargo/bin/bettersync"));
        assert!(!ok(
            "/Volumes/BetterSync/BetterSync.app/Contents/MacOS/bettersync"
        ));
        assert!(!ok(
            "/private/var/folders/x/AppTranslocation/1234/d/BetterSync.app/Contents/MacOS/bettersync"
        ));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn only_an_appimage_updates() {
        assert!(installed(Path::new("/tmp/.mount_x/usr/bin/bettersync"), true).is_ok());
        assert!(installed(Path::new("/usr/bin/bettersync"), false).is_err());
    }
}
