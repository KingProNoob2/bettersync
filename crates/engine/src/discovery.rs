//! Remote discovery: what the server looks like now, listing only what
//! changed (`docs/PLAN.md` §3.1).
//!
//! The scope directory is always listed. Below it, a directory whose ETag
//! and file id match the journal is unchanged, contents included (a
//! directory's ETag changes whenever anything inside it does), so its
//! subtree is as in the journal and isn't requested. It is only named in
//! [`RemoteSnapshot::unchanged`]: [`crate::reconcile::trim`] fills in from
//! the journal what the reconciler needs of it. Everything else is listed,
//! up to [`MAX_CONCURRENT_LISTINGS`] at a time.
//!
//! The journal has no rows for what the ignore rules hide, though, so the
//! engine lists an unchanged folder in full before the reconciler may
//! delete it on the server ([`list_unchanged`]), and lists everything when
//! the ignore rules changed.
//!
//! A listing that fails makes that directory *unknown*: the reconciler
//! leaves everything in it alone. It is never treated as empty.

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use journal::Journal;
use sync_path::SyncPath;

use crate::reconcile::{Kind, RemoteItem};
use crate::remote::Remote;

/// Directories listed at the same time.
pub const MAX_CONCURRENT_LISTINGS: usize = 8;

/// The server side of a sync run.
#[derive(Debug, Clone)]
pub struct RemoteSnapshot {
    /// The scope directory itself (its ETag and permissions).
    pub scope: RemoteItem,
    /// Everything strictly inside the scope that was listed, sorted by
    /// path. Not what is inside [`unchanged`](Self::unchanged) folders.
    pub items: Vec<RemoteItem>,
    /// Folders whose contents are as in the journal (their ETag didn't
    /// change), sorted. Each is in `items`; nothing inside it is.
    pub unchanged: Vec<SyncPath>,
    /// Paths whose state on the server is unknown: directories whose
    /// listing failed, and the places of items that can't be synced.
    pub unknown: Vec<SyncPath>,
    /// Server items that can't be synced, with the directory they're in.
    pub unusable: Vec<(SyncPath, crate::remote::Unusable)>,
    /// Directories actually listed this time (the others were unchanged
    /// and filled in from the journal).
    pub listed_dirs: Vec<SyncPath>,
    /// Directories listed (requests made).
    pub listed: usize,
    /// Selective-sync exclusions at their new place, inside folders moved
    /// on the server since the last sync (found by file id). Excluded like
    /// the others; the journal moves them when it records the move.
    pub moved_excluded: Vec<SyncPath>,
}

/// Discovery failed: the scope itself couldn't be listed.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    /// Listing the scope failed.
    #[error("listing the server folder")]
    Remote(#[from] nc_api::Error),
    /// Reading the journal failed.
    #[error("reading the journal")]
    Journal(#[from] journal::Error),
}

/// Discover the server side of `scope`. Directories in `excluded` (selective
/// sync) aren't listed.
pub async fn discover<R: Remote>(
    remote: &R,
    journal: &Journal,
    scope: &SyncPath,
    excluded: &[SyncPath],
) -> Result<RemoteSnapshot, DiscoveryError> {
    let mut excluded = excluded.to_vec();
    let first = remote.list(scope).await?;
    let mut snap = RemoteSnapshot {
        scope: first.dir.clone(),
        items: Vec::new(),
        unchanged: Vec::new(),
        unknown: Vec::new(),
        unusable: Vec::new(),
        listed_dirs: Vec::new(),
        listed: 1,
        moved_excluded: Vec::new(),
    };
    let mut pending = Vec::new();
    take_listing(journal, first, &mut excluded, &[], &mut snap, &mut pending)?;
    list_all(remote, journal, pending, &mut excluded, &[], &mut snap).await?;
    Ok(snap)
}

/// List, in full, folders whose contents [`discover`] took from the journal
/// because their ETag didn't change: each of `dirs` with everything in it,
/// and the folders on the way to it, where they are unchanged ones. Their
/// ETag says nothing changed that the journal knows of, but the journal
/// has no rows for what this sync doesn't see (ignored items, items that
/// can't be synced). The engine asks before a folder may be deleted on the
/// server, so that a delete doesn't take those along.
pub async fn list_unchanged<R: Remote>(
    remote: &R,
    journal: &Journal,
    snap: &mut RemoteSnapshot,
    dirs: &[SyncPath],
    excluded: &[SyncPath],
) -> Result<(), journal::Error> {
    let tops: Vec<SyncPath> = snap
        .unchanged
        .iter()
        .filter(|u| {
            dirs.iter()
                .any(|d| d == *u || u.is_ancestor_of(d) || d.is_ancestor_of(u))
        })
        .cloned()
        .collect();
    if tops.is_empty() {
        return Ok(());
    }
    snap.unchanged.retain(|u| !tops.contains(u));
    let mut excluded = excluded.to_vec();
    list_all(remote, journal, tops, &mut excluded, dirs, snap).await
}

/// List `pending` and every changed folder below them (and those at, above
/// or inside `force`), up to [`MAX_CONCURRENT_LISTINGS`] at a time.
async fn list_all<R: Remote>(
    remote: &R,
    journal: &Journal,
    mut pending: Vec<SyncPath>,
    excluded: &mut Vec<SyncPath>,
    force: &[SyncPath],
    snap: &mut RemoteSnapshot,
) -> Result<(), journal::Error> {
    let mut running = FuturesUnordered::new();
    loop {
        while running.len() < MAX_CONCURRENT_LISTINGS {
            let Some(dir) = pending.pop() else { break };
            running.push(async move {
                let r = remote.list(&dir).await;
                (dir, r)
            });
        }
        let Some((dir, result)) = running.next().await else {
            break;
        };
        snap.listed += 1;
        match result {
            Ok(listing) => take_listing(journal, listing, excluded, force, snap, &mut pending)?,
            Err(e) => {
                tracing::warn!(dir = %dir, error = %e, "listing failed; leaving it alone this run");
                snap.unknown.push(dir);
            }
        }
    }
    snap.items.sort_by(|a, b| a.path.cmp(&b.path));
    snap.unchanged.sort();
    snap.unknown.sort();
    Ok(())
}

/// Add a listing's children; queue the changed directories (and those at,
/// above or inside `force`), note the unchanged ones.
fn take_listing(
    journal: &Journal,
    listing: crate::remote::Listing,
    excluded: &mut Vec<SyncPath>,
    force: &[SyncPath],
    snap: &mut RemoteSnapshot,
    pending: &mut Vec<SyncPath>,
) -> Result<(), journal::Error> {
    snap.listed_dirs.push(listing.dir.path.clone());
    // Each one freezes only the place it would have: its siblings sync.
    // One with no usable name has no place here.
    for u in listing.unusable {
        tracing::warn!(item = %u.server_path, why = %u.why, "server item that can't be synced");
        if let Some(p) = &u.path {
            snap.unknown.push(p.clone());
        }
        snap.unusable.push((listing.dir.path.clone(), u));
    }
    for child in listing.children {
        if child.kind == Kind::Dir && !excluded.iter().any(|e| e == &child.path) {
            follow_exclusions(journal, &child, excluded, snap)?;
        }
        if child.kind == Kind::Dir && !excluded.iter().any(|e| e == &child.path) {
            let forced = force.iter().any(|f| {
                *f == child.path || child.path.is_ancestor_of(f) || f.is_ancestor_of(&child.path)
            });
            if !forced && unchanged(journal, &child)? {
                snap.unchanged.push(child.path.clone());
            } else {
                pending.push(child.path.clone());
            }
        }
        snap.items.push(child);
    }
    Ok(())
}

/// `dir` was somewhere else at the last sync (same file id): exclusions in
/// it apply at its new place too.
fn follow_exclusions(
    journal: &Journal,
    dir: &RemoteItem,
    excluded: &mut Vec<SyncPath>,
    snap: &mut RemoteSnapshot,
) -> Result<(), journal::Error> {
    if excluded.is_empty() || dir.file_id.is_empty() {
        return Ok(());
    }
    for old in journal.by_file_id(&dir.file_id)? {
        if old.path == dir.path || old.kind != Kind::Dir {
            continue;
        }
        let moved: Vec<SyncPath> = excluded
            .iter()
            .filter(|e| old.path.is_ancestor_of(e) || **e == old.path)
            .filter_map(|e| e.rebase(&old.path, &dir.path))
            .filter(|e| !excluded.contains(e))
            .collect();
        for e in moved {
            tracing::info!(excluded = %e, from = %old.path, "an excluded folder moved with its parent");
            snap.moved_excluded.push(e.clone());
            excluded.push(e);
        }
    }
    Ok(())
}

fn unchanged(journal: &Journal, dir: &RemoteItem) -> Result<bool, journal::Error> {
    Ok(journal.get(&dir.path)?.is_some_and(|base| {
        base.kind == Kind::Dir
            && base.remote.as_ref().is_some_and(|r| {
                !r.etag.is_empty() && r.etag == dir.etag && r.file_id == dir.file_id
            })
    }))
}
