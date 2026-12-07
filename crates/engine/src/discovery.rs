//! Remote discovery: what the server looks like now, listing only what
//! changed (`docs/PLAN.md` §3.1).
//!
//! The scope directory is always listed. Below it, a directory whose ETag
//! and file id match the journal is unchanged, contents included (a
//! directory's ETag changes whenever anything inside it does), so its
//! subtree is filled in from the journal without a request. Everything else
//! is listed, up to [`MAX_CONCURRENT_LISTINGS`] at a time.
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
    /// Everything strictly inside the scope, sorted by path.
    pub items: Vec<RemoteItem>,
    /// Directories whose contents are unknown (their listing failed).
    pub unknown: Vec<SyncPath>,
    /// Directories listed (requests made).
    pub listed: usize,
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
    let first = remote.list(scope).await?;
    let mut snap = RemoteSnapshot {
        scope: first.dir.clone(),
        items: Vec::new(),
        unknown: Vec::new(),
        listed: 1,
    };
    let mut pending = Vec::new();
    take_listing(journal, first, excluded, &mut snap, &mut pending)?;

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
            Ok(listing) => take_listing(journal, listing, excluded, &mut snap, &mut pending)?,
            Err(e) => {
                tracing::warn!(dir = %dir, error = %e, "listing failed; leaving it alone this run");
                snap.unknown.push(dir);
            }
        }
    }
    snap.items.sort_by(|a, b| a.path.cmp(&b.path));
    snap.unknown.sort();
    Ok(snap)
}

/// Add a listing's children; queue the changed directories, fill the
/// unchanged ones from the journal.
fn take_listing(
    journal: &Journal,
    listing: crate::remote::Listing,
    excluded: &[SyncPath],
    snap: &mut RemoteSnapshot,
    pending: &mut Vec<SyncPath>,
) -> Result<(), journal::Error> {
    if !listing.unusable.is_empty() {
        tracing::warn!(
            dir = %listing.dir.path,
            names = ?listing.unusable,
            "server items that can't be synced; leaving the folder alone"
        );
        snap.unknown.push(listing.dir.path.clone());
        return Ok(());
    }
    for child in listing.children {
        if child.kind == Kind::Dir && !excluded.iter().any(|e| e == &child.path) {
            if unchanged(journal, &child)? {
                for item in journal.descendants(&child.path)? {
                    if let Some(r) = remote_item(&item) {
                        snap.items.push(r);
                    }
                }
            } else {
                pending.push(child.path.clone());
            }
        }
        snap.items.push(child);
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

/// The server item a journal row stands for (it was unchanged).
fn remote_item(item: &journal::Item) -> Option<RemoteItem> {
    let r = item.remote.as_ref()?;
    Some(RemoteItem {
        path: item.path.clone(),
        kind: item.kind,
        file_id: r.file_id.clone(),
        etag: r.etag.clone(),
        mtime: r.mtime,
        size: r.size,
        permissions: r.permissions.clone(),
        checksum: item.checksum.clone(),
    })
}
