//! Selective sync: leaving server folders out, letting them back in, and
//! browsing the server's folders to choose.
//!
//! The choices live in the folder's journal (`selective` table), next to the
//! base they change, so a change and its effect on the base commit together:
//!
//! - **Excluded:** the user left the folder out. Discovery doesn't list it
//!   and the reconciler doesn't see it on either side, so whatever is in the
//!   local copy stays as it is, unsynced.
//! - **Undecided:** a new server folder larger than
//!   [`SyncOptions::new_folder_limit`](crate::sync::SyncOptions::new_folder_limit),
//!   found by a sync run. Left out like an excluded one until the user
//!   decides.
//! - **Approved:** the user let a large folder in. Kept until the folder has
//!   been synced once, so it isn't held back again as new and large.
//!
//! [`exclude`] and [`include`] change the journal only. A running sync picks
//! the change up at its next run.

use std::path::Path;

use journal::{Journal, Op, Selection, SelectiveEntry};
use sync_path::SyncPath;

use crate::exec::Trash;
use crate::ignore::IgnoreRules;
use crate::local::{self, ScanOptions};
use crate::reconcile::Kind;
use crate::remote::Remote;

/// Errors from selective sync.
#[derive(Debug, thiserror::Error)]
pub enum SelectiveError {
    /// The journal failed.
    #[error("the journal")]
    Journal(#[from] journal::Error),
    /// The server failed.
    #[error(transparent)]
    Remote(#[from] nc_api::Error),
    /// The local folder couldn't be read.
    #[error("scanning the local folder")]
    Scan(#[from] local::ScanError),
    /// The whole sync folder can't be left out.
    #[error("the sync folder itself can't be left out")]
    Root,
    /// It is left out already, or inside a folder that is.
    #[error("{0} is not synced already")]
    AlreadyOut(SyncPath),
    /// It is inside a folder that is left out: let that one in first.
    #[error("{path} is inside {outer}, which is not synced; include {outer} first")]
    InsideExcluded {
        /// The folder asked for.
        path: SyncPath,
        /// The folder around it that is left out.
        outer: SyncPath,
    },
    /// It isn't left out.
    #[error("{0} is synced already")]
    NotExcluded(SyncPath),
    /// The local copy couldn't be moved to the trash. The folder is left out
    /// all the same; its local copy is still there.
    #[error("moving the local copy to the trash: {0}")]
    Trash(String),
}

/// A folder's state in selective sync, as shown in a folder tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderState {
    /// Synced, with everything inside.
    Synced,
    /// Synced, but something inside is left out.
    Partly,
    /// Left out by the user (or inside a folder that is).
    Excluded,
    /// New and large: waiting for the user to decide.
    Undecided,
}

/// A server folder, for choosing what to sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subfolder {
    /// The folder, relative to the sync root.
    pub path: SyncPath,
    /// Its size on the server, everything inside included.
    pub size: u64,
    /// Whether it is synced.
    pub state: FolderState,
}

/// The state of `path` given the selective-sync entries.
pub fn state_of(path: &SyncPath, entries: &[SelectiveEntry]) -> FolderState {
    let mut out = FolderState::Synced;
    for e in entries {
        if e.path == *path || e.path.is_ancestor_of(path) {
            match e.selection {
                Selection::Excluded => return FolderState::Excluded,
                Selection::Undecided => out = FolderState::Undecided,
                Selection::Approved => {}
            }
        } else if path.is_ancestor_of(&e.path)
            && e.selection != Selection::Approved
            && out == FolderState::Synced
        {
            out = FolderState::Partly;
        }
    }
    out
}

/// The folders directly inside `dir` on the server, with their sizes and
/// states: one listing, so a folder tree can expand lazily.
pub async fn subfolders<R: Remote>(
    remote: &R,
    journal: &Journal,
    dir: &SyncPath,
) -> Result<Vec<Subfolder>, SelectiveError> {
    let entries = journal.selective()?;
    let listing = remote.list(dir).await?;
    let mut out: Vec<Subfolder> = listing
        .children
        .into_iter()
        .filter(|c| c.kind == Kind::Dir)
        .map(|c| Subfolder {
            state: state_of(&c.path, &entries),
            path: c.path,
            size: c.size,
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// The folders directly inside `dir` on the server, before anything is
/// synced: for choosing what a new folder leaves out. All show as synced.
pub async fn server_folders<R: Remote>(
    remote: &R,
    dir: &SyncPath,
) -> Result<Vec<Subfolder>, SelectiveError> {
    let listing = remote.list(dir).await?;
    let mut out: Vec<Subfolder> = listing
        .children
        .into_iter()
        .filter(|c| c.kind == Kind::Dir)
        .map(|c| Subfolder {
            state: FolderState::Synced,
            path: c.path,
            size: c.size,
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Leave `paths` out of a folder that hasn't synced yet: nothing to remove,
/// only the choices to record. Nested paths are dropped.
pub async fn exclude_new(journal: &Journal, paths: &[SyncPath]) -> Result<(), SelectiveError> {
    let ops: Vec<Op> = paths
        .iter()
        .filter(|p| !p.is_root() && !paths.iter().any(|q| q.is_ancestor_of(p)))
        .map(|p| {
            Op::PutSelective(SelectiveEntry {
                path: p.clone(),
                selection: Selection::Excluded,
                size: None,
            })
        })
        .collect();
    if !ops.is_empty() {
        journal.write(ops).await?;
    }
    Ok(())
}

/// What leaving a folder out would do to its local copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExcludeCheck {
    /// There is a local copy.
    pub local_exists: bool,
    /// Files in it.
    pub files: usize,
    /// Their total size.
    pub bytes: u64,
    /// Files (and unreadable items) that aren't synced as they are now:
    /// new, or changed since the last sync, and items the ignore rules
    /// skip (except those marked deletable with `]`, like `.DS_Store`),
    /// which are never on the server. Removing the local copy would lose
    /// them, unless they are somewhere else too.
    pub unsynced: Vec<SyncPath>,
}

/// Look at the local copy of `path` before leaving it out.
pub fn check_exclude(
    root: &Path,
    journal: &Journal,
    rules: &IgnoreRules,
    path: &SyncPath,
) -> Result<ExcludeCheck, SelectiveError> {
    if path.is_root() {
        return Err(SelectiveError::Root);
    }
    if !path.to_local(root).is_dir() {
        return Ok(ExcludeCheck::default());
    }
    let snap = local::scan(root, path, rules, &ScanOptions::default())?;
    let base = journal.descendants(path)?;
    let mut check = ExcludeCheck {
        local_exists: true,
        ..ExcludeCheck::default()
    };
    for entry in snap.entries.iter().filter(|e| e.kind == Kind::File) {
        check.files += 1;
        check.bytes += entry.size;
        let synced = base
            .binary_search_by(|i| i.path.cmp(&entry.path))
            .ok()
            .and_then(|i| base[i].local)
            .is_some_and(|l| l.size == entry.size && l.mtime_ns == entry.mtime_ns);
        if !synced {
            check.unsynced.push(entry.path.clone());
        }
    }
    check
        .unsynced
        .extend(snap.problems.iter().map(|p| p.path().clone()));
    // Ignored items are never on the server: removing the local copy
    // takes the only one. (A name that isn't a valid path is shown by
    // its folder.)
    check.unsynced.extend(
        snap.ignored
            .iter()
            .filter(|i| !i.deletable && !crate::exec::is_temp_name(&i.name))
            .map(|i| i.parent.join(&i.name).unwrap_or_else(|_| i.parent.clone())),
    );
    check.unsynced.sort();
    check.unsynced.dedup();
    Ok(check)
}

/// What to do with the local copy of a folder being left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalCopy {
    /// Move it to the trash.
    Trash(Trash),
    /// Leave it where it is. Its files are no longer synced.
    Keep,
}

/// Leave `path` out of the sync. The journal forgets everything in it and
/// records it as excluded; then the local copy goes to the trash or stays.
///
/// In that order, so that a crash in between leaves an excluded folder with
/// its local copy, never a forgotten one: if the journal still had the
/// folder and the local copy were gone, the next sync would delete the
/// folder on the server. Use [`check_exclude`] first: moving a copy with
/// unsynced changes to the trash takes those changes out of the sync.
pub async fn exclude(
    root: &Path,
    journal: &Journal,
    path: &SyncPath,
    local: LocalCopy,
) -> Result<(), SelectiveError> {
    if path.is_root() {
        return Err(SelectiveError::Root);
    }
    let entries = journal.selective()?;
    if let Some(out) = entries.iter().find(|e| {
        (e.path == *path || e.path.is_ancestor_of(path)) && e.selection == Selection::Excluded
    }) {
        return Err(SelectiveError::AlreadyOut(out.path.clone()));
    }
    let mut ops = vec![Op::RemoveTree(path.clone())];
    // Choices inside it don't matter any more.
    ops.extend(
        entries
            .iter()
            .filter(|e| path.is_ancestor_of(&e.path))
            .map(|e| Op::RemoveSelective(e.path.clone())),
    );
    ops.extend(
        journal
            .uploads()?
            .into_iter()
            .filter(|u| path.is_ancestor_of(&u.path))
            .map(|u| Op::RemoveUpload(u.path)),
    );
    ops.push(Op::PutSelective(SelectiveEntry {
        path: path.clone(),
        selection: Selection::Excluded,
        size: None,
    }));
    journal.write(ops).await?;

    if let LocalCopy::Trash(trash) = local {
        let target = path.to_local(root);
        if target.is_dir() {
            tokio::task::spawn_blocking(move || move_to_trash(&target, &trash))
                .await
                .map_err(|e| SelectiveError::Trash(e.to_string()))?
                .map_err(SelectiveError::Trash)?;
        }
    }
    Ok(())
}

/// Let `path` back in: the next sync run downloads it (and uploads what is
/// only local, if a local copy was kept). A new large folder that was
/// waiting is let in the same way.
pub async fn include(journal: &Journal, path: &SyncPath) -> Result<(), SelectiveError> {
    let entries = journal.selective()?;
    if let Some(outer) = entries.iter().find(|e| {
        e.path.is_ancestor_of(path)
            && matches!(e.selection, Selection::Excluded | Selection::Undecided)
    }) {
        return Err(SelectiveError::InsideExcluded {
            path: path.clone(),
            outer: outer.path.clone(),
        });
    }
    let own = entries.iter().find(|e| e.path == *path);
    if !own.is_some_and(|e| e.selection != Selection::Approved) {
        return Err(SelectiveError::NotExcluded(path.clone()));
    }
    // Rows left from before it was left out would make a local copy look
    // synced; start from nothing. Approved: it may be large, but the user
    // wants it.
    let mut ops = vec![
        Op::RemoveTree(path.clone()),
        Op::PutSelective(SelectiveEntry {
            path: path.clone(),
            selection: Selection::Approved,
            size: own.and_then(|e| e.size),
        }),
    ];
    // Discovery skips folders whose ETag it knows. The folders above this
    // one may not have changed on the server, so make them look unknown:
    // they are listed again, down to this one.
    let mut cur = path.parent();
    while let Some(dir) = cur.filter(|d| !d.is_root()) {
        if let Some(mut item) = journal.get(&dir)?
            && let Some(r) = &mut item.remote
            && !r.etag.is_empty()
        {
            r.etag.clear();
            ops.push(Op::Put(item));
        }
        cur = dir.parent();
    }
    journal.write(ops).await?;
    Ok(())
}

/// Move `path` to the trash. Unlike the executor's deletes, never deletes
/// instead: the user may still want the local copy.
pub(crate) fn move_to_trash(path: &Path, trash: &Trash) -> Result<(), String> {
    match trash {
        Trash::System => platform::move_to_trash(path).map_err(|e| e.to_string()),
        Trash::Folder(dir) => {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let to = dir.join(format!("{:016x}-{name}", fastrand::u64(..)));
            std::fs::rename(path, &to).map_err(|e| format!("{}: {e}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> SyncPath {
        SyncPath::new(s).unwrap()
    }

    fn entry(path: &str, selection: Selection) -> SelectiveEntry {
        SelectiveEntry {
            path: p(path),
            selection,
            size: None,
        }
    }

    #[test]
    fn states_follow_the_entries() {
        let entries = [
            entry("a/x", Selection::Excluded),
            entry("b", Selection::Undecided),
            entry("c", Selection::Approved),
        ];
        assert_eq!(state_of(&p("a"), &entries), FolderState::Partly);
        assert_eq!(state_of(&p("a/x"), &entries), FolderState::Excluded);
        assert_eq!(state_of(&p("a/x/y"), &entries), FolderState::Excluded);
        assert_eq!(state_of(&p("a/z"), &entries), FolderState::Synced);
        assert_eq!(state_of(&p("b/q"), &entries), FolderState::Undecided);
        assert_eq!(state_of(&p("c"), &entries), FolderState::Synced);
        assert_eq!(state_of(&SyncPath::root(), &entries), FolderState::Partly);
    }
}
