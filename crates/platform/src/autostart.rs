//! Starting the app when the user logs in.
//!
//! - **macOS:** a LaunchAgent (`~/Library/LaunchAgents/<id>.plist`). It
//!   works for unbundled builds too; a bundled, signed app can switch to
//!   `SMAppService` once releases are signed.
//! - **Windows:** a value under `HKCU\…\CurrentVersion\Run`, set with
//!   `reg.exe`.
//! - **Linux:** an XDG autostart entry (`~/.config/autostart`).
//!
//! The app is started with `--hidden`, so it goes straight to the tray.
//!
//! An entry that starts another copy of the app, or one that isn't there
//! any more (the app was moved), counts as off on macOS and Linux. On macOS
//! an app run from the disk image or from Gatekeeper's temporary copy
//! (App Translocation) can't be set to start: that path is gone after a
//! reboot.

use std::path::{Path, PathBuf};

/// The name the entry is stored under on macOS and Linux (Windows has its
/// own, `windows::NAME`).
#[cfg(not(windows))]
const ID: &str = "dev.bettersync.BetterSync";

/// Whether the app starts at login: this copy of it, on macOS and Linux.
pub fn is_enabled() -> bool {
    #[cfg(windows)]
    {
        windows::query().unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        match (entry_file(), this_app()) {
            (Some(file), Ok(app)) => is_enabled_at(&file, &app),
            _ => false,
        }
    }
}

/// Whether the entry `file` starts `app`, and `app` is there.
#[cfg(not(windows))]
fn is_enabled_at(file: &Path, app: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(file) else {
        return false;
    };
    program(&text).is_some_and(|p| Path::new(&p) == app) && app.exists()
}

/// The program to start at login: this one, or on Linux the AppImage it
/// runs from (the running copy is in a temporary mount that is gone after a
/// reboot).
pub fn this_app() -> std::io::Result<PathBuf> {
    if cfg!(target_os = "linux")
        && let Some(appimage) = std::env::var_os("APPIMAGE").filter(|p| !p.is_empty())
    {
        return Ok(appimage.into());
    }
    std::env::current_exe()
}

/// Start `exe` (this app) at login, or stop doing so.
pub fn set_enabled(enabled: bool, exe: &Path) -> std::io::Result<()> {
    if enabled {
        lasting(exe)?;
    }
    #[cfg(windows)]
    {
        windows::set(enabled, exe)
    }
    #[cfg(not(windows))]
    {
        let file = entry_file().ok_or_else(|| std::io::Error::other("no home folder"))?;
        set_enabled_at(&file, enabled, exe)
    }
}

#[cfg(not(windows))]
fn set_enabled_at(file: &Path, enabled: bool, exe: &Path) -> std::io::Result<()> {
    if !enabled {
        return match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, entry(exe))
}

/// Refuses an app that runs from where it won't be after a reboot (macOS):
/// the disk image, or Gatekeeper's temporary copy of an app that wasn't
/// moved out of Downloads.
fn lasting(exe: &Path) -> std::io::Result<()> {
    let path = exe.to_string_lossy();
    if cfg!(target_os = "macos")
        && (path.starts_with("/Volumes/") || path.contains("/AppTranslocation/"))
    {
        return Err(std::io::Error::other(
            "BetterSync runs from the disk image or a temporary copy. \
             Move it to the Applications folder, open it from there, then turn this on.",
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn entry_file() -> Option<PathBuf> {
    let base = directories::BaseDirs::new()?;
    if cfg!(target_os = "macos") {
        Some(
            base.home_dir()
                .join("Library/LaunchAgents")
                .join(format!("{ID}.plist")),
        )
    } else {
        Some(
            base.config_dir()
                .join("autostart")
                .join("bettersync.desktop"),
        )
    }
}

#[cfg(target_os = "macos")]
fn entry(exe: &Path) -> String {
    let exe = xml_escape(&exe.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{ID}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--hidden</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
fn entry(exe: &Path) -> String {
    // Exec quoting (Desktop Entry spec): quote the path, escape `"`, `` ` ``,
    // `$` and `\`.
    let mut quoted = String::new();
    for c in exe.display().to_string().chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    format!(
        "[Desktop Entry]\nType=Application\nName=BetterSync\nExec=\"{quoted}\" --hidden\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// The program a LaunchAgent starts: the first of its `ProgramArguments`.
#[cfg(target_os = "macos")]
fn program(plist: &str) -> Option<String> {
    let (_, rest) = plist.split_once("<key>ProgramArguments</key>")?;
    let (_, rest) = rest.split_once("<string>")?;
    let (exe, _) = rest.split_once("</string>")?;
    Some(
        exe.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

/// The program a desktop entry starts: the quoted first word of `Exec`.
#[cfg(all(unix, not(target_os = "macos")))]
fn program(desktop: &str) -> Option<String> {
    let exec = desktop.lines().find_map(|l| l.strip_prefix("Exec="))?;
    let mut chars = exec.strip_prefix('"')?.chars();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => out.push(chars.next()?),
            c => out.push(c),
        }
    }
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(windows)]
mod windows {
    use std::path::Path;
    use std::process::Command;

    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "BetterSync";

    pub(super) fn query() -> std::io::Result<bool> {
        let out = Command::new("reg")
            .args(["query", KEY, "/v", NAME])
            .output()?;
        Ok(out.status.success())
    }

    pub(super) fn set(enabled: bool, exe: &Path) -> std::io::Result<()> {
        let status = if enabled {
            let value = format!("\"{}\" --hidden", exe.display());
            Command::new("reg")
                .args(["add", KEY, "/v", NAME, "/t", "REG_SZ", "/d", &value, "/f"])
                .status()?
        } else {
            if !query()? {
                return Ok(());
            }
            Command::new("reg")
                .args(["delete", KEY, "/v", NAME, "/f"])
                .status()?
        };
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("reg.exe failed: {status}")))
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use std::path::Path;

    use super::{is_enabled_at, program, set_enabled_at};

    #[test]
    fn the_entry_names_the_program() {
        for exe in [
            "/Applications/Better & Sync.app/Contents/MacOS/bettersync",
            "/home/a/Apps/Better \"$ync\" `x` \\.AppImage",
            "/opt/<b>/bettersync",
        ] {
            assert_eq!(program(&super::entry(Path::new(exe))).as_deref(), Some(exe));
        }
    }

    #[test]
    fn only_an_entry_for_this_app_counts() {
        // Never the real LaunchAgents or autostart folder.
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("agents/entry");
        let app = tmp.path().join("BetterSync");
        std::fs::write(&app, "").unwrap();
        let other = tmp.path().join("Old/BetterSync");

        assert!(!is_enabled_at(&file, &app), "no entry");
        set_enabled_at(&file, true, &app).unwrap();
        assert!(is_enabled_at(&file, &app));

        // An entry for a copy elsewhere (moved, or the disk image).
        set_enabled_at(&file, true, &other).unwrap();
        assert!(!is_enabled_at(&file, &app));
        assert!(!is_enabled_at(&file, &other), "a program that's gone");

        set_enabled_at(&file, false, &app).unwrap();
        assert!(!file.exists());
        set_enabled_at(&file, false, &app).unwrap();
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn an_app_that_goes_away_isnt_started_at_login() {
        let refused = |p: &str| super::lasting(Path::new(p)).is_err();
        assert!(refused(
            "/Volumes/BetterSync/BetterSync.app/Contents/MacOS/bettersync"
        ));
        assert!(refused(
            "/private/var/folders/x/T/AppTranslocation/1234/d/BetterSync.app/Contents/MacOS/bettersync"
        ));
        assert!(!refused(
            "/Applications/BetterSync.app/Contents/MacOS/bettersync"
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_launch_agent_starts_hidden() {
        let plist = super::entry(std::path::Path::new("/Applications/Better & Sync.app/x"));
        assert!(plist.contains("<string>/Applications/Better &amp; Sync.app/x</string>"));
        assert!(plist.contains("<string>--hidden</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
    }
}
