//! Reading the official Nextcloud desktop client's journal (`.sync_*.db` in
//! the sync root), to adopt a folder it synced without transferring or
//! hashing anything (docs/PLAN.md, Phase 6).
//!
//! Only what adoption needs is read, read-only: the `metadata` table (one
//! row per synced item), the checksum type names, and the selective-sync
//! lists. The official client must not be running while this is read, or
//! the copy may be a moment old; the caller checks for that.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, params};

use crate::{Result, Selection};

/// What the official client appends to a virtual file's name in its suffix
/// mode (`report.pdf` → `report.pdf.nextcloud`).
pub const VIRTUAL_FILE_SUFFIX: &str = ".nextcloud";

/// The official client's item types (`ItemType` in its source).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfficialType {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A placeholder of the virtual files feature: the content isn't local
    /// (types 4 and 5: dehydrated, or dehydrated and to be downloaded). In
    /// the suffix mode the placeholder is a file of at most one byte named
    /// like the file plus [`VIRTUAL_FILE_SUFFIX`].
    VirtualFile,
    /// A file of the virtual files feature that is local but marked to be
    /// made virtual again (type 6): the content is still here, under the
    /// file's own name.
    Dehydrating,
    /// Anything else (symbolic links, skipped items).
    Other(i64),
}

/// One row of the official client's `metadata` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficialItem {
    /// Path relative to the sync root, `/`-separated, as stored.
    pub path: String,
    /// What it is.
    pub kind: OfficialType,
    /// Local inode when it was synced.
    pub inode: u64,
    /// Modification time (Unix seconds), the same on both sides.
    pub mtime: i64,
    /// Size in bytes.
    pub size: u64,
    /// The server's ETag. Empty when the client marked it for re-checking.
    pub etag: String,
    /// `oc:fileid`, taken from the `oc:id` the client stores. `None` if it
    /// doesn't look like one.
    pub file_id: Option<String>,
    /// `oc:permissions`.
    pub permissions: String,
    /// `SHA1:<hex>` when the client stored a SHA-1 checksum.
    pub checksum: Option<String>,
}

/// A selective-sync entry of the official client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficialSelective {
    /// Folder path relative to the sync root, without the trailing `/`.
    pub path: String,
    /// Which list it is on.
    pub selection: Selection,
}

/// An official client journal, open read-only.
#[derive(Debug)]
pub struct OfficialJournal {
    conn: Connection,
}

impl OfficialJournal {
    /// Open `path` read-only.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self { conn })
    }

    /// Every item, in no particular order.
    pub fn items(&self) -> Result<Vec<OfficialItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.path, m.type, m.inode, m.modtime, m.filesize, m.md5, m.fileid,
                    m.remotePerm, m.contentChecksum, c.name
             FROM metadata m LEFT JOIN checksumtype c ON c.id = m.contentChecksumTypeId",
        )?;
        let rows = stmt.query_map([], |r| {
            let kind = match r.get::<_, Option<i64>>(1)?.unwrap_or(-1) {
                0 => OfficialType::File,
                2 => OfficialType::Dir,
                4 | 5 => OfficialType::VirtualFile,
                6 => OfficialType::Dehydrating,
                t => OfficialType::Other(t),
            };
            let etag: Option<String> = r.get(5)?;
            let file_id: Option<String> = r.get(6)?;
            let sum: Option<String> = r.get(8)?;
            let sum_type: Option<String> = r.get(9)?;
            Ok(OfficialItem {
                path: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                kind,
                inode: u64::try_from(r.get::<_, Option<i64>>(2)?.unwrap_or(0)).unwrap_or(0),
                mtime: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                size: u64::try_from(r.get::<_, Option<i64>>(4)?.unwrap_or(0)).unwrap_or(0),
                etag: etag.filter(|e| e != "_invalid_").unwrap_or_default(),
                file_id: file_id.as_deref().and_then(numeric_file_id),
                permissions: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                checksum: match (sum_type.as_deref(), sum) {
                    (Some(t), Some(s)) if t.eq_ignore_ascii_case("SHA1") && !s.is_empty() => {
                        Some(format!("SHA1:{}", s.to_ascii_lowercase()))
                    }
                    _ => None,
                },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The selective-sync lists. Entries for the root are left out.
    pub fn selective(&self) -> Result<Vec<OfficialSelective>> {
        let mut stmt = self.conn.prepare("SELECT path, type FROM selectivesync")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (path, list) = row?;
            let selection = match list {
                1 => Selection::Excluded,
                2 => Selection::Approved,
                3 => Selection::Undecided,
                _ => continue,
            };
            let path = path.trim_matches('/').to_owned();
            if !path.is_empty() {
                out.push(OfficialSelective { path, selection });
            }
        }
        Ok(out)
    }
}

/// `oc:fileid` from an `oc:id`: the file id as at least 8 digits, then the
/// instance id (`00000042ocabc123` → `42`).
pub fn numeric_file_id(oc_id: &str) -> Option<String> {
    let digits = oc_id.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let n: u64 = oc_id[..digits].parse().ok()?;
    Some(n.to_string())
}

/// For tests: write an official client journal with these items and
/// selective-sync entries (`(path, list)`, list 1 excluded, 2 approved,
/// 3 undecided), with the columns adoption reads.
#[doc(hidden)]
pub fn write_for_tests(
    path: &Path,
    items: &[OfficialItem],
    selective: &[(String, i64)],
) -> Result<()> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE metadata(phash INTEGER(8), pathlen INTEGER, path VARCHAR(4096),
            inode INTEGER, uid INTEGER, gid INTEGER, mode INTEGER, modtime INTEGER(8),
            type INTEGER, md5 VARCHAR(32), fileid VARCHAR(128), remotePerm VARCHAR(128),
            filesize BIGINT, ignoredChildrenRemote INT, contentChecksum TEXT,
            contentChecksumTypeId INTEGER, PRIMARY KEY(phash));
         CREATE TABLE checksumtype(id INTEGER PRIMARY KEY, name TEXT UNIQUE);
         CREATE TABLE selectivesync (path VARCHAR(4096), type INTEGER);
         INSERT INTO checksumtype VALUES (1, 'SHA1');",
    )?;
    let tx = conn.transaction()?;
    for (i, item) in items.iter().enumerate() {
        let kind = match item.kind {
            OfficialType::File => 0,
            OfficialType::Dir => 2,
            OfficialType::VirtualFile => 4,
            OfficialType::Dehydrating => 6,
            OfficialType::Other(t) => t,
        };
        let sum = item
            .checksum
            .as_deref()
            .and_then(|c| c.strip_prefix("SHA1:"));
        tx.execute(
            "INSERT INTO metadata (phash, pathlen, path, inode, modtime, type, md5, fileid,
                remotePerm, filesize, contentChecksum, contentChecksumTypeId)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                i64::try_from(i).unwrap_or(0),
                i64::try_from(item.path.len()).unwrap_or(0),
                item.path,
                i64::try_from(item.inode).unwrap_or(0),
                item.mtime,
                kind,
                item.etag,
                item.file_id
                    .as_deref()
                    .map(|id| format!("{:0>8}ocinstance", id)),
                item.permissions,
                i64::try_from(item.size).unwrap_or(0),
                sum,
                sum.map(|_| 1),
            ],
        )?;
    }
    for (path, list) in selective {
        tx.execute(
            "INSERT INTO selectivesync (path, type) VALUES (?1, ?2)",
            params![path, list],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_ids_from_oc_ids() {
        assert_eq!(
            numeric_file_id("01568373ocamaz6ac9a9").as_deref(),
            Some("1568373")
        );
        assert_eq!(
            numeric_file_id("123456789ocx").as_deref(),
            Some("123456789")
        );
        assert_eq!(numeric_file_id("ocx"), None);
        assert_eq!(numeric_file_id(""), None);
    }

    #[test]
    fn round_trip_through_a_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".sync_abc.db");
        let item = OfficialItem {
            path: "a/b.txt".into(),
            kind: OfficialType::File,
            inode: 7,
            mtime: 1_700_000_000,
            size: 3,
            etag: "e1".into(),
            file_id: Some("42".into()),
            permissions: "RGDNVW".into(),
            checksum: Some("SHA1:abc".into()),
        };
        let invalid = OfficialItem {
            path: "a".into(),
            kind: OfficialType::Dir,
            etag: "_invalid_".into(),
            checksum: None,
            ..item.clone()
        };
        write_for_tests(
            &db,
            &[item.clone(), invalid],
            &[("/".into(), 2), ("big/".into(), 1), ("new/".into(), 3)],
        )
        .unwrap();
        let j = OfficialJournal::open(&db).unwrap();
        let mut items = j.items().unwrap();
        items.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(items[1], item);
        assert_eq!(items[0].etag, "", "_invalid_ means unknown");
        assert_eq!(items[0].kind, OfficialType::Dir);
        let sel = j.selective().unwrap();
        assert_eq!(
            sel,
            vec![
                OfficialSelective {
                    path: "big".into(),
                    selection: Selection::Excluded
                },
                OfficialSelective {
                    path: "new".into(),
                    selection: Selection::Undecided
                },
            ]
        );
    }
}
