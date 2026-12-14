//! Ignored items through `sync_once`, against a temp dir and `testkit`'s
//! in-memory server: folders holding them aren't deleted with them, and a
//! change of the ignore rules lists the server again.

use std::path::PathBuf;
use std::time::Duration;

use engine::exec::{ExecOptions, Trash};
use engine::ignore::IgnoreRules;
use engine::reconcile::{ConflictKind, Op, ProblemKind, Side};
use engine::sync::{Folder, Report, SyncOptions, sync_once};
use journal::Journal;
use nc_api::RetryPolicy;
use testkit::{MemRemote, p};
use tokio_util::sync::CancellationToken;

struct Site {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    journal: Journal,
    remote: MemRemote,
    rules: IgnoreRules,
    opts: SyncOptions,
}

impl Site {
    fn new(rules: &str) -> Self {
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
                trash: Trash::Folder(trash),
                ..ExecOptions::default()
            },
            confirmed: true,
            ..SyncOptions::default()
        };
        Self {
            _tmp: tmp,
            root,
            journal,
            remote: MemRemote::default(),
            rules: IgnoreRules::new(rules).unwrap(),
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

    /// Sync until a run plans nothing; return that run's report.
    async fn settle(&self) -> Report {
        for _ in 0..5 {
            let r = self.sync().await;
            if r.plan.ops.is_empty() {
                return r;
            }
        }
        panic!("not quiet: {:#?}", self.sync().await.plan.ops);
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(rel)).ok()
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
}

fn kept(r: &Report, path: &str, side: Side) -> bool {
    r.plan
        .problems
        .iter()
        .any(|pr| pr.path == p(path) && pr.kind == ProblemKind::HoldsIgnored { kept_on: side })
}

/// The server deletes a project folder; the local copy holds ignored build
/// output and secrets. Those stay, with their folder; the synced files go.
#[tokio::test]
async fn a_folder_deleted_on_the_server_keeps_its_ignored_local_files() {
    let s = Site::new("target/\n.env");
    s.write("keep.txt", "k");
    s.write("proj/src/main.rs", "fn main() {}");
    s.write("proj/README", "read me");
    s.settle().await;
    s.write("proj/target/debug/app", "built here");
    s.write("proj/.env", "secret");
    s.write("proj/.DS_Store", "junk");
    s.settle().await;
    s.remote.with(|srv| srv.remove(&p("proj")).unwrap());
    let r = s.settle().await;
    assert!(kept(&r, "proj", Side::Local), "{:#?}", r.plan.problems);
    assert_eq!(s.read("proj/.env").as_deref(), Some("secret"));
    assert_eq!(
        s.read("proj/target/debug/app").as_deref(),
        Some("built here")
    );
    assert_eq!(s.read("proj/README"), None);
    assert_eq!(s.read("proj/src/main.rs"), None);
    assert_eq!(s.read("keep.txt").as_deref(), Some("k"));
    assert!(s.server_read("proj").is_none());
}

/// The folder is deleted here; on the server it holds files this computer
/// ignores, in a folder whose ETag didn't change since the last run (so
/// discovery wouldn't list it). They stay on the server, with their folder.
#[tokio::test]
async fn a_folder_deleted_here_keeps_server_files_ignored_here() {
    let s = Site::new("*.mov");
    s.write("keep.txt", "k");
    s.write("trip/a.jpg", "photo");
    s.write("trip/day2/b.jpg", "photo 2");
    s.settle().await;
    s.server_write("trip/clip.mov", "video");
    s.server_write("trip/day2/clip2.mov", "video 2");
    s.settle().await;
    // Nothing changed since: the next run lists only the root.
    assert_eq!(s.sync().await.listed, 1);
    std::fs::remove_dir_all(s.root.join("trip")).unwrap();
    let r = s.sync().await;
    assert!(
        !r.plan
            .ops
            .iter()
            .any(|o| matches!(&o.op, Op::DeleteRemote { path, .. } if *path == p("trip") || *path == p("trip/day2"))),
        "{:#?}",
        r.plan.ops
    );
    assert!(kept(&r, "trip", Side::Remote), "{:#?}", r.plan.problems);
    s.settle().await;
    assert_eq!(s.server_read("trip/clip.mov").as_deref(), Some("video"));
    assert_eq!(
        s.server_read("trip/day2/clip2.mov").as_deref(),
        Some("video 2")
    );
    assert_eq!(s.server_read("trip/a.jpg"), None);
    assert_eq!(s.server_read("trip/day2/b.jpg"), None);
    assert_eq!(s.server_read("keep.txt").as_deref(), Some("k"));
}

/// A pattern is removed from the ignore rules. Server files it hid sit in
/// folders whose ETags didn't change since; they must be listed, not
/// overwritten by the local copies that are now visible too.
#[tokio::test]
async fn changed_ignore_rules_list_unchanged_folders_again() {
    let mut s = Site::new("*.pdf");
    s.write("keep.txt", "k");
    s.write("taxes/notes.txt", "notes");
    s.settle().await;
    s.server_write("taxes/2025.pdf", "the server's version");
    s.server_write("taxes/old/2019.pdf", "only on the server");
    s.write("taxes/2025.pdf", "this computer's version");
    s.settle().await;
    assert_eq!(s.sync().await.listed, 1);

    s.rules = IgnoreRules::new("").unwrap();
    let r = s.sync().await;
    let conflicts: Vec<_> = r
        .plan
        .conflicts
        .iter()
        .map(|c| (c.path.as_str().to_owned(), c.kind.clone()))
        .collect();
    assert_eq!(
        conflicts,
        [("taxes/2025.pdf".to_owned(), ConflictKind::BothCreated)]
    );
    assert_eq!(
        s.server_read("taxes/2025.pdf").as_deref(),
        Some("the server's version")
    );
    assert_eq!(
        s.read("taxes/old/2019.pdf").as_deref(),
        Some("only on the server")
    );
    // Later runs still see the conflict.
    let r = s.settle().await;
    assert_eq!(r.plan.conflicts.len(), 1, "{:#?}", r.plan.conflicts);
    assert_eq!(
        s.server_read("taxes/2025.pdf").as_deref(),
        Some("the server's version")
    );
}

/// Elsewhere, `rm -rf proj && git clone … proj`: the server folder is new
/// (another file id) at the same place. The local copy holds ignored
/// items. The new folder takes its place: no conflict, no problem, the
/// ignored items stay, the clone's files arrive.
#[tokio::test]
async fn a_folder_recreated_on_the_server_keeps_the_ignored_local_files() {
    let s = Site::new("node_modules/\n.env");
    s.write("keep.txt", "k");
    s.write("proj/README", "read me");
    s.write("proj/old.rs", "old");
    s.write("proj/src/main.rs", "fn main() {}");
    s.settle().await;
    s.write("proj/node_modules/dep/index.js", "dep");
    s.write("proj/.env", "secret");
    s.settle().await;
    s.remote.with(|srv| srv.remove(&p("proj")).unwrap());
    s.server_write("proj/README", "read me");
    s.server_write("proj/src/main.rs", "fn main() { new() }");
    s.server_write("proj/new.rs", "new");
    let r = s.settle().await;
    assert!(r.plan.conflicts.is_empty(), "{:#?}", r.plan.conflicts);
    assert!(r.plan.problems.is_empty(), "{:#?}", r.plan.problems);
    assert_eq!(s.read("proj/.env").as_deref(), Some("secret"));
    assert_eq!(
        s.read("proj/node_modules/dep/index.js").as_deref(),
        Some("dep")
    );
    assert_eq!(s.read("proj/README").as_deref(), Some("read me"));
    assert_eq!(
        s.read("proj/src/main.rs").as_deref(),
        Some("fn main() { new() }")
    );
    assert_eq!(s.read("proj/new.rs").as_deref(), Some("new"));
    assert_eq!(s.read("proj/old.rs"), None);
    assert_eq!(s.server_read("proj/old.rs"), None);
}

/// Build output (`engine::build_output`): a Rust project's `target` and a
/// Gradle `build` folder are told by the file next to them. They are
/// neither uploaded nor downloaded; folders of those names without the
/// marker sync as usual.
#[tokio::test]
async fn build_output_is_neither_uploaded_nor_downloaded() {
    let s = Site::new("");
    s.write("proj/Cargo.toml", "[package]");
    s.write("proj/src/main.rs", "fn main() {}");
    s.write("proj/target/debug/app", "built here");
    s.write("app/build.gradle.kts", "plugins {}");
    s.write("app/build/outputs/app.apk", "apk");
    s.write("app/.gradle/cache.bin", "cache");
    s.write("photos/target/goal.jpg", "a photo");
    s.write("docs/build/report.txt", "a report");
    s.server_write("srv/Cargo.toml", "[package]");
    s.server_write("srv/src/lib.rs", "pub fn f() {}");
    s.server_write("srv/target/release/lib", "built there");
    s.settle().await;

    assert_eq!(
        s.server_read("proj/Cargo.toml").as_deref(),
        Some("[package]")
    );
    assert!(s.server_read("proj/src/main.rs").is_some());
    assert!(s.server_read("proj/target").is_none());
    assert!(s.server_read("app/build.gradle.kts").is_some());
    assert!(s.server_read("app/build").is_none());
    assert!(s.server_read("app/.gradle").is_none());
    // No marker next to these: ordinary folders.
    assert_eq!(
        s.server_read("photos/target/goal.jpg").as_deref(),
        Some("a photo")
    );
    assert_eq!(
        s.server_read("docs/build/report.txt").as_deref(),
        Some("a report")
    );
    // The server's project comes down without its build output.
    assert_eq!(s.read("srv/src/lib.rs").as_deref(), Some("pub fn f() {}"));
    assert!(!s.root.join("srv/target").exists());
    // And the local build output is still there.
    assert_eq!(
        s.read("proj/target/debug/app").as_deref(),
        Some("built here")
    );

    // A build changes it: nothing to do.
    s.write("proj/target/debug/app", "built again");
    s.write("proj/target/debug/new", "new");
    assert!(s.sync().await.plan.ops.is_empty());
}

/// A folder that was synced becomes build output (a Cargo.toml appears
/// next to it). It is left as it is on both sides, never deleted.
#[tokio::test]
async fn a_synced_folder_that_becomes_build_output_is_left_alone() {
    let s = Site::new("");
    s.write("proj/target/debug/app", "v1");
    s.settle().await;
    assert_eq!(
        s.server_read("proj/target/debug/app").as_deref(),
        Some("v1")
    );

    s.write("proj/Cargo.toml", "[package]");
    let r = s.settle().await;
    assert!(r.plan.ops.is_empty());
    assert_eq!(
        s.server_read("proj/Cargo.toml").as_deref(),
        Some("[package]")
    );
    assert_eq!(
        s.server_read("proj/target/debug/app").as_deref(),
        Some("v1")
    );
    assert_eq!(s.read("proj/target/debug/app").as_deref(), Some("v1"));

    // From now on, changes in it aren't synced.
    s.write("proj/target/debug/app", "v2");
    s.settle().await;
    assert_eq!(
        s.server_read("proj/target/debug/app").as_deref(),
        Some("v1")
    );
}

/// A project is deleted here. Its build output on the server (uploaded
/// before it was told apart) doesn't keep the project folder there.
#[tokio::test]
async fn deleting_a_project_takes_its_build_output_along() {
    let s = Site::new("");
    s.write("keep.txt", "k");
    s.write("proj/Cargo.toml", "[package]");
    s.write("proj/src/main.rs", "fn main() {}");
    s.settle().await;
    s.server_write("proj/target/debug/app", "old build");
    s.settle().await;
    std::fs::remove_dir_all(s.root.join("proj")).unwrap();
    s.settle().await;
    assert!(s.server_read("proj").is_none());
    assert_eq!(s.server_read("keep.txt").as_deref(), Some("k"));
}

/// Cargo marks its target folder with a CACHEDIR.TAG: one moved away from
/// its Cargo.toml is still build output. A scan that starts inside build
/// output (a watcher event there) finds nothing, and names the folder.
#[tokio::test]
async fn a_tagged_target_folder_is_build_output_anywhere() {
    let s = Site::new("");
    s.write("out/target/debug/app", "built");
    s.write(
        "out/target/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    s.write("out/notes.txt", "n");
    s.settle().await;
    assert_eq!(s.server_read("out/notes.txt").as_deref(), Some("n"));
    assert!(s.server_read("out/target").is_none());

    let snap = engine::local::scan(
        &s.root,
        &p("out/target/debug"),
        &s.rules,
        &engine::local::ScanOptions::default(),
    )
    .unwrap();
    assert!(snap.entries.is_empty());
    assert_eq!(snap.build_output, vec![p("out/target")]);
}
