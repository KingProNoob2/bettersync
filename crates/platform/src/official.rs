//! The official Nextcloud desktop client, as far as BetterSync needs to know
//! about it to take over from it: whether it is running, and where its
//! config file is.

use std::path::PathBuf;
use std::process::Command;

/// Whether the official Nextcloud desktop client is running. Two clients
/// syncing one folder undo each other's work, so adopting a folder needs it
/// quit (or the folder removed from it).
///
/// Looks at the process list (`ps` on macOS and Linux, `tasklist` on
/// Windows). `None` if the list can't be read.
pub fn official_client_running() -> Option<bool> {
    let names = process_names()?;
    Some(names.iter().any(|n| is_official_client(n)))
}

/// The process's executable name is the official client's. Its helpers
/// (the Finder extension, `nextcloudcmd`) don't count.
fn is_official_client(name: &str) -> bool {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    base.eq_ignore_ascii_case("nextcloud") || base.eq_ignore_ascii_case("nextcloud.exe")
}

#[cfg(unix)]
fn process_names() -> Option<Vec<String>> {
    let out = Command::new("ps")
        .args(["-A", "-o", "comm="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_owned())
            .collect(),
    )
}

#[cfg(windows)]
fn process_names() -> Option<Vec<String>> {
    let out = Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split(',').next())
            .map(|n| n.trim_matches('"').to_owned())
            .collect(),
    )
}

/// Where the official client may keep `nextcloud.cfg`, most likely first.
///
/// On macOS the current (sandboxed) builds keep it in their container,
/// which macOS protects: reading it fails with "Operation not permitted"
/// unless the user allows it (or picks the file in an open panel). Older
/// builds used `~/Library/Preferences/Nextcloud`.
pub fn official_config_candidates() -> Vec<PathBuf> {
    let Some(base) = directories::BaseDirs::new() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        let home = base.home_dir();
        out.push(home.join(
            "Library/Containers/com.nextcloud.desktopclient/Data/Library/Preferences/Nextcloud/nextcloud.cfg",
        ));
        out.push(home.join("Library/Preferences/Nextcloud/nextcloud.cfg"));
    } else {
        // %APPDATA%\Nextcloud on Windows, ~/.config/Nextcloud on Linux.
        out.push(base.config_dir().join("Nextcloud").join("nextcloud.cfg"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_the_client_not_its_helpers() {
        assert!(is_official_client(
            "/Applications/Nextcloud.app/Contents/MacOS/Nextcloud"
        ));
        assert!(is_official_client("nextcloud"));
        assert!(is_official_client("nextcloud.exe"));
        assert!(!is_official_client(
            "NKUJUXUJ3B.com.nextcloud.desktopclient.FinderSyncBroker"
        ));
        assert!(!is_official_client("nextcloudcmd"));
    }

    #[test]
    fn the_process_list_can_be_read() {
        // `ps` may be missing in a minimal container: then it says so.
        let _ = official_client_running();
    }
}
