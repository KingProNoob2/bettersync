//! Selective sync against a temp dir and `testkit`'s in-memory server:
//! leaving folders out, letting them back in, holding back new large
//! folders, and browsing the server's folders.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use engine::exec::{ExecOptions, Trash};
use engine::ignore::IgnoreRules;
use engine::reconcile::{Kind, Op};
use engine::selective::{self, FolderState, LocalCopy, SelectiveError};
use engine::sync::{Folder, Report, SyncOptions, sync_once};
use journal::{Journal, Selection};
use nc_api::RetryPolicy;
use sync_path::SyncPath;
use testkit::{MemRemote, p};
use tokio_util::sync::CancellationToken;

struct Site {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    trash: PathBuf,
    journal: Journal,
    remote: MemRemote,
    rules: IgnoreRules,
    opts: SyncOptions,
}

impl Site {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("local");
        let trash = tmp.path().join("trash");
        std::fs::create_dir(&root).unwrap();
        let journal = Journal::open(&tmp.path().join("journal.db")).unwrap();
        let opts = SyncOptions {
            exec: ExecOptions {
                retry: RetryPolicy {
                    max_attempts: 2,
                    base_delay: Duration::from_millis(1),
                    max_delay: Duration::from_millis(2),
                },
                trash: Trash::Folder(trash.clone()),
                ..ExecOptions::default()
            },
            confirmed: true,
            ..SyncOptions::default()
        };
        Self {
            _tmp: tmp,
            root,
            trash,
            journal,
            remote: MemRemote::default(),
            rules: IgnoreRules::new("").unwrap(),
            opts,
        }
    }

    async fn sync(&self) -> Report {
        let folder = Folder {
            root: self.root.clone(),
            journal: &self.journal,
            ignore: &self.rules,
        };
        let r = sync_once(
            &folder,
            &self.remote,
            &self.opts,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert!(
            r.outcome.as_ref().is_some_and(|o| o.all_done()),
            "{:#?}",
            r.outcome
        );
        r
    }

    /// Sync until nothing is left to do.
    async fn settle(&self) {
        for _ in 0..4 {
            if self.sync().await.plan.ops.is_empty() {
                return;
            }
        }
        panic!("not quiet: {:#?}", self.sync().await.plan.ops);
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

    fn local_tree(&self) -> BTreeMap<String, Option<String>> {
        fn walk(dir: &Path, rel: &str, out: &mut BTreeMap<String, Option<String>>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let name = e.file_name().into_string().unwrap();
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
                let c = (n.kind == Kind::File).then(|| n.content.clone());
                (n.path.as_str().to_owned(), c)
            })
            .collect()
    }

    fn selection(&self) -> Vec<(String, Selection)> {
        self.journal
            .selective()
            .unwrap()
            .into_iter()
            .map(|e| (e.path.as_str().to_owned(), e.selection))
            .collect()
    }

    fn check(&self, rel: &str) -> selective::ExcludeCheck {
        selective::check_exclude(&self.root, &self.journal, &self.rules, &p(rel)).unwrap()
    }

    async fn exclude(&self, rel: &str, local: LocalCopy) {
        selective::exclude(&self.root, &self.journal, &p(rel), local)
            .await
            .unwrap();
    }

    fn trash(&self) -> LocalCopy {
        LocalCopy::Trash(Trash::Folder(self.trash.clone()))
    }
}

fn transfers(r: &Report) -> usize {
    r.plan
        .ops
        .iter()
        .filter(|o| matches!(o.op, Op::Upload { .. } | Op::Download { .. }))
        .count()
}

#[tokio::test]
async fn excluding_a_synced_folder_moves_its_copy_to_the_trash() {
    let s = Site::new();
    s.server_write("keep.txt", "k");
    s.server_write("d/big/a.txt", "a");
    s.server_write("d/big/sub/b.txt", "bb");
    s.settle().await;
    assert_eq!(s.read("d/big/sub/b.txt").as_deref(), Some("bb"));

    let check = s.check("d/big");
    assert!(check.local_exists);
    assert_eq!((check.files, check.bytes), (2, 3));
    assert!(check.unsynced.is_empty(), "{check:?}");

    s.exclude("d/big", s.trash()).await;
    assert!(!s.path("d/big").exists());
    assert_eq!(std::fs::read_dir(&s.trash).unwrap().count(), 1);
    assert!(s.journal.get(&p("d/big")).unwrap().is_none());
    assert!(s.journal.descendants(&p("d/big")).unwrap().is_empty());
    assert_eq!(s.selection(), [("d/big".into(), Selection::Excluded)]);

    // Nothing is deleted on the server, and later changes on either side of
    // the excluded folder stay where they are.
    let r = s.sync().await;
    assert!(
        r.plan.ops.iter().all(|o| matches!(o.op, Op::Record { .. })),
        "{:#?}",
        r.plan.ops
    );
    assert_eq!(s.server_read("d/big/a.txt").as_deref(), Some("a"));
    s.server_write("d/big/a.txt", "server edit");
    s.server_write("d/big/new.txt", "n");
    s.write("d/big/local.txt", "l");
    s.settle().await;
    assert_eq!(s.read("d/big/a.txt"), None);
    assert_eq!(s.read("d/big/new.txt"), None);
    assert_eq!(s.server_read("d/big/local.txt"), None);
    // The rest still syncs.
    s.server_write("d/other.txt", "o");
    s.settle().await;
    assert_eq!(s.read("d/other.txt").as_deref(), Some("o"));
}

#[tokio::test]
async fn unsynced_local_changes_are_reported_and_can_be_kept() {
    let s = Site::new();
    s.server_write("big/a.txt", "a");
    s.server_write("big/b.txt", "b");
    s.settle().await;
    s.write("big/a.txt", "local edit");
    s.write("big/new.txt", "new");

    let check = s.check("big");
    let unsynced: Vec<&str> = check.unsynced.iter().map(SyncPath::as_str).collect();
    assert_eq!(unsynced, ["big/a.txt", "big/new.txt"]);

    s.exclude("big", LocalCopy::Keep).await;
    s.settle().await;
    // Kept as it is, and not uploaded.
    assert_eq!(s.read("big/a.txt").as_deref(), Some("local edit"));
    assert_eq!(s.read("big/new.txt").as_deref(), Some("new"));
    assert_eq!(s.server_read("big/a.txt").as_deref(), Some("a"));
    assert_eq!(s.server_read("big/new.txt"), None);
}

#[tokio::test]
async fn an_included_folder_is_downloaded_on_the_next_run() {
    let s = Site::new();
    s.server_write("d/e/big/a.txt", "a");
    s.server_write("d/e/big/sub/b.txt", "bb");
    s.server_write("d/x.txt", "x");
    s.settle().await;
    s.exclude("d/e/big", s.trash()).await;
    s.settle().await;
    assert!(!s.path("d/e/big").exists());

    // Nothing changed on the server, so "d" and "d/e" have the ETags the
    // journal knows; they must be listed again all the same.
    selective::include(&s.journal, &p("d/e/big")).await.unwrap();
    let r = s.sync().await;
    assert_eq!(transfers(&r), 2, "{:#?}", r.plan.ops);
    assert_eq!(s.local_tree(), s.remote_tree());
    s.settle().await;
    // The approval was only needed until the folder was synced.
    assert!(s.selection().is_empty(), "{:?}", s.selection());
    // And the folders above it are known again: only the root is listed.
    let r = s.sync().await;
    assert!(r.plan.ops.is_empty());
    assert_eq!(r.listed, 1);
}

#[tokio::test]
async fn a_kept_copy_included_again_is_matched_not_conflicted() {
    let s = Site::new();
    s.server_write("big/a.txt", "a");
    s.server_write("big/b.txt", "b");
    s.settle().await;
    s.exclude("big", LocalCopy::Keep).await;
    s.settle().await;
    s.write("big/c.txt", "only local");

    selective::include(&s.journal, &p("big")).await.unwrap();
    s.settle().await;
    let r = s.sync().await;
    assert!(r.plan.conflicts.is_empty(), "{:#?}", r.plan.conflicts);
    assert_eq!(s.local_tree(), s.remote_tree());
    assert_eq!(s.server_read("big/c.txt").as_deref(), Some("only local"));
}

#[tokio::test]
async fn new_large_server_folders_wait_for_the_user() {
    let mut s = Site::new();
    s.opts.new_folder_limit = Some(100);
    let large = "x".repeat(150);
    // Synced once already: the limit doesn't apply to a first sync.
    s.server_write("small/a.txt", "a");
    s.settle().await;
    s.server_write("large/deep/b.bin", &large);
    // Also present locally: not a download, so not held.
    s.server_write("mine/c.bin", &large);
    s.write("mine/c.bin", &large);

    let r = s.sync().await;
    assert_eq!(r.new_large_folders, [(p("large"), 150)]);
    s.settle().await;
    assert_eq!(s.read("small/a.txt").as_deref(), Some("a"));
    assert!(!s.path("large").exists());
    assert_eq!(s.read("mine/c.bin").as_deref(), Some(large.as_str()));
    let undecided = s.journal.selective().unwrap();
    assert_eq!(undecided.len(), 1);
    assert_eq!(undecided[0].selection, Selection::Undecided);
    assert_eq!(undecided[0].size, Some(150));
    // Found once, then just left out.
    assert!(s.sync().await.new_large_folders.is_empty());

    // A new large folder inside a synced one counts too; a large folder
    // moved on the server is no new folder.
    s.server_write("big-old/f.bin", &large);
    s.opts.new_folder_limit = None;
    s.settle().await;
    s.opts.new_folder_limit = Some(100);
    s.server_write("small/huge/h.bin", &large);
    s.remote
        .with(|srv| srv.rename(&p("big-old"), &p("big-moved")))
        .unwrap();
    let r = s.sync().await;
    assert_eq!(r.new_large_folders, [(p("small/huge"), 150)]);
    s.settle().await;
    assert_eq!(s.read("big-moved/f.bin").as_deref(), Some(large.as_str()));
    assert!(!s.path("small/huge").exists());

    // The user lets one in.
    selective::include(&s.journal, &p("large")).await.unwrap();
    s.settle().await;
    assert_eq!(s.read("large/deep/b.bin").as_deref(), Some(large.as_str()));
    // And leaves the other out for good.
    s.exclude("small/huge", s.trash()).await;
    assert_eq!(s.selection(), [("small/huge".into(), Selection::Excluded)]);
    s.settle().await;
    assert!(!s.path("small/huge").exists());
}

#[tokio::test]
async fn a_first_sync_downloads_large_folders_the_user_chose() {
    let mut s = Site::new();
    s.opts.new_folder_limit = Some(100);
    let large = "x".repeat(150);
    s.server_write("large/b.bin", &large);
    // A folder never synced: the user just chose it.
    let r = s.sync().await;
    assert!(r.new_large_folders.is_empty());
    s.settle().await;
    assert_eq!(s.read("large/b.bin").as_deref(), Some(large.as_str()));

    // Added by the app, but its first sync didn't get through: still the
    // first sync until one does.
    s.journal
        .write(vec![journal::Op::SetMeta {
            key: engine::sync::FIRST_SYNC_META.into(),
            value: Some("added".into()),
        }])
        .await
        .unwrap();
    s.server_write("more/c.bin", &large);
    let r = s.sync().await;
    assert!(r.new_large_folders.is_empty());
    assert_eq!(s.read("more/c.bin").as_deref(), Some(large.as_str()));
    assert_eq!(s.journal.meta(engine::sync::FIRST_SYNC_META).unwrap(), None);

    // From then on, new large folders wait.
    s.server_write("later/d.bin", &large);
    let r = s.sync().await;
    assert_eq!(r.new_large_folders, [(p("later"), 150)]);
}

#[tokio::test]
async fn browsing_shows_sizes_and_states() {
    let s = Site::new();
    s.server_write("a/x/1.txt", "11");
    s.server_write("a/y/2.txt", "222");
    s.server_write("b/3.txt", "3");
    s.server_write("top.txt", "t");
    s.settle().await;
    s.exclude("a/x", s.trash()).await;

    let root = selective::subfolders(&s.remote, &s.journal, &SyncPath::root())
        .await
        .unwrap();
    let got: Vec<(&str, u64, FolderState)> = root
        .iter()
        .map(|f| (f.path.as_str(), f.size, f.state))
        .collect();
    assert_eq!(
        got,
        [("a", 5, FolderState::Partly), ("b", 1, FolderState::Synced)]
    );
    let a = selective::subfolders(&s.remote, &s.journal, &p("a"))
        .await
        .unwrap();
    let got: Vec<(&str, FolderState)> = a.iter().map(|f| (f.path.as_str(), f.state)).collect();
    assert_eq!(
        got,
        [("a/x", FolderState::Excluded), ("a/y", FolderState::Synced)]
    );
}

#[tokio::test]
async fn refusals() {
    let s = Site::new();
    s.server_write("a/b/c.txt", "c");
    s.settle().await;
    let err = |r: Result<(), SelectiveError>| r.unwrap_err().to_string();

    assert!(matches!(
        selective::exclude(&s.root, &s.journal, &SyncPath::root(), LocalCopy::Keep).await,
        Err(SelectiveError::Root)
    ));
    assert_eq!(
        err(selective::include(&s.journal, &p("a")).await),
        "/a is synced already"
    );
    s.exclude("a", LocalCopy::Keep).await;
    assert_eq!(
        err(selective::exclude(&s.root, &s.journal, &p("a/b"), LocalCopy::Keep).await),
        "/a is not synced already"
    );
    assert_eq!(
        err(selective::include(&s.journal, &p("a/b")).await),
        "/a/b is inside /a, which is not synced; include /a first"
    );
    // A path with no local copy: nothing to check.
    assert_eq!(s.check("nowhere"), selective::ExcludeCheck::default());
}

/// An excluded folder stays excluded when its parent is renamed, on the
/// server or here, instead of being downloaded at its new place.
#[tokio::test]
async fn an_excluded_folder_follows_its_parent_when_renamed() {
    for on_server in [true, false] {
        let s = Site::new();
        s.server_write("Projects/a.txt", "a");
        s.server_write("Projects/Video/v.txt", "big");
        s.settle().await;
        s.exclude("Projects/Video", s.trash()).await;
        s.settle().await;

        if on_server {
            s.remote
                .with(|srv| srv.rename(&p("Projects"), &p("Work")))
                .unwrap();
        } else {
            std::fs::rename(s.path("Projects"), s.path("Work")).unwrap();
        }
        s.settle().await;

        assert_eq!(
            s.read("Work/a.txt").as_deref(),
            Some("a"),
            "on_server {on_server}"
        );
        assert!(
            !s.path("Work/Video").exists(),
            "downloaded (on_server {on_server})"
        );
        assert_eq!(s.server_read("Work/Video/v.txt").as_deref(), Some("big"));
        assert_eq!(s.selection(), [("Work/Video".into(), Selection::Excluded)]);
    }
}

/// Ignored files are never on the server: removing the local copy would
/// take the only one, so the check lists them. Deletable ones (`]`, like
/// `.DS_Store`) don't count.
#[tokio::test]
async fn the_exclude_check_counts_ignored_files_as_unsynced() {
    let mut s = Site::new();
    s.rules = IgnoreRules::new("*.sqlite\n.env\nbuild/").unwrap();
    s.write("proj/a.txt", "a");
    s.settle().await;
    s.write("proj/data.sqlite", "only here");
    s.write("proj/sub/.env", "secret");
    s.write("proj/build/out", "built");
    s.write("proj/.DS_Store", "junk");
    let check = s.check("proj");
    let unsynced: Vec<&str> = check.unsynced.iter().map(SyncPath::as_str).collect();
    assert_eq!(
        unsynced,
        ["proj/build", "proj/data.sqlite", "proj/sub/.env"],
        "{check:#?}"
    );
}
