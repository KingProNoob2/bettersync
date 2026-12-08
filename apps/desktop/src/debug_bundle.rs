//! A debug bundle: a folder with what a bug report needs. The settings
//! (no passwords: those are in the keychain), the current status and the
//! recent logs. The user looks through it before sharing it.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use engine::supervisor::EngineStatus;

use crate::app::Paths;
use crate::format;

/// How many of the newest log files go in.
const LOG_FILES: usize = 3;

/// Write a bundle on the desktop (or in the data folder) and return its path.
pub(crate) fn create(paths: &Paths, status: &EngineStatus) -> std::io::Result<PathBuf> {
    #[allow(deprecated)]
    let desktop = std::env::home_dir().map(|h| h.join("Desktop"));
    let parent = desktop
        .filter(|d| d.is_dir())
        .unwrap_or_else(|| paths.data_dir.clone());
    let dir = parent.join(format!("BetterSync debug {}", format::now()));
    std::fs::create_dir_all(&dir)?;

    std::fs::write(dir.join("status.txt"), describe(status))?;
    for name in ["config.toml", "desktop.toml", "sync-exclude.lst"] {
        let from = paths.config_dir.join(name);
        if from.is_file() {
            std::fs::copy(&from, dir.join(name))?;
        }
    }
    for log in newest_logs(&paths.log_dir)? {
        if let Some(name) = log.file_name() {
            std::fs::copy(&log, dir.join(name))?;
        }
    }
    Ok(dir)
}

fn describe(s: &EngineStatus) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "BetterSync {} on {} {}\nOverall: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        format::overall(s)
    );
    if let Some(p) = &s.problem {
        let _ = writeln!(out, "Problem: {p}");
    }
    for a in &s.accounts {
        let _ = writeln!(
            out,
            "\nAccount {}: {} on {}{}",
            a.id,
            a.user_id,
            a.server,
            if a.needs_login { " (needs login)" } else { "" }
        );
    }
    for f in &s.folders {
        let _ = writeln!(
            out,
            "\nFolder {}: {} <-> {}\n  state: {:?}\n  last synced: {}\n  conflicts: {}, \
             errors: {}, waiting: {}, can't be synced: {} ({} symlinks)\n  \
             safety check: {:?}\n  warning: {:?}",
            f.id,
            f.local_path.display(),
            f.remote_path,
            f.state,
            f.last_synced.map_or_else(|| "never".into(), format::ago),
            f.conflicts,
            f.errors,
            f.waiting,
            f.not_synced_total,
            f.not_synced_symlinks,
            f.guard,
            f.warning
        );
    }
    out
}

fn newest_logs(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    logs.sort_by_key(|l| std::cmp::Reverse(l.0));
    Ok(logs.into_iter().take(LOG_FILES).map(|(_, p)| p).collect())
}
