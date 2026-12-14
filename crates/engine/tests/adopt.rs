//! Adopting a folder that is already there: from the official client's
//! journal, and by matching files without one.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use engine::adopt::{self, AdoptError};
use engine::exec::{ExecOptions, Trash};
use engine::ignore::IgnoreRules;
use engine::reconcile::{ConflictKind, Kind, Op};
use engine::sync::{Folder, Report, SyncOptions, sync_once};
use journal::official::{OfficialItem, OfficialType, write_for_tests};
use journal::{Journal, Selection};
use nc_api::RetryPolicy;
use testkit::{Faulty, MemRemote, checksum, p};
use tokio_util::sync::CancellationToken;

struct Site {
    tmp: tempfile::TempDir,
    root: PathBuf,
    journal: Journal,
    remote: Faulty<MemRemote>,
    rules: IgnoreRules,
    opts: SyncOptions,
}

impl Site {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("local");
        std::fs::create_dir(&root).unwrap();
        let journal = Journal::open(&tmp.path().join("journal.db")).unwrap();
        let opts = SyncOptions {
            exec: ExecOptions {
                retry: RetryPolicy {
                    max_attempts: 2,
                    base_delay: Duration::from_millis(1),
                    max_delay: Duration::from_millis(2),
                },
                trash: Trash::Folder(tmp.path().join("trash")),
                ..ExecOptions::default()
            },
            confirmed: true,
            ..SyncOptions::default()
        };
        Self {
            root,
            journal,
            remote: Faulty::new(MemRemote::default()),
            rules: IgnoreRules::new("").unwrap(),
            opts,
            tmp,
        }
    }

    async fn sync(&self) -> Report {
        let folder = Folder {
            root: self.root.clone(),
            journal: &self.journal,
            ignore: &self.rules,
        };
        sync_once(
            &folder,
            &self.remote,
            &self.opts,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap()
    }

    /// A file on the server (with a stored checksum or not) and the same
    /// file here, with the server's modification time: what a folder synced
    /// by the official client looks like.
    fn both(&self, rel: &str, content: &str, with_checksum: bool) {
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
            let sum = with_checksum.then(|| checksum(content));
            s.put(&path, content, None, sum).unwrap();
        });
        let mtime = self.remote.server().get(&path).unwrap().mtime;
        self.write_local(rel, content, mtime);
    }

    fn write_local(&self, rel: &str, content: &str, mtime: i64) {
        let file = self.root.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
        let f = std::fs::File::options().write(true).open(&file).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(mtime.try_into().unwrap()))
            .unwrap();
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(rel)).ok()
    }

    /// The official client's journal for what is on the server now, as if
    /// it had just synced it (checksums for every file).
    fn official_journal(&self, selective: &[(String, i64)]) -> PathBuf {
        self.write_official(&self.official_items(), selective)
    }

    /// The official client's rows for what is on the server now.
    fn official_items(&self) -> Vec<OfficialItem> {
        self.remote
            .server()
            .nodes()
            .map(|n| {
                let local = self.root.join(n.path.as_str());
                let inode = inode(&local);
                OfficialItem {
                    path: n.path.as_str().to_owned(),
                    kind: match n.kind {
                        Kind::File => OfficialType::File,
                        Kind::Dir => OfficialType::Dir,
                    },
                    inode,
                    mtime: n.mtime,
                    size: n.content.len() as u64,
                    etag: n.etag.clone(),
                    file_id: Some(n.file_id.clone()),
                    permissions: n.permissions.clone(),
                    checksum: (n.kind == Kind::File).then(|| checksum(&n.content)),
                }
            })
            .collect()
    }

    fn write_official(&self, items: &[OfficialItem], selective: &[(String, i64)]) -> PathBuf {
        let db = self.root.join(".sync_0123456789ab.db");
        write_for_tests(&db, items, selective).unwrap();
        db
    }

    fn import(&self, db: &Path) -> Result<adopt::Imported, AdoptError> {
        adopt::import_official(db, &self.root, &self.journal)
    }

    fn calls(&self, name: &str) -> usize {
        self.remote.log().iter().filter(|c| **c == name).count()
    }

    fn transfer_calls(&self) -> usize {
        ["get", "put", "bulk", "chunk_start"]
            .iter()
            .map(|c| self.calls(c))
            .sum()
    }
}

#[cfg(unix)]
fn inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).map_or(0, |m| m.ino())
}

#[cfg(not(unix))]
fn inode(_: &Path) -> u64 {
    0
}

fn only_records(r: &Report) -> bool {
    r.plan.ops.iter().all(|o| matches!(o.op, Op::Record { .. }))
}

#[tokio::test]
async fn the_official_journal_is_taken_over_without_transfers_or_hashing() {
    let s = Site::new();
    s.both("a.txt", "a", true);
    s.both("docs/b.txt", "bb", true);
    s.both("docs/deep/c.txt", "ccc", false);
    s.remote.with(|srv| srv.mkdir(&p("empty")).unwrap());
    std::fs::create_dir(s.root.join("empty")).unwrap();
    // Left out in the official client: on the server, not here.
    s.remote.with(|srv| {
        srv.mkdir(&p("archive")).unwrap();
        srv.write(&p("archive/old.txt"), "old").unwrap();
    });
    let db = s.official_journal(&[("archive/".into(), 1), ("/".into(), 2)]);

    let imported = s.import(&db).unwrap();
    assert_eq!(
        (
            imported.files,
            imported.dirs,
            imported.unchanged,
            imported.selective
        ),
        (4, 4, 3, 1),
        "{imported:?}"
    );
    assert_eq!(imported.skipped, 0);
    assert_eq!(
        s.journal.selective().unwrap()[0].selection,
        Selection::Excluded
    );
    // The archive's rows came along; they are left alone like the folder.
    let r = s.sync().await;
    assert_eq!(r.hashed, 0);
    assert_eq!(s.transfer_calls(), 0, "{:?}", s.remote.log());
    assert!(only_records(&r), "{:#?}", r.plan.ops);
    assert!(r.plan.conflicts.is_empty());
    assert!(!s.root.join("archive").exists());
    // Listed once, since the official client's ignore rules aren't taken
    // over (archive is excluded); nothing transferred.
    assert_eq!(r.listed, 4, "{:?}", s.remote.log());
    // Folders the journal knows aren't listed again.
    let r = s.sync().await;
    assert_eq!(r.listed, 1, "{:?}", s.remote.log());

    // From here on it syncs like any folder.
    s.write_local("docs/b.txt", "edited", 1_800_000_000);
    s.remote
        .with(|srv| srv.write(&p("docs/deep/c.txt"), "server edit"))
        .unwrap();
    let r = s.sync().await;
    assert!(r.clean(), "{r:#?}");
    assert_eq!(
        s.remote.server().get(&p("docs/b.txt")).unwrap().content,
        "edited"
    );
    assert_eq!(s.read("docs/deep/c.txt").as_deref(), Some("server edit"));
}

/// The official client's virtual files aren't here: not imported, and
/// their folders (and those above them) lose the official ETag, so the
/// first sync lists them and downloads the files. Suffix placeholders are
/// never uploaded, and are deleted once their files are here. A file marked
/// to be made virtual again, still here, is taken over like any other, not
/// uploaded over the server's copy.
#[tokio::test]
async fn virtual_files_are_downloaded_and_their_placeholders_never_uploaded() {
    let s = Site::new();
    s.both("Docs/b.txt", "b", true);
    s.both("Docs/hydrated.txt", "hydrated", true);
    s.both("Deep/Sub/real.txt", "real", true);
    s.both("Plain/x.txt", "x", true);
    s.remote.with(|srv| {
        srv.mkdir(&p("Other")).unwrap();
        for (path, content) in [
            ("Docs/a.pdf", "pdf"),
            ("Docs/dehydrated.txt", "dehydrated"),
            ("Deep/Sub/v.pdf", "v"),
            ("Other/o.pdf", "o"),
            ("top.pdf", "top"),
        ] {
            srv.write(&p(path), content).unwrap();
        }
    });
    std::fs::create_dir(s.root.join("Other")).unwrap();
    let placeholders = [
        "Deep/Sub/v.pdf.nextcloud",
        "Docs/a.pdf.nextcloud",
        "Docs/dehydrated.txt.nextcloud",
        "Other/o.pdf.nextcloud",
    ];
    for ph in placeholders {
        std::fs::write(s.root.join(ph), " ").unwrap();
    }
    let mut items = s.official_items();
    for item in &mut items {
        match item.path.as_str() {
            // Types 4 and 5: dehydrated (one named with its suffix), and to
            // be downloaded; top.pdf has no placeholder here.
            "Docs/a.pdf" | "top.pdf" => item.kind = OfficialType::VirtualFile,
            "Deep/Sub/v.pdf" => {
                item.kind = OfficialType::VirtualFile;
                item.path.push_str(".nextcloud");
            }
            "Other/o.pdf" => item.kind = OfficialType::Other(5),
            // Type 6: one still here, one already a placeholder again.
            "Docs/hydrated.txt" | "Docs/dehydrated.txt" => item.kind = OfficialType::Dehydrating,
            _ => {}
        }
    }
    let db = s.write_official(&items, &[]);

    let imported = s.import(&db).unwrap();
    assert_eq!(
        (
            imported.files,
            imported.unchanged,
            imported.virtual_files,
            imported.skipped
        ),
        (4, 4, 5, 0),
        "{imported:?}"
    );
    assert_eq!(
        imported
            .placeholders
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>(),
        placeholders
    );
    let etag = |d: &str| s.journal.get(&p(d)).unwrap().unwrap().remote.unwrap().etag;
    for d in ["Docs", "Deep", "Deep/Sub", "Other"] {
        assert_eq!(etag(d), "", "{d} must be listed");
    }
    assert_ne!(etag("Plain"), "");
    // Nothing is downloaded yet: the placeholders stay.
    assert_eq!(
        adopt::remove_placeholders(&s.root, &s.journal, &imported.placeholders).unwrap(),
        0
    );

    let r = s.sync().await;
    assert!(r.plan.conflicts.is_empty(), "{r:#?}");
    // Every folder once, Plain included: the official client's ignore
    // rules aren't taken over.
    assert_eq!(r.listed, 6, "{:?}", s.remote.log());
    assert_eq!(s.calls("get"), 5, "{:?}", s.remote.log());
    assert_eq!(
        s.calls("put") + s.calls("bulk") + s.calls("chunk_start"),
        0,
        "{:?}",
        s.remote.log()
    );
    for (path, content) in [
        ("Docs/a.pdf", "pdf"),
        ("Docs/dehydrated.txt", "dehydrated"),
        ("Docs/hydrated.txt", "hydrated"),
        ("Deep/Sub/v.pdf", "v"),
        ("Other/o.pdf", "o"),
        ("top.pdf", "top"),
    ] {
        assert_eq!(s.read(path).as_deref(), Some(content), "{path}");
    }
    assert!(
        !s.remote
            .server()
            .nodes()
            .any(|n| n.path.as_str().ends_with(".nextcloud")),
        "a placeholder was uploaded"
    );

    assert_eq!(
        adopt::remove_placeholders(&s.root, &s.journal, &imported.placeholders).unwrap(),
        4
    );
    for ph in placeholders {
        assert!(!s.root.join(ph).exists(), "{ph}");
    }
    let r = s.sync().await;
    assert!(only_records(&r), "{:#?}", r.plan.ops);
    let r = s.sync().await;
    assert!(r.plan.ops.is_empty(), "{:#?}", r.plan.ops);
}

#[tokio::test]
async fn files_changed_since_the_official_client_synced_are_changes() {
    let s = Site::new();
    s.both("same.txt", "same", true);
    s.both("touched.txt", "touched", true);
    s.both("edited.txt", "edited", true);
    s.both("gone.txt", "gone", true);
    let db = s.official_journal(&[]);
    // While neither client ran: one file touched, one edited, one deleted.
    s.write_local("touched.txt", "touched", 1_800_000_000);
    s.write_local("edited.txt", "EDITED", 1_800_000_000);
    std::fs::remove_file(s.root.join("gone.txt")).unwrap();

    let imported = s.import(&db).unwrap();
    assert_eq!(imported.unchanged, 1);
    let r = s.sync().await;
    // The touched file is hashed and found unchanged; the edited one is
    // uploaded, the deleted one deleted on the server.
    assert_eq!(r.hashed, 2, "{r:#?}");
    assert!(r.clean(), "{r:#?}");
    let srv = s.remote.server();
    assert_eq!(srv.get(&p("edited.txt")).unwrap().content, "EDITED");
    assert!(srv.get(&p("gone.txt")).is_none());
    assert_eq!(s.calls("put") + s.calls("bulk"), 1, "{:?}", s.remote.log());
}

#[tokio::test]
async fn without_a_journal_size_and_mtime_match_files() {
    let mut s = Site::new();
    s.both("a.txt", "a", false);
    s.both("d/b.txt", "bb", false);
    // The server has a checksum for this one: it is checked by hash.
    s.both("d/sum.txt", "sum", true);
    // Same size, but changed here since: compared, a real conflict.
    s.both("d/diff.txt", "one", false);
    s.write_local("d/diff.txt", "two", 1_800_000_000);
    // Only on one side each.
    s.write_local("local-only.txt", "l", 1_700_000_000);
    s.remote
        .with(|srv| srv.write(&p("server-only.txt"), "s"))
        .unwrap();

    s.opts.adopt = true;
    let r = s.sync().await;
    assert_eq!(r.hashed, 2, "the checksummed file and the changed one");
    // Downloaded: the server-only file, and the changed one to compare.
    assert_eq!(s.calls("get"), 2, "{:?}", s.remote.log());
    let conflicts: Vec<(&str, ConflictKind)> = r
        .plan
        .conflicts
        .iter()
        .map(|c| (c.path.as_str(), c.kind.clone()))
        .collect();
    assert_eq!(conflicts, [("d/diff.txt", ConflictKind::BothCreated)]);
    assert_eq!(s.read("server-only.txt").as_deref(), Some("s"));
    assert_eq!(
        s.remote.server().get(&p("local-only.txt")).unwrap().content,
        "l"
    );
}

#[tokio::test]
async fn refusals_and_checks() {
    let s = Site::new();
    s.both("a.txt", "a", true);
    let db = s.official_journal(&[]);
    s.import(&db).unwrap();
    assert!(matches!(s.import(&db), Err(AdoptError::NotEmpty)));
    assert_eq!(
        adopt::find_official_journal(&s.root).as_deref(),
        Some(db.as_path())
    );
    let m = adopt::match_server(&s.remote, &s.journal).await.unwrap();
    assert_eq!((m.known, m.same), (1, 1));

    // A journal from somewhere else: same names, other files.
    let other = Site::new();
    other.both("a.txt", "a", true);
    other.remote.with(|srv| {
        srv.remove(&p("a.txt")).unwrap();
        srv.write(&p("a.txt"), "a").unwrap();
    });
    let theirs = db.clone();
    let j = Journal::open(&other.tmp.path().join("other.db")).unwrap();
    adopt::import_official(&theirs, &other.root, &j).unwrap();
    let m = adopt::match_server(&other.remote, &j).await.unwrap();
    assert_eq!((m.known, m.same), (1, 0));
    assert!(m.wrong());

    // A journal for another folder of the same server: no names in common.
    let elsewhere = Site::new();
    elsewhere
        .remote
        .with(|srv| srv.write(&p("Taxes.pdf"), "t"))
        .unwrap();
    let j = Journal::open(&elsewhere.tmp.path().join("elsewhere.db")).unwrap();
    adopt::import_official(&db, &elsewhere.root, &j).unwrap();
    let m = adopt::match_server(&elsewhere.remote, &j).await.unwrap();
    assert_eq!((m.known, m.server, m.base), (0, 1, 1));
    assert!(m.wrong());

    // The right one.
    let m = adopt::match_server(&s.remote, &s.journal).await.unwrap();
    assert!(!m.wrong());
}

/// Adopting many files: zero transfers, zero hashing. 3,000 files by
/// default; `BETTERSYNC_ADOPT_FILES=50000` for the Phase 6 target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::print_stderr)]
async fn many_files_are_adopted_without_transfers() {
    let n: usize = std::env::var("BETTERSYNC_ADOPT_FILES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);
    let s = Site::new();
    let began = Instant::now();
    s.remote.with(|srv| {
        for d in 0..n.div_ceil(100) {
            srv.mkdir(&p(&format!("d{d:04}"))).unwrap();
        }
        for i in 0..n {
            let content = format!("file {i}");
            srv.put(
                &p(&format!("d{:04}/f{i}.txt", i / 100)),
                &content,
                None,
                Some(checksum(&content)),
            )
            .unwrap();
        }
    });
    for node in s.remote.server().nodes() {
        match node.kind {
            Kind::Dir => std::fs::create_dir(s.root.join(node.path.as_str())).unwrap(),
            Kind::File => s.write_local(node.path.as_str(), &node.content, node.mtime),
        }
    }
    let db = s.official_journal(&[]);
    let setup = began.elapsed();

    let began = Instant::now();
    let imported = s.import(&db).unwrap();
    let import = began.elapsed();
    assert_eq!(imported.files, n);
    assert_eq!(imported.unchanged, n);
    let began = Instant::now();
    let r = s.sync().await;
    let first = began.elapsed();
    assert_eq!(r.hashed, 0);
    assert_eq!(s.transfer_calls(), 0);
    assert!(only_records(&r));
    let r = s.sync().await;
    assert!(r.plan.ops.is_empty(), "{:#?}", r.plan.ops);
    eprintln!("{n} files: setup {setup:.1?}, import {import:.1?}, first sync {first:.1?}");
}

/// Import a real official client journal (read-only) and report how much of
/// the folder is as it recorded. Nothing is synced or changed.
///
/// `BETTERSYNC_OFFICIAL_DB` (a copy of a `.sync_*.db`, with its `-wal`) and
/// `BETTERSYNC_OFFICIAL_ROOT` (the folder it belongs to).
#[test]
#[ignore = "needs a real official client journal"]
#[allow(clippy::print_stderr)]
fn import_a_real_official_journal() {
    let db = PathBuf::from(std::env::var("BETTERSYNC_OFFICIAL_DB").unwrap());
    let root = PathBuf::from(std::env::var("BETTERSYNC_OFFICIAL_ROOT").unwrap());
    let tmp = tempfile::tempdir().unwrap();
    let journal = Journal::open(&tmp.path().join("j.db")).unwrap();
    let began = Instant::now();
    let imported = adopt::import_official(&db, &root, &journal).unwrap();
    eprintln!("{imported:#?} in {:.1?}", began.elapsed());
    assert!(imported.files > 0);
    assert_eq!(
        journal.count().unwrap(),
        (imported.files + imported.dirs) as u64
    );
}

#[tokio::test]
async fn files_the_official_client_ignored_arrive_on_the_first_sync() {
    let s = Site::new();
    s.both("Trip/notes.txt", "notes", true);
    // On the server, but never in the official client's journal: its
    // ignore list (say `*.mov`) hid it, and BetterSync doesn't take that
    // list over.
    s.remote
        .with(|srv| srv.put(&p("Trip/clip.mov"), "video", None, None))
        .unwrap();
    let items: Vec<OfficialItem> = s
        .official_items()
        .into_iter()
        .filter(|i| i.path != "Trip/clip.mov")
        .collect();
    let db = s.write_official(&items, &[]);
    s.import(&db).unwrap();

    let r = s.sync().await;
    assert!(r.plan.conflicts.is_empty(), "{r:#?}");
    assert_eq!(s.read("Trip/clip.mov").as_deref(), Some("video"));
    assert_eq!(s.calls("put") + s.calls("bulk"), 0, "{:?}", s.remote.log());
    // Then unchanged folders are skipped again.
    let r = s.sync().await;
    assert_eq!(r.listed, 1, "{:?}", s.remote.log());
}

#[tokio::test]
async fn placeholders_whose_files_have_not_arrived_stay_recorded() {
    let s = Site::new();
    s.both("a.pdf", "a", true);
    let db = s.official_journal(&[]);
    s.import(&db).unwrap();
    s.sync().await;
    for name in ["a.pdf.nextcloud", "b.pdf.nextcloud"] {
        std::fs::write(s.root.join(name), "").unwrap();
    }
    s.journal
        .write(vec![journal::Op::SetMeta {
            key: adopt::PLACEHOLDERS_META.into(),
            value: Some("a.pdf.nextcloud\nb.pdf.nextcloud".into()),
        }])
        .await
        .unwrap();

    // a.pdf is synced: its placeholder goes. b.pdf isn't here yet.
    assert_eq!(
        adopt::finish_placeholders(&s.root, &s.journal)
            .await
            .unwrap(),
        1
    );
    assert!(!s.root.join("a.pdf.nextcloud").exists());
    assert!(s.root.join("b.pdf.nextcloud").exists());
    assert_eq!(
        s.journal.meta(adopt::PLACEHOLDERS_META).unwrap().as_deref(),
        Some("b.pdf.nextcloud")
    );
    // Once none is left, the record goes too.
    std::fs::remove_file(s.root.join("b.pdf.nextcloud")).unwrap();
    assert_eq!(
        adopt::finish_placeholders(&s.root, &s.journal)
            .await
            .unwrap(),
        0
    );
    assert_eq!(s.journal.meta(adopt::PLACEHOLDERS_META).unwrap(), None);
}
