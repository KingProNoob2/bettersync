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
    // Small new files in a folder the run made in one bulk request, the
    // one in the root (which may have got a.txt since the listing) with a
    // create-only PUT, the big one in chunks.
    assert_eq!(count(&log, "bulk"), 1, "{log:?}");
    assert_eq!(count(&log, "put"), 1, "{log:?}");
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

/// Bulk upload replaces what it finds, so a new file in a folder that
/// existed already goes by create-only PUT: one created on the server since
/// the listing is kept, and the next run sees both (bug: it was replaced,
/// and recorded as ours).
#[tokio::test]
async fn new_files_never_replace_one_created_on_the_server_since_the_listing() {
    let s = Site::new();
    s.server_write("d/old.txt", "old");
    s.settle().await;
    s.write("notes.txt", "mine");
    s.write("d/notes.txt", "mine");
    let dry = s
        .run(&SyncOptions {
            dry_run: true,
            ..s.opts()
        })
        .await
        .unwrap()
        .unwrap();
    s.server_write("notes.txt", "theirs");
    s.server_write("d/notes.txt", "theirs");
    let ex = Executor::new(&s.remote, &s.journal, &s.root, s.exec.clone());
    let log = s.remote.log().len();
    let out = ex
        .run(&dry.plan, &BTreeSet::new(), &CancellationToken::new())
        .await;
    for (o, st) in dry.plan.ops.iter().zip(&out.status) {
        if matches!(o.op, Op::Upload { .. }) {
            assert!(
                matches!(st, OpStatus::Failed(e) if e.class == FailClass::Changed),
                "{out:#?}"
            );
        }
    }
    assert_eq!(count(&s.remote.log()[log..], "bulk"), 0);
    assert_eq!(s.server_read("notes.txt").as_deref(), Some("theirs"));
    assert_eq!(s.server_read("d/notes.txt").as_deref(), Some("theirs"));
    let r = s.sync().await;
    let kinds: Vec<_> = r.plan.conflicts.iter().map(|c| c.kind.clone()).collect();
    assert_eq!(
        kinds,
        [ConflictKind::BothCreated, ConflictKind::BothCreated]
    );
}

/// Nextcloud refuses an `X-OC-Mtime` of a day after 1970 or less, so
/// such a file is sent (and recorded) with the earliest time it takes.
#[tokio::test]
async fn files_from_1970_or_before_are_uploaded_with_a_time_the_server_takes() {
    use std::time::UNIX_EPOCH;
    let s = Site::new();
    let times = [
        ("epoch", UNIX_EPOCH),
        ("one", UNIX_EPOCH + Duration::from_secs(1)),
        ("day", UNIX_EPOCH + Duration::from_secs(86_400)),
        ("before", UNIX_EPOCH - Duration::from_secs(3_600)),
        ("dir/epoch", UNIX_EPOCH),
        ("big", UNIX_EPOCH),
        ("fine", UNIX_EPOCH + Duration::from_secs(86_401)),
    ];
    for (name, t) in times {
        let content = if name == "big" {
            big("x")
        } else {
            name.to_owned()
        };
        s.write(name, &content);
        std::fs::File::options()
            .write(true)
            .open(s.path(name))
            .unwrap()
            .set_modified(t)
            .unwrap();
    }
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    let server = s.remote.server();
    for (name, _) in times {
        assert_eq!(server.get(&p(name)).unwrap().mtime, 86_401, "{name}");
        let item = s.journal.get(&p(name)).unwrap().unwrap();
        assert_eq!(item.remote.unwrap().mtime, 86_401, "{name}");
    }
    s.assert_in_sync();
    // Nothing to do after: the local times are as they were.
    s.settle().await;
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
    s.write("d/a", "a");
    s.write("d/b", "b");
    let base = s.remote.calls();
    // Call 1 lists the root, call 2 makes d, call 3 is the bulk upload: it
    // lands, and the process dies before it hears back.
    s.remote.inject(base + 3, Fault::CrashAfter);
    // (Killed, or stopped as if by Ctrl-C: either way the files aren't
    // recorded.)
    let _ = s.run(&s.opts()).await;
    assert_eq!(s.remote.log()[usize::try_from(base).unwrap() + 2], "bulk");
    assert_eq!(s.journal.count().unwrap(), 1);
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

/// Killed between a change on disk or on the server and its record in the
/// journal: the crash tests above let queued journal writes land, as the
/// writer thread outlives the dropped run, but a killed process loses them.
/// Lose every write after the first `k` of a run, at every `k`, and check
/// the next runs finish the job without conflicts.
#[tokio::test]
async fn killed_before_the_journal_records_a_change_the_next_runs_finish_the_job() {
    let twin = Site::new();
    scenario(&twin).await;
    twin.settle().await;
    let expect = (twin.local_tree(), twin.remote_tree());

    let mut cases = 0;
    for k in 0.. {
        let s = Site::new();
        scenario(&s).await;
        s.journal.lose_writes_after(Some(k));
        let _ = s.run(&s.opts()).await;
        let lost = s.journal.lose_writes_after(None);
        let r = s.settle().await;
        let conflicts: Vec<_> = r
            .plan
            .conflicts
            .iter()
            .map(|c| (c.path.clone(), c.kind.clone()))
            .collect();
        assert!(conflicts.is_empty(), "writes lost after {k}: {conflicts:?}");
        assert_eq!(
            (s.local_tree(), s.remote_tree()),
            expect,
            "writes lost after {k}"
        );
        assert!(s.journal.pending_downloads().unwrap().is_empty());
        cases += 1;
        if !lost {
            break;
        }
    }
    assert!(cases > 10, "only {cases} cases");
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

/// A synced folder replaced by a symbolic link is held by a targeted run
/// too, as by a full one: the link's target is never synced as the
/// folder's contents, and the folder's files aren't deleted on the server.
#[cfg(unix)]
#[tokio::test]
async fn a_targeted_run_does_not_follow_a_synced_folder_replaced_by_a_link() {
    let s = Site::new();
    s.write("Work/report.docx", "report");
    s.write("Work/sub/budget.xlsx", "budget");
    s.settle().await;
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("private.txt"), "private").unwrap();
    std::fs::create_dir(elsewhere.path().join("sub")).unwrap();
    std::fs::remove_dir_all(s.path("Work")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), s.path("Work")).unwrap();
    // Another device edits a file inside, so the run scans Work (and,
    // reported by the watcher, Work/sub).
    s.server_write("Work/report.docx", "edited elsewhere");
    for scope in [dirs(&["Work"]), dirs(&["Work/sub"]), dirs(&[])] {
        let r = s.targeted(scope).await;
        assert!(
            r.local_problems.iter().any(
                |p| matches!(p, engine::local::Problem::Symlink { path } if path.as_str() == "Work")
            ),
            "{:?}",
            r.local_problems
        );
    }
    assert_eq!(
        s.server_read("Work/sub/budget.xlsx").as_deref(),
        Some("budget")
    );
    assert_eq!(
        s.server_read("Work/report.docx").as_deref(),
        Some("edited elsewhere")
    );
    assert_eq!(s.server_read("Work/private.txt"), None);
    assert!(s.remote.server().get(&p("Work/sub")).is_some());
    // Nothing was written into the link's target.
    let mut there: Vec<_> = std::fs::read_dir(elsewhere.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    there.sort();
    assert_eq!(there, ["private.txt", "sub"]);
    assert_eq!(
        std::fs::read_to_string(elsewhere.path().join("private.txt")).unwrap(),
        "private"
    );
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
    // `#`, not the `:` real servers refuse: Windows refuses `:` too, so
    // such a file can't be here to begin with.
    let rules = sync_path::ServerNames::new(&v(&[".htaccess"]), &[], &v(&["#"]), &v(&[".blocked"]));
    let s = Site::with_remote(MemRemote::default().with_name_rules(rules));
    s.write("ok.txt", "ok");
    s.write(".htaccess", "deny");
    s.write("a#b.txt", "hash");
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
        [".htaccess", "a#b.txt", "movie.BLOCKED"]
            .map(String::from)
            .into()
    );
    assert_eq!(s.server_read(".htaccess"), None);
    assert!(s.journal.errors().unwrap().is_empty());
    // Kept here.
    assert_eq!(s.read("a#b.txt").as_deref(), Some("hash"));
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

/// Going past a safety check accepts what was shown, not more: if more
/// would be deleted by the time the run goes ahead, it stops again.
#[tokio::test]
async fn an_accepted_safety_check_covers_only_what_was_shown() {
    use engine::reconcile::Guard;

    let s = Site::new();
    for i in 0..20 {
        s.write(&format!("f{i}"), "x");
    }
    s.settle().await;
    let guarded = SyncOptions {
        confirmed: false,
        ..s.opts()
    };

    // 12 of 20 deleted on the server: stopped, and shown.
    s.remote
        .with(|srv| (0..12).try_for_each(|i| srv.remove(&p(&format!("f{i}")))))
        .unwrap();
    let r = s.run(&guarded).await.unwrap().unwrap();
    let shown = r.plan.guard.clone().expect("stopped by the guard");
    assert!(
        matches!(shown, Guard::MassDelete { count: 12, .. }),
        "{shown:?}"
    );

    // Meanwhile 4 more go. Accepting the 12 doesn't let 16 through.
    s.remote
        .with(|srv| (12..16).try_for_each(|i| srv.remove(&p(&format!("f{i}")))))
        .unwrap();
    let accepted = SyncOptions {
        approved: Some(shown),
        ..guarded.clone()
    };
    let r = s.run(&accepted).await.unwrap().unwrap();
    assert!(r.stopped_by_guard());
    assert_eq!(s.read("f0").as_deref(), Some("x"), "nothing deleted");

    // Accepting what is shown now goes ahead.
    let accepted = SyncOptions {
        approved: r.plan.guard.clone(),
        ..guarded
    };
    let r = s.run(&accepted).await.unwrap().unwrap();
    assert!(!r.stopped_by_guard());
    assert_eq!(s.read("f0"), None);
    assert_eq!(s.read("f16").as_deref(), Some("x"));
}

/// BetterSync's temporary download files in the folder.
fn temps(root: &Path) -> Vec<String> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(".~bsync-"))
        .collect()
}

/// A download that replaces a file keeps that file's permissions.
#[cfg(unix)]
#[tokio::test]
async fn downloads_keep_the_permissions_of_the_file_they_replace() {
    use std::os::unix::fs::PermissionsExt;
    let s = Site::new();
    s.write("private.txt", "1");
    s.write("run.sh", "1");
    s.settle().await;
    let set = |rel: &str, mode| {
        std::fs::set_permissions(s.path(rel), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set("private.txt", 0o600);
    set("run.sh", 0o755);
    s.server_write("private.txt", "edited elsewhere");
    s.server_write("run.sh", "edited elsewhere");
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    assert_eq!(s.read("private.txt").as_deref(), Some("edited elsewhere"));
    let mode = |rel: &str| std::fs::metadata(s.path(rel)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("private.txt"), 0o600);
    assert_eq!(mode("run.sh"), 0o755);
}

/// A download stopped half way (the run was cancelled) leaves no partial
/// file behind; one left by a crash is removed by a later run once old.
#[tokio::test]
async fn partial_downloads_dont_stay_behind() {
    let s = Site::new();
    s.server_write("f", "from the server");
    let base = s.remote.calls();
    // Call 1 lists the root, call 2 is the download: stopped there.
    s.remote.inject(base + 2, Fault::Crash);
    let _ = s.run(&s.opts()).await;
    assert_eq!(s.remote.log()[usize::try_from(base).unwrap() + 1], "get");
    assert!(temps(&s.root).is_empty(), "{:?}", temps(&s.root));

    // Left by a crash: one from long ago and one being written now (by
    // something else).
    let old = s.path(".~bsync-00000000000000aa.part");
    let new = s.path(".~bsync-00000000000000bb.part");
    std::fs::write(&old, "partial").unwrap();
    std::fs::write(&new, "partial").unwrap();
    let hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(hours_ago)
        .unwrap();
    // A dry run changes nothing.
    s.run(&SyncOptions {
        dry_run: true,
        ..s.opts()
    })
    .await
    .unwrap()
    .unwrap();
    assert!(old.exists());
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    assert!(!old.exists());
    assert!(new.exists());
    assert_eq!(s.read("f").as_deref(), Some("from the server"));
}

#[tokio::test]
async fn a_dry_run_leaves_interrupted_downloads_alone() {
    let s = Site::new();
    s.server_write("f", "f");
    s.settle().await;
    let item = s.journal.get(&p("f")).unwrap().unwrap();
    std::fs::write(s.path(".~bsync-1.part"), "f2").unwrap();
    s.journal
        .write_blocking(vec![journal::Op::PutPendingDownload(
            journal::PendingDownload {
                item,
                temp: p(".~bsync-1.part"),
            },
        )])
        .unwrap();
    let r = s
        .run(&SyncOptions {
            dry_run: true,
            ..s.opts()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.recovered, 0);
    assert_eq!(s.journal.pending_downloads().unwrap().len(), 1);
    assert!(s.path(".~bsync-1.part").exists());
    assert_eq!(s.sync().await.recovered, 1);
    assert!(s.journal.pending_downloads().unwrap().is_empty());
}

/// Behind a proxy with a body size limit, chunks that grew too large
/// (also those of a session resumed from an earlier run) shrink until the
/// server takes them.
#[tokio::test]
async fn chunks_shrink_when_the_server_refuses_them_as_too_large() {
    let mut s = Site::new();
    s.exec.max_chunk_size = 64;
    s.write("a.bin", &big("a"));
    s.settle().await;
    // The next upload uses 64-byte chunks; it stops half way.
    s.write("b.bin", &big("b"));
    let base = s.remote.calls();
    // list, chunk_start, chunk_put, chunk_put: stopped there.
    s.remote.inject(base + 4, Fault::Crash);
    let _ = s.run(&s.opts()).await;
    let uploads = s.journal.uploads().unwrap();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].chunk_size, 64);

    // Now a proxy refuses bodies over 40 bytes.
    s.remote.inner().set_body_limit(Some(40));
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    assert_eq!(s.server_read("b.bin"), Some(big("b")));
    assert!(s.journal.uploads().unwrap().is_empty());
    assert_eq!(s.exec.chunk_rate.limit(), Some(32));
    // The next upload starts small enough.
    s.write("c.bin", &big("c"));
    let before = s.remote.log().len();
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    assert_eq!(count(&s.remote.log()[before..], "chunk_start"), 1);
    assert_eq!(count(&s.remote.log()[before..], "chunk_abort"), 0);
    s.assert_in_sync();
}

#[tokio::test]
async fn chunks_the_server_refuses_even_at_their_smallest_are_an_item_error() {
    let s = Site::new();
    s.remote.inner().set_body_limit(Some(10));
    s.write("big", &big("x"));
    let r = s.sync().await;
    assert_eq!(failed_with(&r, FailClass::Item), ["big".to_owned()].into());
    assert!(s.journal.uploads().unwrap().is_empty());
}

#[tokio::test]
async fn bulk_batches_the_server_refuses_as_too_large_are_split() {
    let s = Site::new();
    s.remote.inner().set_body_limit(Some(50));
    for i in 0..10 {
        s.write(&format!("d/f{i}"), "0123456789");
    }
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    let log = s.remote.log();
    // 100 bytes refused, then two batches of 50.
    assert_eq!(count(&log, "bulk"), 3, "{log:?}");
    assert_eq!(count(&log, "put"), 0, "{log:?}");
    s.assert_in_sync();
    // Later batches are made small enough from the start.
    for i in 0..10 {
        s.write(&format!("e/g{i}"), "0123456789");
    }
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    assert_eq!(count(&s.remote.log()[log.len()..], "bulk"), 2);
    s.assert_in_sync();
}

#[tokio::test]
async fn a_file_too_large_for_one_request_goes_in_chunks() {
    let s = Site::with_remote(MemRemote::default().without_bulk());
    s.remote.inner().set_body_limit(Some(40));
    // Below the chunked upload threshold (100).
    s.write("f", &"x".repeat(90));
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    let log = s.remote.log();
    assert_eq!(count(&log, "put"), 1, "{log:?}");
    assert_eq!(count(&log, "chunk_finish"), 1, "{log:?}");
    s.assert_in_sync();
}

/// An answer to a bulk upload that can't be read doesn't stop the run;
/// the files are sent singly, and those that arrived are compared.
#[tokio::test]
async fn an_unreadable_bulk_answer_does_not_stop_the_run() {
    let s = Site::new();
    s.write("d/a", "a");
    s.write("d/b", "b");
    let base = s.remote.calls();
    // Call 1 lists the root, call 2 makes d, call 3 is the bulk upload.
    s.remote.inject(base + 3, Fault::BadAnswer);
    let r = s.sync().await;
    assert_eq!(s.remote.log()[usize::try_from(base).unwrap() + 2], "bulk");
    let out = r.outcome.unwrap();
    assert!(out.stopped.is_none(), "{out:#?}");
    assert!(
        out.failures().all(|(_, e)| e.class == FailClass::Changed),
        "{out:#?}"
    );
    let r = s.settle().await;
    assert!(r.plan.conflicts.is_empty());
    s.assert_in_sync();
}

/// A move or a new folder whose answer was lost: the retry finds it done.
#[tokio::test]
async fn a_move_or_mkcol_whose_answer_was_lost_is_done() {
    let s = Site::new();
    s.write("a", "a");
    s.settle().await;
    std::fs::rename(s.path("a"), s.path("b")).unwrap();
    let base = s.remote.calls();
    // Call 1 lists the root, call 2 is the move.
    s.remote.inject(base + 2, Fault::LoseAnswer);
    let r = s.sync().await;
    assert_eq!(s.remote.log()[usize::try_from(base).unwrap() + 1], "rename");
    assert!(r.clean(), "{r:#?}");
    assert!(s.journal.get(&p("b")).unwrap().is_some());
    assert!(s.journal.get(&p("a")).unwrap().is_none());

    std::fs::create_dir(s.path("d")).unwrap();
    let base = s.remote.calls();
    s.remote.inject(base + 2, Fault::LoseAnswer);
    let r = s.sync().await;
    assert_eq!(s.remote.log()[usize::try_from(base).unwrap() + 1], "mkdir");
    assert!(r.clean(), "{r:#?}");
    s.assert_in_sync();
}

/// A file changed in place while it's uploaded in chunks (same size, same
/// time) isn't stored with the checksum of what it was before.
#[tokio::test]
async fn a_chunked_upload_checks_the_bytes_it_sent() {
    let s = Site::new();
    s.write("big", &big("one"));
    let path = s.path("big");
    let base = s.remote.calls();
    // Hashed first, then (call 2) the session starts: change it there.
    s.remote.before(base + 2, move || {
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, big("two")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    });
    let r = s.sync().await;
    assert_eq!(
        s.remote.log()[usize::try_from(base).unwrap() + 1],
        "chunk_start"
    );
    assert_eq!(
        failed_with(&r, FailClass::Changed),
        ["big".to_owned()].into()
    );
    assert_eq!(s.server_read("big"), None);
    assert!(s.journal.uploads().unwrap().is_empty());
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    let server = s.remote.server();
    let node = server.get(&p("big")).unwrap();
    assert_eq!(node.content, big("two"));
    assert_eq!(node.checksum, Some(testkit::checksum(&big("two"))));
}

/// A folder removed after the scan, before a download into it: changed,
/// not an error.
#[tokio::test]
async fn a_download_into_a_folder_gone_since_the_scan_is_changed() {
    use engine::remote::Remote;
    let s = Site::new();
    s.server_write("gone/x", "x");
    let remote = s.remote.inner().stat(&p("gone/x")).await.unwrap();
    let plan = engine::reconcile::Plan {
        ops: vec![engine::reconcile::PlannedOp {
            op: Op::Download {
                path: p("gone/x"),
                remote,
                replace: None,
            },
            deps: vec![],
        }],
        ..Default::default()
    };
    let exec = Executor::new(&s.remote, &s.journal, &s.root, s.exec.clone());
    let out = exec
        .run(&plan, &BTreeSet::new(), &CancellationToken::new())
        .await;
    match &out.status[0] {
        OpStatus::Failed(e) => assert_eq!(e.class, FailClass::Changed, "{e}"),
        other => panic!("{other:?}"),
    }
}

/// A same-size conflict whose server file has no checksum is compared by
/// downloading it once; later runs use the staged copy of that version.
#[tokio::test]
async fn a_same_size_conflict_is_compared_with_its_staged_copy() {
    let s = Site::new();
    s.write("f", "mine");
    s.server_write("f", "them");
    let opts = SyncOptions {
        conflict_stage: Some(s._tmp.path().join("stage")),
        ..s.opts()
    };
    let r = s.run(&opts).await.unwrap().unwrap();
    assert_eq!(r.plan.conflicts.len(), 1);
    assert_eq!(r.compared, 1);
    let before = s.remote.log().len();
    let r = s.run(&opts).await.unwrap().unwrap();
    assert_eq!(r.plan.conflicts.len(), 1);
    assert_eq!(r.compared, 0);
    assert_eq!(count(&s.remote.log()[before..], "get"), 0);
    // A new server version is compared again.
    s.server_write("f", "thee");
    let r = s.run(&opts).await.unwrap().unwrap();
    assert_eq!(r.plan.conflicts.len(), 1);
    assert_eq!(r.compared, 1);
    // And one equal to the local file isn't a conflict.
    s.server_write("f", "mine");
    let r = s.run(&opts).await.unwrap().unwrap();
    assert!(r.plan.conflicts.is_empty(), "{:#?}", r.plan.conflicts);
}
