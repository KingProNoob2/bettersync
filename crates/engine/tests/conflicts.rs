//! Conflicts in "ask" mode (docs/PLAN.md §7): every cell of the conflict
//! table, with each resolution, against a temp dir and `testkit`'s
//! in-memory server. Each test makes the conflict, checks it is recorded
//! and paused, resolves it, syncs, and checks both sides.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use engine::conflicts::{self, Resolution, ResolveError};
use engine::exec::{ExecOptions, Trash};
use engine::ignore::IgnoreRules;
use engine::reconcile::Kind;
use engine::sync::{Folder, Report, SyncOptions, sync_once};
use journal::Journal;
use nc_api::RetryPolicy;
use testkit::{MemRemote, p};
use tokio_util::sync::CancellationToken;

use Resolution::{KeepBoth, KeepLocal, KeepServer};

struct Site {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    trash: PathBuf,
    journal: Journal,
    remote: MemRemote,
    rules: IgnoreRules,
    opts: SyncOptions,
}

type Tree = BTreeMap<String, Option<String>>;

impl Site {
    /// A folder in sync with the server, holding `entries` (`dir/` for a
    /// folder, `file=content`, or `file` whose content is its name).
    async fn synced(entries: &[&str]) -> Self {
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
            conflict_stage: Some(tmp.path().join("stage")),
            ..SyncOptions::default()
        };
        let s = Self {
            _tmp: tmp,
            root,
            trash,
            journal,
            remote: MemRemote::default(),
            rules: IgnoreRules::new("").unwrap(),
            opts,
        };
        for e in entries {
            if let Some(dir) = e.strip_suffix('/') {
                s.server_mkdir(dir);
            } else {
                let (path, content) = e.split_once('=').unwrap_or((e, e));
                s.server_write(path, content);
            }
        }
        s.settle().await;
        assert_eq!(s.local(), s.server());
        s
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

    /// Sync until a run plans nothing; the last report.
    async fn settle(&self) -> Report {
        for _ in 0..6 {
            let r = self.sync().await;
            if r.plan.ops.is_empty() {
                return r;
            }
        }
        panic!("not quiet: {:#?}", self.sync().await.plan);
    }

    async fn resolve(
        &self,
        path: &str,
        choice: Resolution,
    ) -> Result<conflicts::Resolved, ResolveError> {
        let folder = Folder {
            root: self.root.clone(),
            journal: &self.journal,
            ignore: &self.rules,
        };
        conflicts::resolve(&folder, &self.remote, &self.opts, &p(path), choice).await
    }

    /// Resolve, settle, and check that nothing is left in conflict and both
    /// sides agree.
    async fn resolve_and_settle(&self, path: &str, choice: Resolution) -> conflicts::Resolved {
        let done = self.resolve(path, choice).await.unwrap();
        let r = self.settle().await;
        assert!(r.plan.conflicts.is_empty(), "{:#?}", r.plan.conflicts);
        assert!(r.plan.held.is_empty(), "{:#?}", r.plan.held);
        assert!(self.journal.conflicts().unwrap().is_empty());
        assert_eq!(self.local(), self.server());
        done
    }

    /// The conflict kinds recorded in the journal.
    fn recorded(&self) -> Vec<(String, String)> {
        self.journal
            .conflicts()
            .unwrap()
            .into_iter()
            .map(|c| (c.path.as_str().to_owned(), c.kind))
            .collect()
    }

    fn write(&self, rel: &str, content: &str) {
        let file = self.root.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
        // A modification time unlike the synced one, even on coarse clocks.
        let f = std::fs::File::options().write(true).open(&file).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000))
            .unwrap();
    }

    fn remove(&self, rel: &str) {
        let path = self.root.join(rel);
        if path.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }

    fn rename(&self, from: &str, to: &str) {
        std::fs::rename(self.root.join(from), self.root.join(to)).unwrap();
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

    fn server_mkdir(&self, rel: &str) {
        self.remote.with(|s| s.mkdir(&p(rel))).unwrap();
    }

    fn server_remove(&self, rel: &str) {
        self.remote.with(|s| s.remove(&p(rel))).unwrap();
    }

    fn server_rename(&self, from: &str, to: &str) {
        self.remote.with(|s| s.rename(&p(from), &p(to))).unwrap();
    }

    fn local(&self) -> Tree {
        fn walk(dir: &Path, rel: &str, out: &mut Tree) {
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
        let mut out = Tree::new();
        walk(&self.root, "", &mut out);
        out
    }

    fn server(&self) -> Tree {
        self.remote
            .server()
            .nodes()
            .map(|n| {
                let c = (n.kind == Kind::File).then(|| n.content.clone());
                (n.path.as_str().to_owned(), c)
            })
            .collect()
    }

    fn trashed(&self) -> usize {
        std::fs::read_dir(&self.trash).map_or(0, Iterator::count)
    }

    /// Make the conflict, check it's recorded with `kind` and nothing moved.
    async fn expect_conflict(&self, path: &str, kind: &str) {
        let before = (self.local(), self.server());
        let r = self.sync().await;
        assert!(
            r.plan.conflicts.iter().any(|c| c.path.as_str() == path),
            "{:#?}",
            r.plan
        );
        assert!(
            self.recorded()
                .contains(&(path.to_owned(), kind.to_owned())),
            "{:?}",
            self.recorded()
        );
        // Paused: the conflicted item itself is left as it is on both sides.
        let entry = |t: &Tree| t.get(path).cloned();
        assert_eq!(entry(&self.local()), entry(&before.0));
        assert_eq!(entry(&self.server()), entry(&before.1));
    }
}

/// The trees as `path=content` / `dir/` lines, for compact assertions.
fn lines(t: &Tree) -> Vec<String> {
    t.iter()
        .map(|(k, v)| match v {
            Some(c) => format!("{k}={c}"),
            None => format!("{k}/"),
        })
        .collect()
}

fn copy_of(t: &Tree, prefix: &str) -> Option<String> {
    t.keys()
        .find(|k| k.starts_with(prefix) && k.contains("(conflict "))
        .cloned()
}

// ---- Both edited, different content --------------------------------------

async fn both_edited() -> Site {
    let s = Site::synced(&["d/", "d/f.txt=base", "other=o"]).await;
    s.write("d/f.txt", "mine!");
    s.server_write("d/f.txt", "theirs");
    // The rest of the folder keeps syncing.
    s.server_write("d/new", "n");
    s.expect_conflict("d/f.txt", "both-modified").await;
    assert_eq!(s.local().get("d/new"), Some(&Some("n".into())));
    s
}

#[tokio::test]
async fn both_edited_keep_mine() {
    let s = both_edited().await;
    s.resolve_and_settle("d/f.txt", KeepLocal).await;
    assert_eq!(s.server()["d/f.txt"].as_deref(), Some("mine!"));
}

#[tokio::test]
async fn both_edited_keep_the_servers() {
    let s = both_edited().await;
    let done = s.resolve_and_settle("d/f.txt", KeepServer).await;
    assert!(done.trashed);
    assert_eq!(s.local()["d/f.txt"].as_deref(), Some("theirs"));
    assert_eq!(s.trashed(), 1);
}

#[tokio::test]
async fn both_edited_keep_both() {
    let s = both_edited().await;
    let done = s.resolve_and_settle("d/f.txt", KeepBoth).await;
    let copy = done.copy.unwrap();
    assert!(copy.as_str().starts_with("d/f (conflict "), "{copy}");
    assert!(copy.as_str().ends_with(").txt"), "{copy}");
    let t = s.server();
    assert_eq!(t["d/f.txt"].as_deref(), Some("theirs"));
    assert_eq!(t[copy.as_str()].as_deref(), Some("mine!"));
}

// ---- Both created at the same path ----------------------------------------

async fn both_created() -> Site {
    let s = Site::synced(&["keep"]).await;
    s.write("n.txt", "mine!");
    s.server_write("n.txt", "theirs");
    s.expect_conflict("n.txt", "both-created").await;
    s
}

#[tokio::test]
async fn both_created_keep_mine() {
    let s = both_created().await;
    s.resolve_and_settle("n.txt", KeepLocal).await;
    assert_eq!(s.server()["n.txt"].as_deref(), Some("mine!"));
}

#[tokio::test]
async fn both_created_keep_the_servers() {
    let s = both_created().await;
    s.resolve_and_settle("n.txt", KeepServer).await;
    assert_eq!(s.local()["n.txt"].as_deref(), Some("theirs"));
}

#[tokio::test]
async fn both_created_keep_both() {
    let s = both_created().await;
    s.resolve_and_settle("n.txt", KeepBoth).await;
    let t = s.local();
    assert_eq!(t["n.txt"].as_deref(), Some("theirs"));
    let copy = copy_of(&t, "n (conflict ").unwrap();
    assert_eq!(t[&copy].as_deref(), Some("mine!"));
}

// ---- Edited here, deleted on the server -----------------------------------

async fn edited_here_deleted_there() -> Site {
    let s = Site::synced(&["f.txt=base", "keep"]).await;
    s.write("f.txt", "mine!");
    s.server_remove("f.txt");
    s.expect_conflict("f.txt", "deleted-on-server").await;
    s
}

#[tokio::test]
async fn edited_here_deleted_there_upload_mine_again() {
    let s = edited_here_deleted_there().await;
    s.resolve_and_settle("f.txt", KeepLocal).await;
    assert_eq!(s.server()["f.txt"].as_deref(), Some("mine!"));
}

#[tokio::test]
async fn edited_here_deleted_there_delete_mine() {
    let s = edited_here_deleted_there().await;
    s.resolve_and_settle("f.txt", KeepServer).await;
    assert!(!s.local().contains_key("f.txt"));
    assert_eq!(s.trashed(), 1);
}

#[tokio::test]
async fn edited_here_deleted_there_keep_both() {
    let s = edited_here_deleted_there().await;
    s.resolve_and_settle("f.txt", KeepBoth).await;
    let t = s.server();
    assert!(!t.contains_key("f.txt"));
    assert_eq!(
        t[&copy_of(&t, "f (conflict ").unwrap()].as_deref(),
        Some("mine!")
    );
}

// ---- Deleted here, edited on the server (Q1) ------------------------------

async fn deleted_here_edited_there() -> Site {
    let s = Site::synced(&["f.txt=base", "keep"]).await;
    s.remove("f.txt");
    s.server_write("f.txt", "theirs");
    s.expect_conflict("f.txt", "deleted-here").await;
    s
}

#[tokio::test]
async fn deleted_here_edited_there_restore() {
    let s = deleted_here_edited_there().await;
    s.resolve_and_settle("f.txt", KeepServer).await;
    assert_eq!(s.local()["f.txt"].as_deref(), Some("theirs"));
}

#[tokio::test]
async fn deleted_here_edited_there_delete_on_the_server() {
    let s = deleted_here_edited_there().await;
    s.resolve_and_settle("f.txt", KeepLocal).await;
    assert!(!s.server().contains_key("f.txt"));
    // In the server's trash bin, not gone.
    assert_eq!(s.remote.server().trash.len(), 1);
}

#[tokio::test]
async fn deleted_here_edited_there_keep_both_is_refused() {
    let s = deleted_here_edited_there().await;
    let err = s.resolve("f.txt", KeepBoth).await.unwrap_err();
    assert!(matches!(err, ResolveError::NotPossible { .. }), "{err}");
}

// ---- File and folder ------------------------------------------------------

async fn file_here_folder_there() -> Site {
    let s = Site::synced(&["keep"]).await;
    s.write("x", "my file");
    s.server_write("x/inside", "i");
    s.expect_conflict("x", "both-created").await;
    s
}

#[tokio::test]
async fn file_here_folder_there_keep_the_servers() {
    let s = file_here_folder_there().await;
    s.resolve_and_settle("x", KeepServer).await;
    assert_eq!(s.local()["x/inside"].as_deref(), Some("i"));
}

#[tokio::test]
async fn file_here_folder_there_keep_both() {
    let s = file_here_folder_there().await;
    s.resolve_and_settle("x", KeepBoth).await;
    let t = s.server();
    assert_eq!(t["x/inside"].as_deref(), Some("i"));
    assert_eq!(
        t[&copy_of(&t, "x (conflict ").unwrap()].as_deref(),
        Some("my file")
    );
}

#[tokio::test]
async fn file_here_folder_there_keep_mine_is_refused() {
    let s = file_here_folder_there().await;
    let err = s.resolve("x", KeepLocal).await.unwrap_err();
    assert!(matches!(err, ResolveError::NotPossible { .. }), "{err}");
}

async fn became_a_folder_here_edited_there() -> Site {
    let s = Site::synced(&["x=base", "keep"]).await;
    s.remove("x");
    s.write("x/mine", "m");
    s.server_write("x", "theirs");
    s.expect_conflict("x", "type-changed").await;
    s
}

#[tokio::test]
async fn became_a_folder_here_keep_mine() {
    let s = became_a_folder_here_edited_there().await;
    s.resolve_and_settle("x", KeepLocal).await;
    assert_eq!(s.server()["x/mine"].as_deref(), Some("m"));
    assert_eq!(
        s.remote.server().trash.len(),
        1,
        "their file is in the trash bin"
    );
}

#[tokio::test]
async fn became_a_folder_here_keep_the_servers() {
    let s = became_a_folder_here_edited_there().await;
    s.resolve_and_settle("x", KeepServer).await;
    assert_eq!(s.local()["x"].as_deref(), Some("theirs"));
}

#[tokio::test]
async fn became_a_folder_here_keep_both() {
    let s = became_a_folder_here_edited_there().await;
    s.resolve_and_settle("x", KeepBoth).await;
    let t = s.server();
    assert_eq!(t["x"].as_deref(), Some("theirs"));
    let copy = copy_of(&t, "x (conflict ").unwrap();
    assert_eq!(t[&format!("{copy}/mine")].as_deref(), Some("m"));
}

async fn edited_here_became_a_folder_there() -> Site {
    let s = Site::synced(&["x=base", "keep"]).await;
    s.write("x", "mine!");
    s.server_remove("x");
    s.server_write("x/theirs", "t");
    s.expect_conflict("x", "type-changed").await;
    s
}

#[tokio::test]
async fn became_a_folder_there_keep_the_servers() {
    let s = edited_here_became_a_folder_there().await;
    s.resolve_and_settle("x", KeepServer).await;
    assert_eq!(s.local()["x/theirs"].as_deref(), Some("t"));
}

#[tokio::test]
async fn became_a_folder_there_keep_both() {
    let s = edited_here_became_a_folder_there().await;
    s.resolve_and_settle("x", KeepBoth).await;
    let t = s.local();
    assert_eq!(t["x/theirs"].as_deref(), Some("t"));
    assert_eq!(
        t[&copy_of(&t, "x (conflict ").unwrap()].as_deref(),
        Some("mine!")
    );
}

#[tokio::test]
async fn became_a_folder_there_keep_mine_is_refused() {
    let s = edited_here_became_a_folder_there().await;
    assert!(matches!(
        s.resolve("x", KeepLocal).await,
        Err(ResolveError::NotPossible { .. })
    ));
}

// ---- Renamed differently on both sides (Q2) -------------------------------

async fn renamed_differently() -> Site {
    let s = Site::synced(&["a.txt=content", "keep"]).await;
    s.rename("a.txt", "mine.txt");
    s.server_rename("a.txt", "theirs.txt");
    s.expect_conflict("a.txt", "both-moved").await;
    s
}

#[tokio::test]
async fn renamed_differently_keep_my_name() {
    let s = renamed_differently().await;
    s.resolve_and_settle("a.txt", KeepLocal).await;
    assert_eq!(lines(&s.server()), ["keep=keep", "mine.txt=content"]);
}

#[tokio::test]
async fn renamed_differently_keep_the_servers_name() {
    let s = renamed_differently().await;
    // Either side's path finds the conflict too.
    s.resolve_and_settle("mine.txt", KeepServer).await;
    assert_eq!(lines(&s.local()), ["keep=keep", "theirs.txt=content"]);
}

#[tokio::test]
async fn renamed_differently_keep_both_is_refused() {
    let s = renamed_differently().await;
    assert!(matches!(
        s.resolve("a.txt", KeepBoth).await,
        Err(ResolveError::NotPossible { .. })
    ));
}

// ---- Edited inside a folder deleted on the other side ---------------------

async fn edited_in_a_folder_deleted_there() -> Site {
    let s = Site::synced(&["d/", "d/edited=base", "d/untouched", "keep"]).await;
    s.write("d/edited", "mine!");
    s.server_remove("d");
    s.expect_conflict("d/edited", "deleted-on-server").await;
    // The untouched file went; the folder stays for the edited one.
    s.settle().await;
    assert_eq!(lines(&s.local()), ["d/", "d/edited=mine!", "keep=keep"]);
    s
}

#[tokio::test]
async fn edited_in_a_folder_deleted_there_upload_mine_again() {
    let s = edited_in_a_folder_deleted_there().await;
    s.resolve_and_settle("d/edited", KeepLocal).await;
    assert_eq!(lines(&s.server()), ["d/", "d/edited=mine!", "keep=keep"]);
}

#[tokio::test]
async fn edited_in_a_folder_deleted_there_delete_mine() {
    let s = edited_in_a_folder_deleted_there().await;
    s.resolve_and_settle("d/edited", KeepServer).await;
    assert_eq!(lines(&s.local()), ["keep=keep"]);
}

async fn folder_deleted_here_edit_inside_there() -> Site {
    let s = Site::synced(&["d/", "d/e/", "d/e/edited=base", "d/untouched", "keep"]).await;
    s.remove("d");
    s.server_write("d/e/edited", "theirs");
    s.expect_conflict("d/e/edited", "deleted-here").await;
    s.settle().await;
    assert_eq!(
        lines(&s.server()),
        ["d/", "d/e/", "d/e/edited=theirs", "keep=keep"]
    );
    s
}

#[tokio::test]
async fn folder_deleted_here_restore_the_edited_file() {
    let s = folder_deleted_here_edit_inside_there().await;
    s.resolve_and_settle("d/e/edited", KeepServer).await;
    assert_eq!(
        lines(&s.local()),
        ["d/", "d/e/", "d/e/edited=theirs", "keep=keep"]
    );
}

#[tokio::test]
async fn folder_deleted_here_delete_the_edited_file_too() {
    let s = folder_deleted_here_edit_inside_there().await;
    s.resolve_and_settle("d/e/edited", KeepLocal).await;
    assert_eq!(lines(&s.server()), ["keep=keep"]);
}

#[tokio::test]
async fn a_restored_folder_comes_back_with_its_contents() {
    let s = Site::synced(&["d/", "d/a", "d/b", "keep"]).await;
    s.remove("d");
    s.server_rename("d", "moved");
    s.expect_conflict("d", "deleted-here").await;
    s.resolve_and_settle("d", KeepServer).await;
    assert_eq!(
        lines(&s.local()),
        ["keep=keep", "moved/", "moved/a=d/a", "moved/b=d/b"]
    );
}

// ---- Two items want one name ----------------------------------------------

#[tokio::test]
async fn a_name_clash_keeps_both() {
    let s = Site::synced(&["a=mine", "keep"]).await;
    s.rename("a", "b");
    s.server_write("b", "theirs");
    s.expect_conflict("b", "name-clash").await;
    let done = s.resolve_and_settle("b", KeepBoth).await;
    assert!(done.copy.is_some());
    let t = s.server();
    assert_eq!(t["b"].as_deref(), Some("theirs"));
    assert_eq!(
        t[&copy_of(&t, "b (conflict ").unwrap()].as_deref(),
        Some("mine")
    );
}

// ---- The store and the staging ---------------------------------------------

#[tokio::test]
async fn the_servers_version_is_staged_and_cleaned_up() {
    let s = both_edited().await;
    let c = &s.journal.conflicts().unwrap()[0];
    let staged = c.staged.clone().expect("staged");
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), "theirs");
    let local = c.local.as_ref().unwrap();
    assert_eq!((local.size, local.kind), (5, Kind::File));
    let found = c.found_at;

    // Another server edit: the staged copy follows; when it was found doesn't.
    s.server_write("d/f.txt", "theirs, again");
    s.sync().await;
    let c = &s.journal.conflicts().unwrap()[0];
    assert_eq!(c.found_at, found);
    assert_eq!(
        std::fs::read_to_string(c.staged.as_ref().unwrap()).unwrap(),
        "theirs, again"
    );

    s.resolve_and_settle("d/f.txt", KeepLocal).await;
    assert!(!c.staged.as_ref().unwrap().exists());
}

/// What a run killed while staging leaves (a copy it hadn't recorded, a
/// partial download) is deleted by a later run, once that conflict is gone
/// or staged again.
#[tokio::test]
async fn staging_left_by_a_killed_run_is_cleaned_up() {
    let s = both_edited().await;
    let stage = s.opts.conflict_stage.clone().unwrap();
    let c = &s.journal.conflicts().unwrap()[0];
    let staged = c.staged.clone().expect("staged");
    let own = staged.parent().unwrap().to_owned();
    // Killed before recording a new copy, and part way through another.
    std::fs::write(own.join(".~bsync-staging.part"), "half").unwrap();
    let gone = stage.join("0123456789abcdef");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::write(gone.join("old.txt"), "an unrecorded copy").unwrap();
    std::fs::write(stage.join("not-ours"), "kept").unwrap();

    s.write("d/f.txt", "mine, again");
    s.server_write("d/f.txt", "theirs, again");
    s.sync().await;
    assert!(!gone.exists());
    assert!(stage.join("not-ours").exists());
    let c = &s.journal.conflicts().unwrap()[0];
    let now = c.staged.clone().expect("staged again");
    assert_eq!(std::fs::read_to_string(&now).unwrap(), "theirs, again");
    let left: Vec<_> = std::fs::read_dir(now.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, [now.file_name().unwrap()]);

    s.resolve_and_settle("d/f.txt", KeepLocal).await;
    assert!(!own.exists());
}

#[tokio::test]
async fn a_conflict_fixed_by_hand_is_forgotten() {
    let s = both_edited().await;
    // The user copies the server's version over theirs.
    s.write("d/f.txt", "theirs");
    let r = s.settle().await;
    assert!(r.plan.conflicts.is_empty());
    assert!(s.journal.conflicts().unwrap().is_empty());
}

#[tokio::test]
async fn resolving_needs_a_conflict() {
    let s = both_edited().await;
    assert!(matches!(
        s.resolve("other", KeepLocal).await,
        Err(ResolveError::NoConflict(_))
    ));
}

#[tokio::test]
async fn resolving_acts_on_the_latest_edit() {
    let s = both_edited().await;
    // Edited again after the conflict was found: keeping the server's
    // version puts this newest edit in the trash, not an older one.
    s.write("d/f.txt", "mine, edited again");
    s.resolve_and_settle("d/f.txt", KeepServer).await;
    let trashed: Vec<String> = std::fs::read_dir(&s.trash)
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert_eq!(trashed, ["mine, edited again"]);
}
