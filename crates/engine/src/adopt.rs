//! Adopting a folder that is already there, synced by the official client
//! or copied from somewhere, without downloading it again.
//!
//! - **With the official client's journal** (`.sync_*.db` in the folder):
//!   [`import_official`] turns its rows into BetterSync's base. Where a
//!   local file still has the size and modification time recorded there,
//!   its current identity goes into the base, so the first sync neither
//!   hashes nor transfers it. Where it doesn't, the recorded state goes in,
//!   and the first sync sees a local change (and hashes the file to tell a
//!   real change from a touched one).
//! - **Without one:** the first sync runs with
//!   [`SyncOptions::adopt`](crate::sync::SyncOptions::adopt). A file on both
//!   sides is the same when the checksums agree, or, where the server has
//!   none, when size and modification time agree. Everything else is an
//!   ordinary change or a conflict.
//!
//! Either way the official client must be quit first
//! ([`platform::official_client_running`]).

use std::path::{Path, PathBuf};

use journal::official::{OfficialJournal, OfficialType};
use journal::{Item, Journal, LocalState, Op, RemoteState, SelectiveEntry};
use rayon::prelude::*;
use sync_path::SyncPath;

use crate::reconcile::Kind;
use crate::remote::Remote;

/// Errors from adopting a folder.
#[derive(Debug, thiserror::Error)]
pub enum AdoptError {
    /// BetterSync's journal for the folder isn't empty: the folder is
    /// synced by BetterSync already.
    #[error("the folder is already synced by BetterSync")]
    NotEmpty,
    /// The sync folder can't be read.
    #[error("reading {path}")]
    Root {
        /// The folder.
        path: PathBuf,
        /// The OS error.
        source: std::io::Error,
    },
    /// Reading the official journal or writing ours failed.
    #[error("the journal")]
    Journal(#[from] journal::Error),
    /// The server failed.
    #[error(transparent)]
    Remote(#[from] nc_api::Error),
}

/// What an import found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imported {
    /// Files written to the base.
    pub files: usize,
    /// Folders written to the base.
    pub dirs: usize,
    /// Of the files, those whose local copy is as recorded (no hashing).
    pub unchanged: usize,
    /// Placeholders of the official client's virtual files: not local, so
    /// not imported (the first sync downloads them).
    pub virtual_files: usize,
    /// Rows that couldn't be used (names BetterSync can't sync, symbolic
    /// links, missing file ids).
    pub skipped: usize,
    /// Selective-sync entries taken over.
    pub selective: usize,
}

/// The official client's journal in `root`, if there is one. With several
/// (the folder was set up more than once), the most recently written.
pub fn find_official_journal(root: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    entries
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            (name.starts_with(".sync_") || name.starts_with("._sync_")) && name.ends_with(".db")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max()
        .map(|(_, p)| p)
}

/// Fill BetterSync's empty journal for the folder at `root` from the
/// official client's journal `db`. Blocking (it stats every file); run it
/// on a blocking thread.
pub fn import_official(db: &Path, root: &Path, journal: &Journal) -> Result<Imported, AdoptError> {
    if journal.count()? > 0 || !journal.selective()?.is_empty() {
        return Err(AdoptError::NotEmpty);
    }
    let root_meta = std::fs::metadata(root).map_err(|source| AdoptError::Root {
        path: root.to_owned(),
        source,
    })?;
    let root_device = platform::file_identity(root, &root_meta)
        .map_err(|source| AdoptError::Root {
            path: root.to_owned(),
            source,
        })?
        .device;
    let official = OfficialJournal::open(db)?;
    let rows = official.items()?;
    let mut report = Imported::default();

    let converted: Vec<Converted> = rows
        .par_iter()
        .map(|row| convert(row, root, root_device))
        .collect();
    let mut items = Vec::with_capacity(converted.len());
    for c in converted {
        match c {
            Converted::Item { item, unchanged } => {
                match item.kind {
                    Kind::File => report.files += 1,
                    Kind::Dir => report.dirs += 1,
                }
                report.unchanged += usize::from(unchanged);
                items.push(item);
            }
            Converted::Virtual => report.virtual_files += 1,
            Converted::Skipped => report.skipped += 1,
        }
    }
    // The base is a tree: a row whose folder isn't there would be ignored.
    items.sort_by(|a, b| a.path.cmp(&b.path));
    let dirs: std::collections::HashSet<SyncPath> = items
        .iter()
        .filter(|i| i.kind == Kind::Dir)
        .map(|i| i.path.clone())
        .collect();
    let before = items.len();
    items.retain(|i| {
        i.path
            .parent()
            .is_none_or(|p| p.is_root() || dirs.contains(&p))
    });
    report.skipped += before - items.len();

    let selective: Vec<SelectiveEntry> = official
        .selective()?
        .into_iter()
        .filter_map(|s| {
            let path = SyncPath::new(&s.path).ok()?;
            (path.as_str() == s.path).then_some(SelectiveEntry {
                path,
                selection: s.selection,
                size: None,
            })
        })
        .collect();
    report.selective = selective.len();

    let mut ops: Vec<Op> = selective.into_iter().map(Op::PutSelective).collect();
    let mut tickets = Vec::new();
    for item in items {
        ops.push(Op::Put(item));
        if ops.len() >= 5000 {
            tickets.push(journal.write(std::mem::take(&mut ops)));
        }
    }
    tickets.push(journal.write(ops));
    for t in tickets {
        t.wait()?;
    }
    Ok(report)
}

enum Converted {
    Item { item: Item, unchanged: bool },
    Virtual,
    Skipped,
}

fn convert(row: &journal::official::OfficialItem, root: &Path, root_device: u64) -> Converted {
    let kind = match row.kind {
        OfficialType::File => Kind::File,
        OfficialType::Dir => Kind::Dir,
        OfficialType::VirtualFile => return Converted::Virtual,
        OfficialType::Other(_) => return Converted::Skipped,
    };
    let Ok(path) = SyncPath::new(&row.path) else {
        return Converted::Skipped;
    };
    // Only NFC names can be addressed by their path on the server.
    if path.as_str() != row.path || path.is_root() {
        return Converted::Skipped;
    }
    let Some(file_id) = row.file_id.clone() else {
        return Converted::Skipped;
    };
    let size = if kind == Kind::Dir { 0 } else { row.size };
    let recorded = LocalState {
        device: root_device,
        inode: row.inode,
        mtime_ns: row.mtime.saturating_mul(1_000_000_000),
        size,
    };
    let local_path = path.to_local(root);
    let current = std::fs::symlink_metadata(&local_path)
        .ok()
        .and_then(|meta| {
            let same = match kind {
                Kind::Dir => meta.is_dir(),
                Kind::File => {
                    meta.is_file()
                        && meta.len() == row.size
                        && crate::local::mtime_ns(&meta).div_euclid(1_000_000_000) == row.mtime
                }
            };
            if !same {
                return None;
            }
            let id = platform::file_identity(&local_path, &meta).ok()?;
            Some(LocalState {
                device: id.device,
                inode: id.inode,
                mtime_ns: crate::local::mtime_ns(&meta),
                size: if kind == Kind::Dir { 0 } else { meta.len() },
            })
        });
    let unchanged = kind == Kind::File && current.is_some();
    Converted::Item {
        item: Item {
            path,
            kind,
            local: Some(current.unwrap_or(recorded)),
            remote: Some(RemoteState {
                file_id,
                etag: row.etag.clone(),
                mtime: row.mtime,
                size: row.size,
                permissions: row.permissions.clone(),
            }),
            checksum: if kind == Kind::File {
                row.checksum.clone()
            } else {
                None
            },
        },
        unchanged,
    }
}

/// How well the imported base matches the server: of the items at the top
/// of the server folder that the base knows by path, how many have the same
/// file id. A journal from another server or folder matches none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerMatch {
    /// Items found on both, by path.
    pub known: usize,
    /// Of those, with the same file id.
    pub same: usize,
    /// Items at the top of the server folder.
    pub server: usize,
    /// Items at the top of the imported base.
    pub base: usize,
}

impl ServerMatch {
    /// The journal is for another server or folder: what it knows at the
    /// top has other file ids here, or none of its names are here at all
    /// (another server folder of the same account).
    pub fn wrong(&self) -> bool {
        (self.known > 0 && self.same == 0) || (self.known == 0 && self.server > 0 && self.base > 0)
    }
}

/// Compare the top of the server folder with the base.
pub async fn match_server<R: Remote>(
    remote: &R,
    journal: &Journal,
) -> Result<ServerMatch, AdoptError> {
    let listing = remote.list(&SyncPath::root()).await?;
    let mut m = ServerMatch {
        known: 0,
        same: 0,
        server: listing.children.len(),
        base: journal.children(&SyncPath::root())?.len(),
    };
    for child in &listing.children {
        if let Some(item) = journal.get(&child.path)? {
            m.known += 1;
            if item
                .remote
                .as_ref()
                .is_some_and(|r| r.file_id == child.file_id)
            {
                m.same += 1;
            }
        }
    }
    Ok(m)
}
