//! The real executor and `sync_once` against a temp dir and `testkit`'s
//! in-memory server, with faults injected at every server call.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use engine::exec::{ExecOptions, Executor, FailClass, OpStatus, Trash};
use engine::ignore::IgnoreRules;
use engine::reconcile::{ConflictKind, Op};
use engine::sync::{Folder, LocalScope, Report, SyncError, SyncOptions, sync_once};
use journal::Journal;
use nc_api::RetryPolicy;
use sync_path::SyncPath;
use testkit::{Fault, Faulty, MemRemote, p};
use tokio_util::sync::CancellationToken;

/// A local folder, its journal, a trash folder and a server.
struct Site {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    trash: PathBuf,
    journal: Journal,
    remote: Faulty<MemRemote>,
    rules: IgnoreRules,
    exec: ExecOptions,
}

impl Site {
    fn new() -> Self {
        Self::with_remote(MemRemote::default())
    }

    fn with_remote(remote: MemRemote) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("local");
        let trash = tmp.path().join("trash");
        std::fs::create_dir(&root).unwrap();
        let journal = Journal::open(&tmp.path().join("journal.db")).unwrap();
        let exec = ExecOptions {
            retry: RetryPolicy {
                max_attempts: 3,
                base_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(2),
            },
            chunk_threshold: 100,
            chunk_size: 16,
            trash: Trash::Folder(trash.clone()),
            ..ExecOptions::default()
        };
        Self {
            _tmp: tmp,
            root,
            trash,
            journal,
            remote: Faulty::new(remote),
            rules: IgnoreRules::new("").unwrap(),
            exec,
        }
    }

    fn opts(&self) -> SyncOptions {
        SyncOptions {
            exec: self.exec.clone(),
            confirmed: true,
            ..SyncOptions::default()
        }
    }

    /// One run. `None` if it crashed (a fault cancelled it).
    async fn run(&self, opts: &SyncOptions) -> Option<Result<Report, SyncError>> {
        let folder = Folder {
            root: self.root.clone(),
            journal: &self.journal,
            ignore: &self.rules,
        };
        let cancel = CancellationToken::new();
        self.remote.set_crash_token(cancel.clone());
        // A crash drops the run wherever it is, like a killed process.
        tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            r = sync_once(&folder, &self.remote, opts, &cancel, None) => Some(r),
        }
    }

    async fn sync(&self) -> Report {
        self.run(&self.opts()).await.expect("no crash").unwrap()
    }

    /// Sync until a run plans nothing; return the last report. Failed and
    /// crashed runs count as runs, like a user just syncing again.
    async fn settle(&self) -> Report {
        for _ in 0..8 {
            if let Some(Ok(r)) = self.run(&self.opts()).await
                && r.plan.ops.is_empty()
            {
                return r;
            }
        }
        panic!(
            "no quiet run after 8 runs: {:#?}",
            self.sync().await.plan.ops
        );
    }

    /// After a sync, the next run only records what the server says now
    /// (the folders it changed have new ETags; new files get their
    /// permissions), and the run after that lists the root and nothing else.
    async fn assert_quiet_after(&self) {
        let second = self.sync().await;
        assert!(
            second
                .plan
                .ops
                .iter()
                .all(|o| matches!(o.op, Op::Record { .. })),
            "{:#?}",
            second.plan.ops
        );
        let third = self.sync().await;
        assert!(third.plan.ops.is_empty(), "{:#?}", third.plan.ops);
        assert_eq!(third.listed, 1);
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.path(rel)).ok()
    }

    fn server_write(&self, rel: &str, content: &str) {
        let path = p(rel);
        self.remote.with(|s| {
            let mut missing = vec![];
            let mut cur = path.parent();
            while let Some(d) = cur.filter(|d| !d.is_root()) {
                if s.get(&d).is_none() {
                    missing.push(d.clone());
                }
                cur = d.parent();
            }
            for d in missing.iter().rev() {
                s.mkdir(d).unwrap();
            }
            s.write(&path, content).unwrap();
        });
    }

    fn server_read(&self, rel: &str) -> Option<String> {
        self.remote.server().get(&p(rel)).map(|n| n.content.clone())
    }

    /// Path → content (`None` for folders), leaving out BetterSync's own
    /// temporary files.
    fn local_tree(&self) -> BTreeMap<String, Option<String>> {
        fn walk(dir: &Path, rel: &str, out: &mut BTreeMap<String, Option<String>>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let name = e.file_name().into_string().unwrap();
                if name.starts_with(".~bsync-") {
                    continue;
                }
                let r = if rel.is_empty() {
                    name
                } else {
                    format!("{rel}/{name}")
                };
                if e.file_type().unwrap().is_dir() {
                    out.insert(r.clone(), None);
                    walk(&e.path(), &r, out);
                } else {
                    out.insert(r, Some(std::fs::read_to_string(e.path()).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.root, "", &mut out);
        out
    }

    fn remote_tree(&self) -> BTreeMap<String, Option<String>> {
        self.remote
            .server()
            .nodes()
            .map(|n| {
                let c = (n.kind == engine::reconcile::Kind::File).then(|| n.content.clone());
                (n.path.as_str().to_owned(), c)
            })
            .collect()
    }

    fn assert_in_sync(&self) {
        assert_eq!(self.local_tree(), self.remote_tree());
    }

    fn trashed(&self) -> usize {
        std::fs::read_dir(&self.trash).map_or(0, Iterator::count)
    }
}

fn count(log: &[&str], name: &str) -> usize {
    log.iter().filter(|c| **c == name).count()
}

fn big(tag: &str) -> String {
    format!("{tag}:{}", "0123456789".repeat(20))
}

#[tokio::test]
async fn first_sync_uploads_a_tree() {
    let s = Site::new();
    s.write("a.txt", "a");
    s.write("d/b.txt", "bb");
    std::fs::create_dir_all(s.path("d/empty")).unwrap();
    s.write("d/big.bin", &big("x"));
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    s.assert_in_sync();
    let log = s.remote.log();
    // Small new files in one bulk request, the big one in chunks.
    // One bulk request per folder whose files are ready together.
    assert_eq!(count(&log, "bulk"), 2, "{log:?}");
    assert_eq!(count(&log, "put"), 0, "{log:?}");
    assert_eq!(count(&log, "chunk_start"), 1);
    assert_eq!(count(&log, "chunk_put"), 13);
    assert_eq!(count(&log, "chunk_finish"), 1);
    s.assert_quiet_after().await;
}

#[tokio::test]
async fn first_sync_downloads_a_tree() {
    let s = Site::new();
    s.server_write("a.txt", "a");
    s.server_write("d/e/b.txt", "bb");
    s.remote.with(|srv| srv.mkdir(&p("empty")).unwrap());
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    s.assert_in_sync();
    // The server's modification time is kept.
    let mtime = std::fs::metadata(s.path("a.txt"))
        .unwrap()
        .modified()
        .unwrap();
    let server_mtime = s.remote.server().get(&p("a.txt")).unwrap().mtime;
    assert_eq!(
        mtime
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        u64::try_from(server_mtime).unwrap()
    );
    s.assert_quiet_after().await;
}

#[tokio::test]
async fn changes_on_both_sides_converge() {
    let s = Site::new();
    s.write("keep.txt", "k");
    s.write("edit-here.txt", "1");
    s.write("edit-there.txt", "1");
    s.write("move-me/f.txt", "f");
    s.write("gone-here.txt", "g");
    s.write("gone-there.txt", "g");
    s.write("dir/x.txt", "x");
    s.settle().await;

    s.write("edit-here.txt", "local edit");
    s.server_write("edit-there.txt", "server edit");
    std::fs::rename(s.path("move-me"), s.path("moved")).unwrap();
    std::fs::remove_file(s.path("gone-here.txt")).unwrap();
    s.remote
        .with(|srv| srv.remove(&p("gone-there.txt")).unwrap());
    s.remote
        .with(|srv| srv.rename(&p("dir/x.txt"), &p("x-renamed.txt")).unwrap());
    s.write("new-here.txt", "new");
    s.server_write("new-there/n.txt", "new");

    let r = s.settle().await;
    assert!(r.plan.conflicts.is_empty());
    s.assert_in_sync();
    assert_eq!(s.read("edit-there.txt").as_deref(), Some("server edit"));
    assert_eq!(
        s.server_read("edit-here.txt").as_deref(),
        Some("local edit")
    );
    assert_eq!(s.server_read("moved/f.txt").as_deref(), Some("f"));
    assert_eq!(s.read("x-renamed.txt").as_deref(), Some("x"));
    // The server's delete went to the local trash.
    assert_eq!(s.trashed(), 1);
}

#[tokio::test]
async fn single_puts_without_bulk_upload() {
    let s = Site::with_remote(MemRemote::default().without_bulk());
    s.write("a", "a");
    s.write("b", "b");
    assert!(s.sync().await.clean());
    assert_eq!(count(&s.remote.log(), "put"), 2);
    s.assert_in_sync();
}

#[tokio::test]
async fn edits_are_uploaded_with_if_match() {
    let s = Site::new();
    s.write("f", "one");
    s.settle().await;
    s.write("f", "two!");
    // Someone else changes it between our listing and our upload.
    let dry = s
        .run(&SyncOptions {
            dry_run: true,
            ..s.opts()
        })
        .await
        .unwrap()
        .unwrap();
    s.remote.with(|srv| srv.write(&p("f"), "theirs").unwrap());
    let ex = Executor::new(&s.remote, &s.journal, &s.root, s.exec.clone());
    let out = ex
        .run(&dry.plan, &BTreeSet::new(), &CancellationToken::new())
        .await;
    assert!(
        matches!(&out.status[..], [OpStatus::Failed(e)] if e.class == FailClass::Changed),
        "{out:#?}"
    );
    assert_eq!(s.server_read("f").as_deref(), Some("theirs"));
    // The next run sees both edits: ask.
    let r = s.sync().await;
    let kinds: Vec<_> = r.plan.conflicts.iter().map(|c| c.kind.clone()).collect();
    assert_eq!(kinds, [ConflictKind::BothModified]);
}

#[tokio::test]
async fn downloads_never_overwrite_a_local_edit() {
    let s = Site::new();
    s.write("f", "one");
    s.settle().await;
    s.server_write("f", "server two");
    let dry = s
        .run(&SyncOptions {
            dry_run: true,
            ..s.opts()
        })
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(&dry.plan.ops[0].op, Op::Download { .. }));
    // Edited here after the scan.
    s.write("f", "local edit!");
    let ex = Executor::new(&s.remote, &s.journal, &s.root, s.exec.clone());
    let out = ex
        .run(&dry.plan, &BTreeSet::new(), &CancellationToken::new())
        .await;
    assert!(matches!(&out.status[0], OpStatus::Failed(e) if e.class == FailClass::Changed));
    assert_eq!(s.read("f").as_deref(), Some("local edit!"));
    assert!(s.journal.pending_downloads().unwrap().is_empty());
    // No temporary file left behind.
    assert_eq!(std::fs::read_dir(&s.root).unwrap().count(), 1);
}

#[tokio::test]
async fn local_deletes_go_to_the_trash() {
    let s = Site::new();
    s.write("f", "f");
    s.write("d/g", "g");
    s.settle().await;
    s.remote.with(|srv| {
        srv.remove(&p("f")).unwrap();
        srv.remove(&p("d")).unwrap();
    });
    assert!(s.sync().await.clean());
    assert_eq!(s.trashed(), 2);
    assert!(s.local_tree().is_empty());
}

#[tokio::test]
async fn transient_errors_are_retried_within_the_run() {
    let s = Site::new();
    s.write("f", "f");
    s.settle().await;
    s.write("f", "edited");
    let base = s.remote.calls();
    // Call 1 is the listing; 2 and 3 are the first two upload attempts.
    s.remote.inject(base + 2, Fault::Fail(503));
    s.remote.inject(base + 3, Fault::Fail(0));
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    assert_eq!(s.server_read("f").as_deref(), Some("edited"));
}

/// The server keeps no checksum for bulk uploads, so a bulk upload whose
/// answer was lost leaves files that look created on both sides. The next
/// run downloads them to compare instead of reporting conflicts.
#[tokio::test]
async fn files_of_a_lost_bulk_answer_are_compared_not_conflicted() {
    let s = Site::new();
    s.write("a", "a");
    s.write("b", "b");
    let base = s.remote.calls();
    // Call 1 lists the root, call 2 is the bulk upload: it lands, and the
    // process dies before it hears back.
    s.remote.inject(base + 2, Fault::CrashAfter);
    // (Killed, or stopped as if by Ctrl-C: either way nothing is recorded.)
    let _ = s.run(&s.opts()).await;
    assert_eq!(s.journal.count().unwrap(), 0);
    let r = s.sync().await;
    assert!(r.plan.conflicts.is_empty(), "{:#?}", r.plan.conflicts);
    assert_eq!(r.compared, 2);
    assert!(
        r.plan.ops.iter().all(|o| matches!(o.op, Op::Record { .. })),
        "{:#?}",
        r.plan.ops
    );
    s.assert_in_sync();
    // Recorded with the checksum: nothing to compare any more.
    s.sync().await;
    assert_eq!(s.sync().await.compared, 0);
}

#[tokio::test]
async fn item_errors_wait_before_the_next_attempt() {
    let s = Site::with_remote(MemRemote::default().without_bulk());
    s.write("f", "f");
    s.write("g", "g");
    let base = s.remote.calls();
    s.remote.inject(base + 2, Fault::Fail(403));
    let r = s.sync().await;
    let out = r.outcome.unwrap();
    assert_eq!(out.failures().count(), 1);
    let errors = s.journal.errors().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].class, "item");
    assert_eq!(errors[0].attempts, 1);
    // The next run leaves it alone until the backoff passes...
    let r = s.sync().await;
    assert_eq!(r.waiting, 1);
    let status = r.outcome.unwrap().status;
    let upload = r
        .plan
        .ops
        .iter()
        .position(|o| matches!(o.op, Op::Upload { .. }))
        .unwrap();
    assert_eq!(status[upload], OpStatus::Held);
    // ...unless asked to retry now.
    let r = s
        .run(&SyncOptions {
            retry_now: true,
            ..s.opts()
        })
        .await
        .unwrap()
        .unwrap();
    assert!(r.clean());
    assert!(s.journal.errors().unwrap().is_empty());
    s.assert_in_sync();
}

fn failed_with(r: &Report, class: FailClass) -> BTreeSet<String> {
    let out = r.outcome.as_ref().unwrap();
    r.plan
        .ops
        .iter()
        .zip(&out.status)
        .filter(|(_, st)| matches!(st, OpStatus::Failed(e) if e.class == class))
        .map(|(o, _)| engine::sync::op_path(&o.op).as_str().to_owned())
        .collect()
}

#[tokio::test]
async fn a_full_server_stops_the_uploads_that_dont_fit() {
    let mut s = Site::with_remote(MemRemote::default().without_bulk());
    // One at a time, so the order is known: by path.
    s.exec.transfers = 1;
    for (name, size) in [("a", 10), ("b", 30), ("c", 20), ("d", 5)] {
        s.write(name, &"x".repeat(size));
    }
    s.server_write("down", "from the server");
    // The server takes nothing of 20 bytes or more.
    s.remote.fail_named("put", Some(Fault::Fail(507)));
    let r = s.sync().await;
    // a (10) is refused: b (30) and c (20) aren't even tried; d (5) is.
    assert_eq!(count(&s.remote.log(), "put"), 2);
    let failed = failed_with(&r, FailClass::QuotaFull);
    assert_eq!(failed, ["a", "b", "c", "d"].map(String::from).into());
    assert!(r.outcome.as_ref().unwrap().stopped.is_none());
    // Everything else went ahead.
    assert_eq!(s.read("down").as_deref(), Some("from the server"));
    let errors = s.journal.errors().unwrap();
    assert_eq!(errors.len(), 4);
    assert!(errors.iter().all(|e| e.class == "quota"), "{errors:?}");
    // Space was freed: the next attempt sends them all.
    s.remote.fail_named("put", None);
    let r = s
        .run(&SyncOptions {
            retry_now: true,
            ..s.opts()
        })
        .await
        .unwrap()
        .unwrap();
    assert!(r.clean(), "{:#?}", r.plan.ops);
    assert!(s.journal.errors().unwrap().is_empty());
    s.assert_in_sync();
}

/// Chunks grow once an upload shows the connection is fast: the next
/// upload (also in a later run) sends fewer, larger chunks.
#[tokio::test]
async fn chunks_grow_after_a_fast_upload() {
    let mut s = Site::new();
    s.exec.max_chunk_size = 64;
    s.write("a.bin", &big("a"));
    s.settle().await;
    let first = count(&s.remote.log(), "chunk_put");
    assert_eq!(first, 13, "16-byte chunks for 200 bytes");

    // The in-memory server is instant, so the next upload uses the
    // largest chunks.
    s.write("b.bin", &big("b"));
    s.settle().await;
    let second = count(&s.remote.log(), "chunk_put") - first;
    assert_eq!(second, 4, "64-byte chunks for 200 bytes");
    assert_eq!(s.server_read("b.bin"), Some(big("b")));
}

/// A file locked on the server (files_lock, or another client's upload)
/// waits and is tried again; the error says who has it, if the server says.
#[tokio::test]
async fn a_file_locked_on_the_server_waits_and_says_who_has_it() {
    let s = Site::with_remote(MemRemote::default().without_bulk());
    s.write("report.txt", "v1");
    s.write("notes.txt", "v1");
    s.write("old.txt", "v1");
    s.settle().await;
    let server = s.remote.inner();
    server.lock_file(&p("report.txt"), Some("open in Nextcloud Office by Ann"));
    server.lock_file(&p("notes.txt"), None);
    server.lock_file(&p("old.txt"), Some("locked by Bob"));
    s.write("report.txt", "v2 from here");
    s.write("notes.txt", "v2 from here");
    std::fs::remove_file(s.path("old.txt")).unwrap();

    let r = s.sync().await;
    let failed = failed_with(&r, FailClass::Transient);
    assert_eq!(failed.len(), 3, "{:#?}", r.outcome);
    let errors = s.journal.errors().unwrap();
    let message = |path: &str| {
        errors
            .iter()
            .find(|e| e.path == p(path))
            .map(|e| e.message.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        message("report.txt"),
        "/report.txt is open in Nextcloud Office by Ann on the server"
    );
    assert_eq!(
        message("old.txt"),
        "/old.txt is locked by Bob on the server"
    );
    assert!(message("notes.txt").contains("is locked"), "{errors:?}");
    assert!(errors.iter().all(|e| e.class == "transient"), "{errors:?}");
    assert_eq!(s.server_read("report.txt").as_deref(), Some("v1"));
    assert_eq!(s.server_read("old.txt").as_deref(), Some("v1"));

    for f in ["report.txt", "notes.txt", "old.txt"] {
        server.unlock_file(&p(f));
    }
    let r = s
        .run(&SyncOptions {
            retry_now: true,
            ..s.opts()
        })
        .await
        .unwrap()
        .unwrap();
    assert!(r.clean(), "{:#?}", r.outcome);
    assert_eq!(s.server_read("report.txt").as_deref(), Some("v2 from here"));
    assert_eq!(s.server_read("old.txt"), None);
    assert!(s.journal.errors().unwrap().is_empty());
}

#[tokio::test]
async fn a_full_disk_stops_the_downloads_that_dont_fit() {
    let mut s = Site::new();
    s.exec.transfers = 1;
    for (name, size) in [("a", 10), ("b", 30), ("c", 5)] {
        s.server_write(name, &"x".repeat(size));
    }
    s.write("up", "from here");
    s.remote.fail_named("get", Some(Fault::DiskFull));
    let r = s.sync().await;
    // a is refused, b isn't tried, c is.
    assert_eq!(count(&s.remote.log(), "get"), 2);
    assert_eq!(
        failed_with(&r, FailClass::DiskFull),
        ["a", "b", "c"].map(String::from).into()
    );
    assert_eq!(s.server_read("up").as_deref(), Some("from here"));
    assert!(
        s.journal
            .errors()
            .unwrap()
            .iter()
            .all(|e| e.class == "disk-full")
    );
    s.remote.fail_named("get", None);
    let r = s
        .run(&SyncOptions {
            retry_now: true,
            ..s.opts()
        })
        .await
        .unwrap()
        .unwrap();
    assert!(r.clean(), "{:#?}", r.plan.ops);
    s.assert_in_sync();
}

#[tokio::test]
async fn maintenance_mode_stops_the_run() {
    let s = Site::with_remote(MemRemote::default().without_bulk());
    s.write("a", "a");
    s.write("b", "b");
    let base = s.remote.calls();
    s.remote.inject(base + 2, Fault::Maintenance);
    let r = s.sync().await;
    let stopped = r.outcome.unwrap().stopped.unwrap();
    assert_eq!(stopped.class, FailClass::Fatal);
    assert!(stopped.message.contains("maintenance mode"), "{stopped}");
    // Not the files' fault: nothing is held back for them.
    assert!(s.journal.errors().unwrap().is_empty());
    // A server in maintenance from the start: discovery fails.
    s.remote.fail_all_with(Some(Fault::Maintenance));
    let e = s.run(&s.opts()).await.unwrap().unwrap_err();
    assert!(e.to_string().contains("maintenance") || format!("{e:?}").contains("maintenance"));
    s.remote.fail_all_with(None);
    s.settle().await;
    s.assert_in_sync();
}

#[tokio::test]
async fn auth_errors_stop_the_run() {
    let s = Site::with_remote(MemRemote::default().without_bulk());
    s.write("a", "a");
    s.write("b", "b");
    let base = s.remote.calls();
    s.remote.inject(base + 2, Fault::Fail(401));
    let r = s.sync().await;
    let out = r.outcome.unwrap();
    assert_eq!(out.stopped.as_ref().map(|e| e.class), Some(FailClass::Auth));
    // Auth errors aren't per-path errors.
    assert!(s.journal.errors().unwrap().is_empty());
    s.settle().await;
    s.assert_in_sync();
}

#[tokio::test]
async fn chunked_uploads_resume_after_a_crash() {
    let s = Site::new();
    s.write("big", &big("one"));
    let base = s.remote.calls();
    // list, chunk_start, then chunk puts: crash on the 6th call.
    s.remote.inject(base + 6, Fault::Crash);
    let _ = s.run(&s.opts()).await;
    assert_eq!(
        s.journal.uploads().unwrap().len(),
        1,
        "{:?}",
        s.remote.log()
    );
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    let log = s.remote.log();
    assert_eq!(count(&log, "chunk_start"), 1, "{log:?}");
    assert_eq!(count(&log, "chunk_done"), 1);
    assert!(s.journal.uploads().unwrap().is_empty());
    s.assert_in_sync();
}

#[tokio::test]
async fn interrupted_downloads_are_recorded_or_cleaned_up() {
    let s = Site::new();
    s.server_write("placed", "p");
    s.server_write("not-placed", "n");
    s.settle().await;
    // Pretend a run died between renaming "placed" into place and recording
    // it, and before renaming "not-placed".
    let item = |path: &str| s.journal.get(&p(path)).unwrap().unwrap();
    let mut placed = item("placed");
    s.journal
        .write_blocking(vec![journal::Op::Remove(p("placed"))])
        .unwrap();
    placed.remote.as_mut().unwrap().etag = "new".into();
    let temp = s.path(".~bsync-1.part");
    std::fs::write(&temp, "n2").unwrap();
    let mut other = item("not-placed");
    let meta = std::fs::metadata(&temp).unwrap();
    let id = platform::file_identity(&temp, &meta).unwrap();
    other.local.as_mut().unwrap().inode = id.inode;
    s.journal
        .write_blocking(vec![
            journal::Op::PutPendingDownload(journal::PendingDownload {
                item: placed.clone(),
                temp: p(".~bsync-0.part"),
            }),
            journal::Op::PutPendingDownload(journal::PendingDownload {
                item: other,
                temp: p(".~bsync-1.part"),
            }),
        ])
        .unwrap();
    let n = engine::exec::recover(&s.journal, &s.root).unwrap();
    assert_eq!(n, 2);
    assert_eq!(s.journal.get(&p("placed")).unwrap(), Some(placed));
    assert!(!temp.exists());
    assert!(s.journal.pending_downloads().unwrap().is_empty());
}

/// Set up a synced folder, then make changes that need every kind of op.
async fn scenario(s: &Site) {
    s.write("up/small.txt", "s");
    s.write("edit.txt", "1");
    s.write("dir/a.txt", "a");
    s.write("dir/sub/b.txt", "b");
    s.write("del-here/x", "x");
    s.server_write("del-there/y", "y");
    s.server_write("down/z.txt", "z");
    s.settle().await;

    s.write("new/one.txt", "one");
    s.write("new/two.txt", "two");
    s.write("huge.bin", &big("huge"));
    s.write("edit.txt", "edited here");
    std::fs::rename(s.path("dir"), s.path("dir-renamed")).unwrap();
    std::fs::remove_dir_all(s.path("del-here")).unwrap();
    s.remote.with(|srv| {
        srv.remove(&p("del-there")).unwrap();
        srv.rename(&p("down/z.txt"), &p("down/z-moved.txt"))
            .unwrap();
    });
    s.server_write("down/new.txt", "fresh");
    s.server_write("up/small.txt", "server edit");
}

/// Kill the run at every server call, three ways, and check the next runs
/// finish the job exactly as an uninterrupted run would.
#[tokio::test]
async fn interrupted_at_any_call_the_next_runs_finish_the_job() {
    let twin = Site::new();
    scenario(&twin).await;
    let before = twin.remote.calls();
    let r = twin.settle().await;
    assert!(r.plan.conflicts.is_empty());
    let calls = twin.remote.calls() - before;
    let expect = (twin.local_tree(), twin.remote_tree());
    assert_eq!(expect.0, expect.1);

    let mut cases = 0;
    for fault in [
        Fault::LoseAnswer,
        Fault::Crash,
        Fault::CrashAfter,
        Fault::Fail(500),
    ] {
        for k in 1..=calls + 2 {
            let s = Site::new();
            scenario(&s).await;
            s.remote.inject(s.remote.calls() + k, fault);
            let first = s.run(&s.opts()).await;
            let first_log = s.remote.log();
            let pending = s.journal.pending_downloads().unwrap();
            let r = s.settle().await;
            let conflicts: Vec<_> = r
                .plan
                .conflicts
                .iter()
                .map(|c| (c.path.clone(), c.kind.clone()))
                .collect();
            assert!(
                conflicts.is_empty(),
                "{fault:?} at call {k}: {conflicts:?}\nfirst run crashed: {}\npending after it: {:?}\nlog: {first_log:?}",
                first.is_none(),
                pending
                    .iter()
                    .map(|p| p.item.path.as_str())
                    .collect::<Vec<_>>(),
            );
            assert_eq!(
                (s.local_tree(), s.remote_tree()),
                expect,
                "{fault:?} at call {k} ({:?})",
                s.remote.log().get(usize::try_from(k).unwrap() - 1)
            );
            assert!(s.journal.pending_downloads().unwrap().is_empty());
            cases += 1;
        }
    }
    assert!(cases > 40, "only {cases} cases");
}

fn dirs(list: &[&str]) -> LocalScope {
    LocalScope::Dirs(
        list.iter()
            .map(|d| if d.is_empty() { SyncPath::root() } else { p(d) })
            .collect(),
    )
}

impl Site {
    async fn targeted(&self, scope: LocalScope) -> Report {
        let opts = SyncOptions {
            local_scope: scope,
            ..self.opts()
        };
        self.run(&opts).await.expect("no crash").unwrap()
    }
}

/// A targeted run scans the folders it's told about; a change elsewhere
/// that nobody reported waits for the next full run.
#[tokio::test]
async fn a_targeted_run_scans_the_dirty_folders_only() {
    let s = Site::new();
    s.write("a/1", "1");
    s.write("b/2", "2");
    s.write("c/3", "3");
    s.settle().await;
    s.write("a/new", "new");
    s.write("b/2", "unreported");
    let r = s.targeted(dirs(&["a"])).await;
    assert_eq!(r.scanned_dirs, 1);
    assert_eq!(r.scanned, 2);
    assert_eq!(s.server_read("a/new").as_deref(), Some("new"));
    assert_eq!(s.server_read("b/2").as_deref(), Some("2"));
    s.settle().await;
    assert_eq!(s.server_read("b/2").as_deref(), Some("unreported"));
    s.assert_in_sync();
}

/// Folders whose contents changed on the server are scanned too, so an
/// unreported local edit of the same file is seen (a conflict), never
/// overwritten.
#[tokio::test]
async fn a_targeted_run_scans_where_the_server_changed() {
    let s = Site::new();
    s.write("b/2", "2");
    s.write("c/3", "3");
    s.settle().await;
    s.write("b/2", "local edit");
    s.server_write("b/2", "server edit");
    s.server_write("d/new", "new on the server");
    let r = s.targeted(dirs(&[])).await;
    assert_eq!(
        r.plan
            .conflicts
            .iter()
            .map(|c| (c.path.as_str(), c.kind.clone()))
            .collect::<Vec<_>>(),
        vec![("b/2", ConflictKind::BothModified)]
    );
    assert_eq!(s.read("b/2").as_deref(), Some("local edit"));
    assert_eq!(s.server_read("b/2").as_deref(), Some("server edit"));
    assert_eq!(s.read("d/new").as_deref(), Some("new on the server"));
    assert_eq!(s.read("c/3").as_deref(), Some("3"));
}

/// A file moved from one folder to another, both reported, is a move.
#[tokio::test]
async fn a_move_between_dirty_folders_is_a_move() {
    let s = Site::new();
    s.write("a/f", "f");
    s.write("b/g", "g");
    s.settle().await;
    let id = s.remote.server().get(&p("a/f")).unwrap().file_id.clone();
    std::fs::rename(s.path("a/f"), s.path("b/f")).unwrap();
    let r = s.targeted(dirs(&["a", "b"])).await;
    assert!(
        r.plan
            .ops
            .iter()
            .any(|o| matches!(o.op, Op::MoveRemote { .. })),
        "{:#?}",
        r.plan.ops
    );
    assert_eq!(s.remote.server().get(&p("b/f")).unwrap().file_id, id);
    assert!(s.server_read("a/f").is_none());
}

/// A dirty folder that no longer exists is scanned from its parent, so its
/// deletion is seen.
#[tokio::test]
async fn a_deleted_dirty_folder_is_scanned_from_its_parent() {
    let s = Site::new();
    s.write("a/x/1", "1");
    s.write("b/2", "2");
    s.settle().await;
    std::fs::remove_dir_all(s.path("a/x")).unwrap();
    let r = s.targeted(dirs(&["a/x"])).await;
    assert!(r.clean(), "{r:#?}");
    assert!(s.server_read("a/x/1").is_none());
    assert_eq!(s.server_read("b/2").as_deref(), Some("2"));
}

/// Files modified less than `min_age` ago aren't uploaded yet.
#[tokio::test]
async fn files_modified_just_now_wait() {
    let s = Site::new();
    s.write("f", "f");
    let opts = SyncOptions {
        min_age: Duration::from_secs(60),
        ..s.opts()
    };
    let r = s.run(&opts).await.unwrap().unwrap();
    assert_eq!(r.unstable, vec![p("f")]);
    assert!(s.server_read("f").is_none());
    s.sync().await;
    assert_eq!(s.server_read("f").as_deref(), Some("f"));
}

/// A server item that can't be synced (here: a name that isn't NFC, at the
/// place of `a/x.txt`) holds only its own place: `a/x.txt` isn't deleted
/// locally although the server no longer lists it, and its siblings sync.
#[tokio::test]
async fn an_unusable_server_item_holds_only_its_place() {
    let s = Site::new();
    s.write("a/x.txt", "x");
    s.write("a/y.txt", "y");
    s.settle().await;

    s.remote.with(|srv| srv.remove(&p("a/x.txt"))).unwrap();
    s.remote
        .inner()
        .add_unusable(&p("a"), Some(p("a/x.txt")), "not NFC");
    s.server_write("a/y.txt", "y from the server");
    s.write("a/z.txt", "new here");
    let r = s.settle().await;

    assert_eq!(s.read("a/x.txt").as_deref(), Some("x"), "deleted locally");
    assert_eq!(s.read("a/y.txt").as_deref(), Some("y from the server"));
    assert_eq!(s.server_read("a/z.txt").as_deref(), Some("new here"));
    assert!(r.plan.ops.is_empty());
}

/// The place an unusable server item holds stays held in later runs, also
/// when nothing else in its folder changes: a local file there is never
/// uploaded over it.
#[tokio::test]
async fn an_unusable_server_item_holds_its_place_in_later_runs() {
    let s = Site::new();
    s.write("a/y.txt", "y");
    s.settle().await;

    s.remote
        .inner()
        .add_unusable(&p("a"), Some(p("a/x.txt")), "not NFC");
    // Its arrival changes the folder's ETag, as on a real server.
    s.server_write("a/w.txt", "w");
    s.write("a/x.txt", "only here");
    let first = s.settle().await;
    assert_eq!(s.read("a/w.txt").as_deref(), Some("w"));
    assert!(first.listed > 1, "a/ listed: {first:?}");
    let r = s.settle().await;
    let r2 = s.settle().await;

    assert_eq!(s.server_read("a/x.txt"), None);
    assert!(r.listed > 1 && r2.listed > 1, "a/ listed again: {r:?}");
    assert!(r.plan.ops.is_empty() && r2.plan.ops.is_empty());
}

/// A local name that can't be synced (a control character) doesn't hold
/// up the rest of its folder, and keeps the folder (as it is) from being
/// deleted here when the server deletes it.
#[cfg(unix)]
#[tokio::test]
async fn an_unsyncable_local_name_keeps_only_its_folder() {
    use engine::reconcile::ProblemKind;

    let s = Site::new();
    s.write("a/ok.txt", "ok");
    s.write("a/bad\u{1}name.txt", "only here");
    s.settle().await;
    assert_eq!(s.server_read("a/ok.txt").as_deref(), Some("ok"));

    s.remote.with(|srv| srv.remove(&p("a"))).unwrap();
    let r = s.settle().await;
    assert_eq!(s.read("a/bad\u{1}name.txt").as_deref(), Some("only here"));
    // The folder stays as it is, with a problem saying why.
    assert_eq!(s.read("a/ok.txt").as_deref(), Some("ok"));
    assert!(r.plan.ops.is_empty());
    assert!(
        r.plan
            .problems
            .iter()
            .any(|pr| pr.path == p("a") && pr.kind == ProblemKind::HoldsUnsyncable),
        "{:?}",
        r.plan.problems
    );
}

#[tokio::test]
async fn a_server_name_too_long_for_this_disk_is_not_downloaded() {
    let s = Site::new();
    // 130 emoji, 264 UTF-16 units and 524 bytes: the server takes it, no
    // local file system does.
    let long = format!("{}.txt", "😀".repeat(130));
    s.server_write(&long, "far away");
    s.server_write("short.txt", "near");
    let r = s.settle().await;
    assert_eq!(s.read("short.txt").as_deref(), Some("near"));
    assert!(
        r.plan.problems.iter().any(|pr| pr.path == p(&long)
            && pr.kind
                == engine::reconcile::ProblemKind::InvalidName(sync_path::NameProblem::TooLong)),
        "{:?}",
        r.plan.problems
    );
    // Listed, not failed: nothing to retry, no download tried.
    assert!(s.journal.errors().unwrap().is_empty());
    assert_eq!(count(&s.remote.log(), "get"), 1);
}

#[tokio::test]
async fn names_the_server_refuses_are_not_uploaded() {
    let v = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let rules = sync_path::ServerNames::new(&v(&[".htaccess"]), &[], &v(&[":"]), &v(&[".blocked"]));
    let s = Site::with_remote(MemRemote::default().with_name_rules(rules));
    s.write("ok.txt", "ok");
    s.write(".htaccess", "deny");
    s.write("a:b.txt", "colon");
    s.write("movie.BLOCKED", "half");
    let r = s.settle().await;
    assert_eq!(s.server_read("ok.txt").as_deref(), Some("ok"));
    let refused: BTreeSet<String> = r
        .plan
        .problems
        .iter()
        .filter(|pr| matches!(pr.kind, engine::reconcile::ProblemKind::InvalidName(_)))
        .map(|pr| pr.path.as_str().to_owned())
        .collect();
    assert_eq!(
        refused,
        [".htaccess", "a:b.txt", "movie.BLOCKED"]
            .map(String::from)
            .into()
    );
    assert_eq!(s.server_read(".htaccess"), None);
    assert!(s.journal.errors().unwrap().is_empty());
    // Kept here.
    assert_eq!(s.read("a:b.txt").as_deref(), Some("colon"));
}

/// A new local `readme` and a new server `README`: one name on this disk.
/// Both are kept: `readme` is uploaded (the server tells them apart), and
/// `README` stays on the server, listed as a case clash. Nothing is
/// overwritten on either side.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn names_new_on_both_sides_that_differ_in_case_are_both_kept() {
    let s = Site::new();
    s.write("readme", "mine");
    s.server_write("README", "theirs");
    let r = s.settle().await;
    assert!(r.plan.conflicts.is_empty());
    assert!(
        r.plan.problems.iter().any(|pr| pr.path == p("README")
            && matches!(pr.kind, engine::reconcile::ProblemKind::CaseClash { .. })),
        "{:?}",
        r.plan.problems
    );
    assert_eq!(s.server_read("readme").as_deref(), Some("mine"));
    assert_eq!(s.server_read("README").as_deref(), Some("theirs"));
    assert_eq!(s.read("readme").as_deref(), Some("mine"));
}
