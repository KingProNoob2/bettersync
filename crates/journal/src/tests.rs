use std::time::Instant;

use super::*;

fn p(s: &str) -> SyncPath {
    SyncPath::new(s).unwrap()
}

fn file(path: &str, inode: u64) -> Item {
    Item {
        path: p(path),
        kind: Kind::File,
        local: Some(LocalState {
            device: 1,
            inode,
            mtime_ns: 1_700_000_000_123_456_789,
            size: 42,
        }),
        remote: Some(RemoteState {
            file_id: format!("{inode}"),
            etag: format!("e{inode}"),
            mtime: 1_700_000_000,
            size: 42,
            permissions: "RGDNVW".into(),
        }),
        checksum: Some("SHA1:abc".into()),
    }
}

fn dir(path: &str) -> Item {
    Item {
        path: p(path),
        kind: Kind::Dir,
        local: None,
        remote: None,
        checksum: None,
    }
}

fn open() -> (tempfile::TempDir, Journal) {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(&tmp.path().join("journals/f1.db")).unwrap();
    (tmp, j)
}

fn paths(items: &[Item]) -> Vec<&str> {
    items.iter().map(|i| i.path.as_str()).collect()
}

#[test]
fn creates_and_migrates() {
    let (tmp, j) = open();
    assert_eq!(j.schema_version().unwrap(), schema::current_version());
    assert_eq!(j.count().unwrap(), 0);
    drop(j);
    // Reopening keeps the version and data.
    let j = Journal::open(&tmp.path().join("journals/f1.db")).unwrap();
    assert_eq!(j.schema_version().unwrap(), schema::current_version());
}

#[test]
fn refuses_newer_schema() {
    let (tmp, j) = open();
    let path = j.path().to_owned();
    drop(j);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 999).unwrap();
    drop(conn);
    assert!(matches!(
        Journal::open(&path),
        Err(Error::TooNew { found: 999, .. })
    ));
    drop(tmp);
}

#[test]
fn put_get_round_trip() {
    let (_t, j) = open();
    let mut big = file("Ünï/big.bin", u64::MAX - 1);
    big.local.as_mut().unwrap().size = u64::MAX;
    j.write_blocking(vec![Op::Put(dir("Ünï")), Op::Put(big.clone())])
        .unwrap();
    assert_eq!(j.get(&p("Ünï/big.bin")).unwrap(), Some(big));
    assert_eq!(j.get(&p("Ünï")).unwrap(), Some(dir("Ünï")));
    assert_eq!(j.get(&p("missing")).unwrap(), None);
    assert_eq!(j.by_inode(1, u64::MAX - 1).unwrap().len(), 1);
    assert_eq!(j.by_file_id(&(u64::MAX - 1).to_string()).unwrap().len(), 1);
}

#[test]
fn children_and_descendants() {
    let (_t, j) = open();
    let names = [
        "a",
        "a/x",
        "a/y",
        "a/y/z",
        "a b",
        "a-b",
        "a!",
        "ab",
        "b",
        "a/y/z/deep",
    ];
    j.write_blocking(
        names
            .iter()
            .enumerate()
            .map(|(i, n)| Op::Put(file(n, i as u64)))
            .collect(),
    )
    .unwrap();
    assert_eq!(paths(&j.children(&p("a")).unwrap()), ["a/x", "a/y"]);
    assert_eq!(
        paths(&j.descendants(&p("a")).unwrap()),
        ["a/x", "a/y", "a/y/z", "a/y/z/deep"]
    );
    assert_eq!(paths(&j.children(&p("a/y/z")).unwrap()), ["a/y/z/deep"]);
    assert_eq!(
        paths(&j.children(&SyncPath::root()).unwrap()),
        ["a", "a b", "a!", "a-b", "ab", "b"]
    );
    assert_eq!(j.all().unwrap().len(), names.len());

    // Everything but the insides of some folders, still in path order.
    let skip = |dirs: &[&str]| {
        let dirs: Vec<SyncPath> = dirs.iter().map(|d| p(d)).collect();
        let items = j.all_except(&dirs).unwrap();
        paths(&items)
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<String>>()
    };
    assert_eq!(skip(&["a/y", "a"]), ["a", "a b", "a!", "a-b", "ab", "b"]);
    assert_eq!(
        skip(&["a/y/z", "b"]),
        ["a", "a b", "a!", "a-b", "a/x", "a/y", "a/y/z", "ab", "b"]
    );
    assert_eq!(skip(&["nothing/here"]).len(), names.len());
    assert!(skip(&[""]).is_empty());
}

#[test]
fn remove_and_remove_tree() {
    let (_t, j) = open();
    j.write_blocking(
        ["a", "a/x", "a/x/y", "ab", "a!b"]
            .iter()
            .enumerate()
            .map(|(i, n)| Op::Put(file(n, i as u64)))
            .collect(),
    )
    .unwrap();
    j.write_blocking(vec![Op::Remove(p("a/x"))]).unwrap();
    assert_eq!(paths(&j.all().unwrap()), ["a", "a!b", "a/x/y", "ab"]);
    j.write_blocking(vec![Op::RemoveTree(p("a"))]).unwrap();
    assert_eq!(paths(&j.all().unwrap()), ["a!b", "ab"]);
}

#[test]
fn move_tree() {
    let (_t, j) = open();
    j.write_blocking(
        ["old", "old/1", "old/sub/2", "older", "other"]
            .iter()
            .enumerate()
            .map(|(i, n)| Op::Put(file(n, i as u64)))
            .collect(),
    )
    .unwrap();
    j.write_blocking(vec![Op::MoveTree {
        from: p("old"),
        to: p("néw/place"),
    }])
    .unwrap();
    assert_eq!(
        paths(&j.all().unwrap()),
        [
            "néw/place",
            "néw/place/1",
            "néw/place/sub/2",
            "older",
            "other"
        ]
    );
    // inode survives the move
    assert_eq!(
        j.get(&p("néw/place/1"))
            .unwrap()
            .unwrap()
            .local
            .unwrap()
            .inode,
        1
    );

    // Onto an existing path: refused, nothing changes.
    let err = j
        .write_blocking(vec![Op::MoveTree {
            from: p("older"),
            to: p("other"),
        }])
        .unwrap_err();
    assert!(matches!(err, Error::InvalidOp(_)), "{err}");
    assert!(j.get(&p("older")).unwrap().is_some());
    // Into itself: refused.
    assert!(
        j.write_blocking(vec![Op::MoveTree {
            from: p("other"),
            to: p("other/inside"),
        }])
        .is_err()
    );
}

#[test]
fn batches_are_atomic_and_isolated() {
    let (_t, j) = open();
    j.write_blocking(vec![Op::Put(file("x", 1)), Op::Put(file("y", 2))])
        .unwrap();
    // Queue three batches at once; the middle one fails.
    let good1 = j.write(vec![Op::Put(file("g1", 3))]);
    let bad = j.write(vec![
        Op::Put(file("half", 4)),
        Op::MoveTree {
            from: p("x"),
            to: p("y"),
        },
    ]);
    let good2 = j.write(vec![Op::Put(file("g2", 5))]);
    good1.wait().unwrap();
    assert!(bad.wait().is_err());
    good2.wait().unwrap();
    // The bad batch left nothing behind, the good ones committed.
    assert_eq!(j.get(&p("half")).unwrap(), None);
    assert!(j.get(&p("g1")).unwrap().is_some() && j.get(&p("g2")).unwrap().is_some());
}

#[test]
fn meta_and_uploads() {
    let (_t, j) = open();
    j.write_blocking(vec![Op::SetMeta {
        key: "root_etag".into(),
        value: Some("abc".into()),
    }])
    .unwrap();
    assert_eq!(j.meta("root_etag").unwrap().as_deref(), Some("abc"));
    j.write_blocking(vec![Op::SetMeta {
        key: "root_etag".into(),
        value: None,
    }])
    .unwrap();
    assert_eq!(j.meta("root_etag").unwrap(), None);

    let up = Upload {
        path: p("dir/big.iso"),
        upload_id: "bsync-1".into(),
        total_len: 5 << 30,
        chunk_size: 10 << 20,
        local_mtime_ns: 1,
        checksum: Some("SHA1:ff".into()),
        started_at: 1_700_000_000,
    };
    j.write_blocking(vec![Op::PutUpload(up.clone())]).unwrap();
    assert_eq!(j.upload(&p("dir/big.iso")).unwrap(), Some(up.clone()));
    // Moving the directory carries the upload along.
    j.write_blocking(vec![Op::MoveTree {
        from: p("dir"),
        to: p("moved"),
    }])
    .unwrap();
    assert_eq!(j.uploads().unwrap()[0].path, p("moved/big.iso"));
    j.write_blocking(vec![Op::RemoveUpload(p("moved/big.iso"))])
        .unwrap();
    assert!(j.uploads().unwrap().is_empty());
}

#[test]
fn pending_downloads_and_errors() {
    let (_t, j) = open();
    let pending = PendingDownload {
        item: file("dir/f", 77),
        temp: p("dir/.~bsync-1.part"),
    };
    j.write_blocking(vec![Op::PutPendingDownload(pending.clone())])
        .unwrap();
    assert_eq!(j.pending_downloads().unwrap(), [pending]);
    j.write_blocking(vec![Op::RemovePendingDownload(p("dir/f"))])
        .unwrap();
    assert!(j.pending_downloads().unwrap().is_empty());
    // Both states are needed to record it later.
    let mut partial = file("g", 1);
    partial.remote = None;
    assert!(
        j.write_blocking(vec![Op::PutPendingDownload(PendingDownload {
            item: partial,
            temp: p(".~bsync-2.part"),
        })])
        .is_err()
    );

    let err = PathError {
        path: p("a/b"),
        class: "item".into(),
        message: "HTTP 507".into(),
        attempts: 2,
        last_at: 10,
        retry_at: 70,
    };
    j.write_blocking(vec![Op::PutError(err.clone())]).unwrap();
    assert_eq!(j.errors().unwrap(), [err]);
    j.write_blocking(vec![Op::RemoveError(p("a/b"))]).unwrap();
    assert!(j.errors().unwrap().is_empty());
}

#[test]
fn migrates_a_version_1_journal() {
    let (tmp, j) = open();
    j.write_blocking(vec![Op::Put(file("keep", 1))]).unwrap();
    let path = j.path().to_owned();
    drop(j);
    // Turn it back into a version 1 journal.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE pending_downloads; DROP TABLE errors; DROP TABLE selective;
         DROP TABLE conflicts;
         PRAGMA user_version = 1;",
    )
    .unwrap();
    drop(conn);
    let j = Journal::open(&path).unwrap();
    assert_eq!(j.schema_version().unwrap(), schema::current_version());
    assert!(j.selective().unwrap().is_empty());
    assert_eq!(paths(&j.all().unwrap()), ["keep"]);
    assert!(j.errors().unwrap().is_empty());
    drop(tmp);
}

#[test]
fn async_tickets() {
    let (_t, j) = open();
    let ticket = j.write(vec![Op::Put(file("a", 1))]);
    futures::executor::block_on(ticket).unwrap();
    assert_eq!(j.count().unwrap(), 1);
}

#[test]
fn writer_flushes_on_drop() {
    let (tmp, j) = open();
    let path = j.path().to_owned();
    let tickets: Vec<_> = (0..50)
        .map(|i| j.write(vec![Op::Put(file(&format!("f{i}"), i))]))
        .collect();
    drop(tickets);
    drop(j);
    let j = Journal::open(&path).unwrap();
    assert_eq!(j.count().unwrap(), 50);
    drop(tmp);
}

/// 100k items in one batch, then reading them all back. Prints timings;
/// the assertion is generous so slow CI machines pass.
#[test]
fn hundred_thousand_items() {
    let (_t, j) = open();
    let items: Vec<Op> = (0..100_000u64)
        .map(|i| {
            Op::Put(file(
                &format!("d{:03}/sub{:02}/file-{i:06}.txt", i % 997, i % 13),
                i,
            ))
        })
        .collect();
    let t = Instant::now();
    j.write_blocking(items).unwrap();
    let write = t.elapsed();
    let t = Instant::now();
    let all = j.all().unwrap();
    let read = t.elapsed();
    assert_eq!(all.len(), 100_000);
    let t = Instant::now();
    for i in (0..100_000u64).step_by(1000) {
        assert_eq!(j.by_inode(1, i).unwrap().len(), 1);
    }
    let lookups = t.elapsed();
    #[allow(clippy::print_stderr)]
    {
        eprintln!(
            "100k items: write {write:.2?}, read all {read:.2?}, 100 inode lookups {lookups:.2?}"
        );
    }
    assert!(write.as_secs() < 30 && read.as_secs() < 30);
}

#[test]
fn selective_states() {
    use crate::{Selection, SelectiveEntry};
    let (_d, j) = open();
    assert_eq!(j.selective().unwrap(), vec![]);
    let big = SelectiveEntry {
        path: p("Videos"),
        selection: Selection::Undecided,
        size: Some(1 << 33),
    };
    let old = SelectiveEntry {
        path: p("Archive"),
        selection: Selection::Excluded,
        size: None,
    };
    j.write_blocking(vec![
        Op::PutSelective(big.clone()),
        Op::PutSelective(old.clone()),
    ])
    .unwrap();
    assert_eq!(j.selective().unwrap(), vec![old, big.clone()]);
    let approved = SelectiveEntry {
        selection: Selection::Approved,
        ..big
    };
    j.write_blocking(vec![
        Op::RemoveSelective(p("Archive")),
        Op::PutSelective(approved.clone()),
    ])
    .unwrap();
    assert_eq!(j.selective().unwrap(), vec![approved]);
}

#[test]
fn conflict_records() {
    use crate::{ConflictRecord, ConflictSide};
    let (_d, j) = open();
    let c = ConflictRecord {
        path: p("a/b.txt"),
        kind: "both-modified".into(),
        local: Some(ConflictSide {
            path: p("a/b.txt"),
            kind: Kind::File,
            size: 3,
            mtime: 1_700_000_000,
            etag: None,
        }),
        remote: Some(ConflictSide {
            path: p("a/b.txt"),
            kind: Kind::File,
            size: 5,
            mtime: 1_700_000_100,
            etag: Some("e7".into()),
        }),
        found_at: 1_700_000_200,
        staged: Some("/tmp/stage/b.txt".into()),
        staged_etag: Some("e7".into()),
    };
    let gone = ConflictRecord {
        path: p("z"),
        kind: "deleted-on-server".into(),
        remote: None,
        staged: None,
        staged_etag: None,
        ..c.clone()
    };
    j.write_blocking(vec![
        Op::PutConflict(c.clone()),
        Op::PutConflict(gone.clone()),
    ])
    .unwrap();
    assert_eq!(j.conflicts().unwrap(), vec![c, gone]);
    j.write_blocking(vec![Op::RemoveConflict(p("a/b.txt"))])
        .unwrap();
    assert_eq!(j.conflicts().unwrap().len(), 1);
}

#[test]
fn selective_entries_move_with_their_folder() {
    use crate::{Selection, SelectiveEntry};
    let (_d, j) = open();
    let excluded = |path: &str| SelectiveEntry {
        path: p(path),
        selection: Selection::Excluded,
        size: None,
    };
    j.write_blocking(vec![
        Op::Put(file("Projects", 1)),
        Op::PutSelective(excluded("Projects/Video")),
        Op::PutSelective(excluded("Projectsfoo")),
    ])
    .unwrap();
    j.write_blocking(vec![Op::MoveTree {
        from: p("Projects"),
        to: p("Work"),
    }])
    .unwrap();
    let paths: Vec<String> = j
        .selective()
        .unwrap()
        .iter()
        .map(|e| e.path.to_string())
        .collect();
    assert_eq!(paths, ["/Projectsfoo", "/Work/Video"]);
}

/// Rows of `selective` and `uploads` left at the destination (of a folder
/// deleted since: removing its items leaves them) give way to the moved
/// folder's own (bug: the move failed on their primary key, every run).
#[test]
fn a_move_replaces_stale_rows_at_its_destination() {
    use crate::{Selection, SelectiveEntry};
    let (_d, j) = open();
    let entry = |path: &str, selection| SelectiveEntry {
        path: p(path),
        selection,
        size: None,
    };
    let upload = |path: &str, id: &str| Upload {
        path: p(path),
        upload_id: id.into(),
        total_len: 100,
        chunk_size: 10,
        local_mtime_ns: 1,
        checksum: None,
        started_at: 1_700_000_000,
    };
    j.write_blocking(vec![
        Op::Put(dir("A")),
        Op::Put(dir("B")),
        Op::PutSelective(entry("A/Raw", Selection::Approved)),
        Op::PutSelective(entry("A/Old", Selection::Excluded)),
        Op::PutSelective(entry("B/Raw", Selection::Excluded)),
        Op::PutUpload(upload("A/big.iso", "stale")),
        Op::PutUpload(upload("B/big.iso", "live")),
    ])
    .unwrap();
    // The server deletes A; the user then renames B to A.
    j.write_blocking(vec![Op::RemoveTree(p("A"))]).unwrap();
    j.write_blocking(vec![Op::MoveTree {
        from: p("B"),
        to: p("A"),
    }])
    .unwrap();
    let selective: Vec<_> = j
        .selective()
        .unwrap()
        .into_iter()
        .map(|e| (e.path.to_string(), e.selection))
        .collect();
    assert_eq!(selective, [("/A/Raw".to_owned(), Selection::Excluded)]);
    let uploads: Vec<_> = j
        .uploads()
        .unwrap()
        .into_iter()
        .map(|u| (u.path.to_string(), u.upload_id))
        .collect();
    assert_eq!(uploads, [("/A/big.iso".to_owned(), "live".to_owned())]);
    assert_eq!(paths(&j.descendants(&p("A")).unwrap()), Vec::<&str>::new());
}

/// Another process (`bsync`) writing at the same time makes a write wait
/// for it, not fail: a move reads before it writes, and a deferred
/// transaction would fail at once with SQLITE_BUSY_SNAPSHOT.
#[test]
fn a_write_waits_for_another_process() {
    let (_t, j) = open();
    j.write_blocking(vec![Op::Put(dir("a")), Op::Put(file("a/x", 1))])
        .unwrap();
    let other = rusqlite::Connection::open(j.path()).unwrap();
    other
        .execute_batch(
            "BEGIN IMMEDIATE; INSERT OR REPLACE INTO meta (key, value) VALUES ('other', '1');",
        )
        .unwrap();
    let ticket = j.write(vec![Op::MoveTree {
        from: p("a"),
        to: p("b"),
    }]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    other.execute_batch("COMMIT").unwrap();
    ticket.wait().unwrap();
    assert!(j.get(&p("b/x")).unwrap().is_some());
    assert_eq!(j.meta("other").unwrap().as_deref(), Some("1"));
}

/// Two processes opening a new journal at once: one creates it, the other
/// finds it done.
#[test]
fn two_opens_at_once_both_work() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("new.db");
    let start = std::sync::Arc::new(std::sync::Barrier::new(4));
    let opened: Vec<_> = (0..4)
        .map(|_| {
            let (path, start) = (path.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                Journal::open(&path).map(|_| ())
            })
        })
        .collect();
    for t in opened {
        t.join().unwrap().unwrap();
    }
}
