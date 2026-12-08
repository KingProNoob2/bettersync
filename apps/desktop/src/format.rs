//! Words and numbers for the UI.

use std::time::{SystemTime, UNIX_EPOCH};

use engine::supervisor::{ActivityKind, EngineStatus, FolderStatus, Overall, SyncState};

/// `1.5 MB`, decimal units like the file managers.
pub(crate) fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    #[allow(clippy::cast_precision_loss)]
    let mut v = bytes as f64;
    let mut unit = 0;
    // 999 950 bytes would round to "1000 KB": a value that rounds to 1000
    // goes up a unit.
    while v >= 999.5 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    // Likewise 9.96 would show as "10.0".
    if v < 9.95 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.0} {}", UNITS[unit])
    }
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

/// `just now`, `5 min ago`, `3 h ago`, `2 days ago`.
pub(crate) fn ago(ts: i64) -> String {
    let secs = (now() - ts).max(0);
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        86_400..172_800 => "yesterday".into(),
        _ => format!("{} days ago", secs / 86_400),
    }
}

/// The overall state in a few words.
pub(crate) fn overall(s: &EngineStatus) -> String {
    let conflicts: usize = s.folders.iter().map(|f| f.conflicts).sum();
    match s.overall() {
        Overall::NoFolders => "Not set up yet".into(),
        Overall::Synced => "Up to date".into(),
        Overall::Syncing => {
            let n: usize = s.folders.iter().map(|f| f.transfers_total).sum();
            if n > 0 {
                format!("Syncing {n} file(s)…")
            } else {
                "Syncing…".into()
            }
        }
        Overall::Paused => s
            .folders
            .iter()
            .find_map(|f| match &f.state {
                SyncState::Held(why) => Some(format!("Waiting: {why}")),
                _ => None,
            })
            .unwrap_or_else(|| "Paused".into()),
        Overall::Offline => "Can't reach the server".into(),
        Overall::Conflict => {
            if conflicts == 1 {
                "1 conflict to resolve".into()
            } else {
                format!("{conflicts} conflicts to resolve")
            }
        }
        Overall::Error => "Needs your attention".into(),
    }
}

/// `text` with its first letter upper-case (engine messages start lower).
pub(crate) fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// One folder's state in a few words.
pub(crate) fn folder_state(f: &FolderStatus) -> String {
    if f.guard.is_some() {
        return "Stopped by a safety check".into();
    }
    match &f.state {
        SyncState::Starting => "Starting…".into(),
        SyncState::Idle if f.server_full > 0 => "Your server storage is full".into(),
        SyncState::Idle if f.disk_full > 0 => "The disk is full".into(),
        SyncState::Idle if f.conflicts > 0 || f.errors > 0 || f.not_synced_total > 0 => {
            "Synced, except the items below".into()
        }
        SyncState::Idle => match f.last_synced {
            Some(t) => format!("Up to date (checked {})", ago(t)),
            None => "Up to date".into(),
        },
        SyncState::Syncing => "Syncing…".into(),
        SyncState::Paused => "Paused".into(),
        SyncState::Held(why) => format!("Waiting to sync: {why}"),
        SyncState::Retrying(m) | SyncState::NeedsLogin(m) | SyncState::Error(m) => m.clone(),
    }
}

/// An activity entry's verb.
pub(crate) fn activity(what: &ActivityKind) -> String {
    match what {
        ActivityKind::Uploaded => "Uploaded".into(),
        ActivityKind::Downloaded => "Downloaded".into(),
        ActivityKind::DeletedHere => "Moved to the trash".into(),
        ActivityKind::DeletedOnServer => "Deleted on the server".into(),
        ActivityKind::MovedHere(to) => format!("Moved here to {to}"),
        ActivityKind::MovedOnServer(to) => format!("Moved on the server to {to}"),
        ActivityKind::FolderCreatedHere => "Folder created".into(),
        ActivityKind::FolderCreatedOnServer => "Folder created on the server".into(),
        ActivityKind::Failed(e) => format!("Failed: {e}"),
    }
}

/// Why a safety check stopped a sync, and what going on would do.
pub(crate) fn guard(g: &engine::reconcile::Guard) -> String {
    use engine::reconcile::{Guard, Side};
    match g {
        Guard::LostRoot { side: Side::Local } => "The folder on this computer is empty, but it \
            had files. If it's on a drive that isn't connected, connect it. Syncing anyway \
            deletes everything on the server."
            .into(),
        Guard::LostRoot { side: Side::Remote } => "The folder on the server is empty, but it \
            had files. Syncing anyway deletes everything on this computer (to the trash)."
            .into(),
        Guard::MassDelete { side, count, total } => format!(
            "This sync would delete {count} of {total} items {}. If you didn't mean that, \
             restore them and the sync continues by itself.",
            match side {
                Side::Local => "on this computer (to the trash)",
                Side::Remote => "on the server",
            }
        ),
    }
}

/// A conflict kind (as stored) in words.
pub(crate) fn conflict_kind(kind: &str) -> &str {
    match kind {
        "both-modified" => "Edited here and on the server",
        "both-created" => "Created here and on the server",
        "deleted-here" => "Deleted here, changed on the server",
        "deleted-on-server" => "Changed here, deleted on the server",
        "type-changed" => "A file on one side, a folder on the other",
        "both-moved" => "Renamed differently here and on the server",
        "name-clash" => "Another item wants this name",
        "move-cycle" => "Moves that go in a circle",
        other => other,
    }
}

/// The last part of a path, for short labels.
pub(crate) fn short_path(p: &std::path::Path) -> String {
    p.file_name().map_or_else(
        || p.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_start_upper_case() {
        assert_eq!(sentence("can't watch"), "Can't watch");
        assert_eq!(sentence("élan"), "Élan");
        assert_eq!(sentence(""), "");
    }

    #[test]
    fn sizes() {
        assert_eq!(size(999), "999 B");
        assert_eq!(size(1_500), "1.5 KB");
        assert_eq!(size(25_000_000), "25 MB");
        assert_eq!(size(3_200_000_000), "3.2 GB");
        assert_eq!(size(999_499), "999 KB");
        assert_eq!(size(999_950), "1.0 MB");
        assert_eq!(size(9_960), "10 KB");
    }

    #[test]
    fn times() {
        assert_eq!(ago(now()), "just now");
        assert_eq!(ago(now() - 600), "10 min ago");
        assert_eq!(ago(now() - 7200), "2 h ago");
        assert_eq!(ago(now() - 90_000), "yesterday");
    }
}
