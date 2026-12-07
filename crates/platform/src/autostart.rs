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

use std::path::{Path, PathBuf};

/// The name the entry is stored under.
const ID: &str = "dev.bettersync.BetterSync";

/// Whether the app starts at login.
pub fn is_enabled() -> bool {
    #[cfg(windows)]
    {
        windows::query().unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        entry_file().is_some_and(|f| f.exists())
    }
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
    #[cfg(windows)]
    {
        windows::set(enabled, exe)
    }
    #[cfg(not(windows))]
    {
        let file = entry_file().ok_or_else(|| std::io::Error::other("no home folder"))?;
        if !enabled {
            return match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&file, entry(exe))
    }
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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn the_launch_agent_starts_hidden() {
        let plist = super::entry(std::path::Path::new("/Applications/Better & Sync.app/x"));
        assert!(plist.contains("<string>/Applications/Better &amp; Sync.app/x</string>"));
        assert!(plist.contains("<string>--hidden</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
    }
}
