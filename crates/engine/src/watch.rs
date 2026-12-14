//! Where the reasons to sync come from: the local file system watcher and
//! notify_push. Each sends [`Trigger`]s to a folder's
//! [`FolderRunner`](crate::runner::FolderRunner), which debounces them into
//! runs. Polling the server, the periodic full sync and the wake and network
//! checks are timers inside the runner itself.

use std::path::{Path, PathBuf};

use nc_api::push::{PushEvent, PushListener};
use nc_api::{Credentials, Url};
use notify::event::{AccessKind, AccessMode, EventKind};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use sync_path::SyncPath;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::ignore::{IgnoreRules, Verdict};

/// Why a folder needs a sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// Something changed inside this local folder.
    Local(SyncPath),
    /// The watcher lost track (its queue overflowed): scan everything.
    LocalRescan,
    /// Something may have changed on the server.
    Remote,
    /// notify_push connected: server changes arrive as events now, and some
    /// may have been missed before. Stop polling, check the server once.
    PushConnected,
    /// notify_push went away: poll until it's back.
    PushDisconnected,
    /// notify_push refused the login (why). Poll instead, and check the
    /// login with the server.
    PushRefused(String),
    /// Check everything (asked for from outside, like a "sync now" button).
    Full,
    /// The user confirmed past this safety guard: the next run (a full
    /// one) may go ahead if its guard is no worse.
    Confirm(crate::reconcile::Guard),
    /// Retry the paths that failed now, without waiting for their backoff
    /// (a full run).
    RetryNow,
}

/// Watches a local folder, recursively, and sends a [`Trigger::Local`] for
/// the parent folder of every changed path. Paths the ignore rules skip
/// (including BetterSync's own temporary files) send nothing. Stops when
/// dropped.
#[derive(Debug)]
pub struct LocalWatcher {
    _inner: RecommendedWatcher,
}

impl LocalWatcher {
    /// Start watching `root`.
    pub fn start(
        root: &Path,
        rules: IgnoreRules,
        tx: UnboundedSender<Trigger>,
    ) -> Result<Self, notify::Error> {
        // Events can name the folder by its canonical path (on macOS
        // `/private/var/…` for `/var/…`), so match both.
        let roots: Vec<PathBuf> = {
            let mut v = vec![root.to_path_buf()];
            if let Ok(c) = dunce::canonicalize(root)
                && c != root
            {
                v.push(c);
            }
            v
        };
        let mut inner = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let event = match res {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("file system watcher: {e}");
                    let _ = tx.send(Trigger::LocalRescan);
                    return;
                }
            };
            if event.need_rescan() {
                let _ = tx.send(Trigger::LocalRescan);
                return;
            }
            if !matters(&event.kind) {
                return;
            }
            for path in &event.paths {
                if let Some(dir) = dirty_dir(&roots, path, &rules)
                    && !in_build_output(&roots, &dir)
                {
                    let _ = tx.send(Trigger::Local(dir));
                }
            }
        })?;
        inner.watch(root, RecursiveMode::Recursive)?;
        Ok(Self { _inner: inner })
    }
}

/// Reads don't change anything; a file closed after writing does.
fn matters(kind: &EventKind) -> bool {
    match kind {
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) => false,
        _ => true,
    }
}

/// Whether `dir` is inside build output ([`crate::build_output`]), or is
/// build output: a build writes thousands of files there, none of them
/// synced.
fn in_build_output(roots: &[PathBuf], dir: &SyncPath) -> bool {
    roots
        .first()
        .is_some_and(|root| crate::build_output::containing_on_disk(root, dir, true).is_some())
}

/// The folder to rescan for a change at `path`: its parent, unless the
/// ignore rules skip the path (or anything above it). Names that can't be
/// synced still make their parent dirty, so the scanner can report them.
fn dirty_dir(roots: &[PathBuf], path: &Path, rules: &IgnoreRules) -> Option<SyncPath> {
    let rel = roots.iter().find_map(|r| path.strip_prefix(r).ok())?;
    let names: Vec<&std::ffi::OsStr> = rel.iter().collect();
    let mut dir = SyncPath::root();
    for (i, name) in names.iter().enumerate() {
        let last = i + 1 == names.len();
        let Some(name) = name.to_str() else {
            return Some(dir);
        };
        let is_dir = !last || path.is_dir();
        if rules.check(&dir, name, is_dir) != Verdict::Keep {
            return None;
        }
        if last {
            break;
        }
        match dir.join(name) {
            Ok(d) => dir = d,
            Err(_) => return Some(dir),
        }
    }
    Some(dir)
}

/// Listens to notify_push and sends [`Trigger::Remote`] when files change,
/// [`Trigger::PushConnected`] and [`Trigger::PushDisconnected`] as the
/// connection comes and goes, and [`Trigger::PushRefused`] when it refuses
/// the login. The listener reconnects by itself. Stops when dropped.
#[derive(Debug)]
pub struct PushWatcher {
    task: JoinHandle<()>,
}

impl PushWatcher {
    /// Start listening at `endpoint` (from the server's capabilities).
    pub fn start(endpoint: Url, creds: Credentials, tx: UnboundedSender<Trigger>) -> Self {
        let task = tokio::spawn(async move {
            let mut push = PushListener::start(endpoint, creds);
            while let Some(event) = push.next().await {
                let trigger = match event {
                    PushEvent::Connected => Trigger::PushConnected,
                    PushEvent::Disconnected { reason } => {
                        tracing::info!("notify_push disconnected: {reason}");
                        Trigger::PushDisconnected
                    }
                    PushEvent::FilesChanged { .. } => Trigger::Remote,
                    PushEvent::LoginRefused { reason } => Trigger::PushRefused(reason),
                    _ => continue,
                };
                if tx.send(trigger).is_err() {
                    break;
                }
            }
        });
        Self { task }
    }
}

impl Drop for PushWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> SyncPath {
        SyncPath::new(s).unwrap()
    }

    #[test]
    fn a_change_dirties_its_parent_folder() {
        let rules = IgnoreRules::builtin();
        let roots = vec![PathBuf::from("/sync")];
        let d = |s: &str| dirty_dir(&roots, Path::new(s), &rules);
        assert_eq!(d("/sync/a/b/file.txt"), Some(p("a/b")));
        assert_eq!(d("/sync/top.txt"), Some(SyncPath::root()));
        assert_eq!(d("/sync"), Some(SyncPath::root()));
        assert_eq!(d("/elsewhere/x"), None);
        // BetterSync's own temporary files and ignored names.
        assert_eq!(d("/sync/a/.~bsync-1234.part"), None);
        assert_eq!(d("/sync/a/.DS_Store"), None);
    }
}
