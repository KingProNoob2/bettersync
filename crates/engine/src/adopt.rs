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

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use journal::official::{OfficialJournal, OfficialType, VIRTUAL_FILE_SUFFIX};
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

/// The [`IGNORE_META`](crate::sync::IGNORE_META) an import stores: the
/// folder ETags were recorded under the official client's ignore rules.
const OFFICIAL_RULES: &str = "official client";

/// The journal `meta` key holding the suffix placeholders an import found
/// ([`Imported::placeholders`]), one path per line, until a run got
/// through the whole folder and [`finish_placeholders`] removed them.
pub const PLACEHOLDERS_META: &str = "adopt.placeholders";

/// What an import found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imported {
    /// Files written to the base.
    pub files: usize,
    /// Folders written to the base.
    pub dirs: usize,
    /// Of the files, those whose local copy is as recorded (no hashing).
    pub unchanged: usize,
    /// The official client's virtual files: not local, so not imported.
    /// Their folders lose the official ETag, so the first sync lists them
    /// and downloads the files.
    pub virtual_files: usize,
    /// Of those, the placeholders found here in the official client's
    /// suffix mode (`report.pdf.nextcloud`), sorted. They are never synced
    /// (a built-in ignore rule); [`remove_placeholders`] deletes them once
    /// their files are here.
    pub placeholders: Vec<SyncPath>,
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
    // Folders with something on the server that the base leaves out.
    let mut incomplete = HashSet::new();
    let mut items = Vec::with_capacity(converted.len());
    for (row, c) in rows.iter().zip(converted) {
        match c {
            Converted::Item { item, unchanged } => items.push((item, unchanged)),
            Converted::Virtual { placeholder } => {
                report.virtual_files += 1;
                report.placeholders.extend(placeholder);
                mark_folders(&row.path, &mut incomplete);
            }
            Converted::Skipped => {
                report.skipped += 1;
                mark_folders(&row.path, &mut incomplete);
            }
        }
    }
    // The base is a tree: a row whose folder isn't there would be ignored.
    // A folder sorts before what is in it.
    items.sort_by(|(a, _), (b, _)| a.path.cmp(&b.path));
    let mut dirs = HashSet::new();
    let mut kept = Vec::with_capacity(items.len());
    for (item, unchanged) in items {
        if !item
            .path
            .parent()
            .is_none_or(|p| p.is_root() || dirs.contains(&p))
        {
            report.skipped += 1;
            mark_folders(item.path.as_str(), &mut incomplete);
            continue;
        }
        match item.kind {
            Kind::File => report.files += 1,
            Kind::Dir => {
                report.dirs += 1;
                dirs.insert(item.path.clone());
            }
        }
        report.unchanged += usize::from(unchanged);
        kept.push(item);
    }
    // With the official ETag, discovery would take such a folder (and every
    // folder above it) as unchanged and never list it, so what the base
    // leaves out (virtual files above all) would never be downloaded.
    // Without one, the first sync lists it.
    for item in &mut kept {
        if item.kind == Kind::Dir
            && incomplete.contains(&item.path)
            && let Some(remote) = &mut item.remote
        {
            remote.etag.clear();
        }
    }
    report.placeholders.sort();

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
    // The folder ETags came with the official client's ignore list, which
    // isn't taken over: a folder whose server files it hid would never be
    // listed. A fingerprint no rules have makes the first sync list
    // everything once.
    ops.push(Op::SetMeta {
        key: crate::sync::IGNORE_META.into(),
        value: Some(OFFICIAL_RULES.into()),
    });
    if !report.placeholders.is_empty() {
        ops.push(Op::SetMeta {
            key: PLACEHOLDERS_META.into(),
            value: Some(
                report
                    .placeholders
                    .iter()
                    .map(SyncPath::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        });
    }
    let mut tickets = Vec::new();
    for item in kept {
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

/// Every folder above `path` (`a/b/c` → `a`, `a/b`) into `out`.
fn mark_folders(path: &str, out: &mut HashSet<SyncPath>) {
    for (i, _) in path.match_indices('/') {
        if let Ok(dir) = SyncPath::new(&path[..i]) {
            out.insert(dir);
        }
    }
}

/// A virtual file's own path: the official client's journal may name it
/// with the placeholder's suffix.
fn real_name(path: &str) -> &str {
    path.strip_suffix(VIRTUAL_FILE_SUFFIX)
        .filter(|p| !p.is_empty() && !p.ends_with('/'))
        .unwrap_or(path)
}

/// The NFC path of a row, if it has one BetterSync can address.
fn nfc_path(path: &str) -> Option<SyncPath> {
    let p = SyncPath::new(path).ok()?;
    // Only NFC names can be addressed by their path on the server.
    (p.as_str() == path && !p.is_root()).then_some(p)
}

enum Converted {
    Item {
        item: Item,
        unchanged: bool,
    },
    /// Not local; `placeholder` is its suffix placeholder, if one is here.
    Virtual {
        placeholder: Option<SyncPath>,
    },
    Skipped,
}

/// A virtual file: not imported, so the first sync downloads it. Its
/// placeholder in the suffix mode, a file of at most one byte, is noted.
fn virtual_file(row: &journal::official::OfficialItem, root: &Path) -> Converted {
    let placeholder = nfc_path(&format!("{}{VIRTUAL_FILE_SUFFIX}", real_name(&row.path)))
        .filter(|p| is_placeholder(&p.to_local(root)));
    Converted::Virtual { placeholder }
}

/// Whether `path` looks like a suffix placeholder: a regular file of at
/// most one byte (the official client writes a single space).
fn is_placeholder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() <= 1)
}

fn convert(row: &journal::official::OfficialItem, root: &Path, root_device: u64) -> Converted {
    let (kind, path) = match row.kind {
        OfficialType::File => (Kind::File, nfc_path(&row.path)),
        OfficialType::Dir => (Kind::Dir, nfc_path(&row.path)),
        OfficialType::VirtualFile => return virtual_file(row, root),
        // Still local, under its own name: a synced file like any other
        // (compared with the record below, so not uploaded unless it
        // changed). Without it here, it is virtual after all.
        OfficialType::Dehydrating => {
            let path = nfc_path(real_name(&row.path));
            let here = path.as_ref().is_some_and(|p| {
                std::fs::symlink_metadata(p.to_local(root)).is_ok_and(|m| m.is_file())
            });
            if !here {
                return virtual_file(row, root);
            }
            (Kind::File, path)
        }
        OfficialType::Other(_) => return Converted::Skipped,
    };
    let Some(path) = path else {
        return Converted::Skipped;
    };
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

/// Delete the suffix placeholders `placeholders` ([`Imported::placeholders`])
/// whose files the journal has as synced and that are here now: they only
/// stood for those files, and they have no content (at most one byte).
/// Run it after the first sync; the others are kept. Returns how many were
/// deleted.
pub fn remove_placeholders(
    root: &Path,
    journal: &Journal,
    placeholders: &[SyncPath],
) -> Result<usize, journal::Error> {
    let mut removed = 0;
    for placeholder in placeholders {
        let Some(file) = placeholder
            .as_str()
            .strip_suffix(VIRTUAL_FILE_SUFFIX)
            .and_then(nfc_path)
        else {
            continue;
        };
        let synced = journal
            .get(&file)?
            .is_some_and(|i| i.kind == Kind::File && i.local.is_some() && i.remote.is_some());
        let here = std::fs::symlink_metadata(file.to_local(root)).is_ok_and(|m| m.is_file());
        let local = placeholder.to_local(root);
        if synced && here && is_placeholder(&local) && std::fs::remove_file(&local).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// After a run that got through the whole folder: delete the placeholders
/// an import recorded ([`PLACEHOLDERS_META`]) with [`remove_placeholders`].
/// Those still here (their files didn't arrive yet) stay recorded for the
/// next time; they are ignored, so never synced. Returns how many were
/// deleted.
pub async fn finish_placeholders(root: &Path, journal: &Journal) -> Result<usize, journal::Error> {
    let Some(list) = journal.meta(PLACEHOLDERS_META)? else {
        return Ok(0);
    };
    let placeholders: Vec<SyncPath> = list.lines().filter_map(|l| SyncPath::new(l).ok()).collect();
    let removed = remove_placeholders(root, journal, &placeholders)?;
    let left: Vec<&str> = placeholders
        .iter()
        .filter(|p| std::fs::symlink_metadata(p.to_local(root)).is_ok())
        .map(SyncPath::as_str)
        .collect();
    if removed > 0 || left.is_empty() {
        journal
            .write(vec![Op::SetMeta {
                key: PLACEHOLDERS_META.into(),
                value: (!left.is_empty()).then(|| left.join("\n")),
            }])
            .await?;
    }
    Ok(removed)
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

    /// Why the imported journal can't be used for this server folder, if it
    /// can't: it is [`wrong`](Self::wrong), or the server folder is empty
    /// although the journal recorded items in it (then every file here
    /// would look deleted on the server, and go to the trash).
    pub fn mismatch(&self) -> Option<String> {
        if self.wrong() {
            Some(format!(
                "none of the {} item(s) at the top match what it recorded",
                self.server
            ))
        } else if self.server == 0 && self.base > 0 {
            Some(format!(
                "the server folder is empty, but it recorded {} item(s) at the top",
                self.base
            ))
        } else {
            None
        }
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
