//! Continuous sync: `FolderRunner` with the real file system watcher, a temp
//! dir and `testkit`'s in-memory server, with timings shortened to fractions
//! of a second.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine::exec::{ExecOptions, Trash};
use engine::ignore::IgnoreRules;
use engine::reconcile::Guard;
use engine::runner::{ADOPT_META, FolderRunner, PowerCheck, RunEnd, RunnerEvent, RunnerOptions};
use engine::sync::{Folder, Report, SyncOptions};
use engine::watch::{LocalWatcher, Trigger};
use journal::Journal;
use nc_api::RetryPolicy;
use testkit::{Fault, Faulty, MemRemote, p};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Site {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    journal: Journal,
    remote: Faulty<MemRemote>,
    rules: IgnoreRules,
    opts: RunnerOptions,
}

/// What the runner reported.
#[derive(Default)]
struct Log {
    started: Vec<bool>,
    finished: Vec<Report>,
    failed: Vec<String>,
    /// Held back for power (why), or resumed (None).
    held: Vec<Option<String>>,
    /// Safety guards that stopped runs (also in `failed`).
    guards: Vec<Guard>,
}

impl Log {
    /// Runs that failed as a whole or stopped, not counting safety guards.
    fn errors(&self) -> usize {
        self.failed.len() - self.guards.len()
    }
}

impl Site {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // The watcher reports canonical paths (`/private/var/…` on macOS).
        let root = dunce::canonicalize(tmp.path()).unwrap().join("local");
        std::fs::create_dir(&root).unwrap();
        let journal = Journal::open(&tmp.path().join("journal.db")).unwrap();
        let exec = ExecOptions {
            retry: RetryPolicy {
                max_attempts: 3,
                base_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(2),
            },
            trash: Trash::Folder(tmp.path().join("trash")),
            ..ExecOptions::default()
        };
        let opts = RunnerOptions {
            sync: SyncOptions {
                exec,
                confirmed: true,
                ..SyncOptions::default()
            },
            debounce: Duration::from_millis(150),
            max_delay: Duration::from_millis(1000),
            min_age: Duration::from_millis(300),
            poll_every: Duration::from_millis(200),
            full_every: Duration::from_secs(3600),
            scan_without_watcher: None,
            system_every: Duration::from_secs(3600),
            retry: Duration::from_millis(200),
            max_retry: Duration::from_secs(1),
            power: PowerCheck::never(),
        };
        Self {
            _tmp: tmp,
            root,
            journal,
            remote: Faulty::new(MemRemote::default()),
            rules: IgnoreRules::new("").unwrap(),
            opts,
        }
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

    /// Run the runner (with a watcher on the folder) while `body` runs.
    /// `body` gets a sender for extra triggers and the log.
    async fn with_runner<F, Fut>(&self, body: F) -> Log
    where
        F: FnOnce(mpsc::UnboundedSender<Trigger>, Arc<Mutex<Log>>) -> Fut,
        Fut: Future<Output = ()>,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let _watcher = LocalWatcher::start(&self.root, self.rules.clone(), tx.clone()).unwrap();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let log = Arc::new(Mutex::new(Log::default()));
        let collector = {
            let log = log.clone();
            tokio::spawn(async move {
                while let Some(e) = ev_rx.recv().await {
                    let mut l = log.lock().unwrap();
                    match e {
                        RunnerEvent::Started { full, .. } => l.started.push(full),
                        RunnerEvent::Finished(r) => l.finished.push(*r),
                        RunnerEvent::Failed { error, .. } => l.failed.push(error),
                        RunnerEvent::Guard(g) => {
                            l.failed.push(format!("guard: {g:?}"));
                            l.guards.push(g);
                        }
                        RunnerEvent::Held { why } => l.held.push(Some(why)),
                        RunnerEvent::Resumed => l.held.push(None),
                        RunnerEvent::Exec(_) => {}
                    }
                }
            })
        };
        let folder = Folder {
            root: self.root.clone(),
            journal: &self.journal,
            ignore: &self.rules,
        };
        let runner = FolderRunner::new(folder, &self.remote, self.opts.clone());
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let body_log = log.clone();
        tokio::join!(runner.run(rx, Some(ev_tx), &cancel), async move {
            body(tx, body_log).await;
            stop.cancel();
        });
        collector.await.unwrap();
        Arc::try_unwrap(log)
            .ok()
            .expect("log still shared")
            .into_inner()
            .unwrap()
    }
}

/// Wait until `f` holds, up to 10 s.
async fn until(what: &str, f: impl Fn() -> bool) {
    let began = Instant::now();
    while !f() {
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait until no run has started for `quiet`.
async fn settled(log: &Arc<Mutex<Log>>, quiet: Duration) {
    let mut seen = usize::MAX;
    let mut since = Instant::now();
    let began = Instant::now();
    loop {
        let (n, running) = {
            let l = log.lock().unwrap();
            (
                l.started.len(),
                l.started.len() > l.finished.len() + l.failed.len(),
            )
        };
        if n != seen || running {
            seen = n;
            since = Instant::now();
        } else if since.elapsed() >= quiet {
            return;
        }
        assert!(
            began.elapsed() < Duration::from_secs(15),
            "runs never stopped"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starts_with_a_full_sync_then_follows_both_sides() {
    let site = Site::new();
    let s = &site;
    s.write("here/a.txt", "a");
    s.server_write("there/b.txt", "b");
    let log = s
        .with_runner(move |_tx, log| async move {
            until("the first sync", || {
                s.server_read("here/a.txt").is_some() && s.read("there/b.txt").is_some()
            })
            .await;
            // A local edit, a new folder, a rename and a delete.
            s.write("here/a.txt", "edited");
            s.write("new/c.txt", "c");
            std::fs::rename(s.root.join("there/b.txt"), s.root.join("there/b2.txt")).unwrap();
            until("local changes on the server", || {
                s.server_read("here/a.txt").as_deref() == Some("edited")
                    && s.server_read("new/c.txt").is_some()
                    && s.server_read("there/b2.txt").is_some()
                    && s.server_read("there/b.txt").is_none()
            })
            .await;
            // Server changes, found by polling.
            s.server_write("there/d.txt", "d");
            s.server_write("here/a.txt", "server edit");
            until("server changes here", || {
                s.read("there/d.txt").is_some()
                    && s.read("here/a.txt").as_deref() == Some("server edit")
            })
            .await;
            settled(&log, Duration::from_millis(600)).await;
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
    assert_eq!(log.started.first(), Some(&true), "the first run is full");
    assert!(
        log.started[1..].iter().all(|full| !full),
        "later runs are targeted"
    );
    assert_eq!(s.local_tree(), s.remote_tree());
}

/// A path waiting for its error backoff doesn't hold up the rest: other
/// changes still sync at once, runs that don't look at the path keep its
/// error, and "retry now" retries it at once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_item_does_not_hold_up_other_changes() {
    use std::os::unix::fs::PermissionsExt;
    let site = Site::new();
    let s = &site;
    let locked = s.root.join("stuck/locked.txt");
    s.write("ok.txt", "ok");
    s.write("stuck/locked.txt", "secret");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unlock = || std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));
    let log = s
        .with_runner(|tx, log| async move {
            until("the first sync", || s.server_read("ok.txt").is_some()).await;
            until("the failure recorded", || {
                !s.journal.errors().unwrap().is_empty()
            })
            .await;
            settled(&log, Duration::from_millis(400)).await;
            // locked.txt now waits for its backoff (a minute or more).
            s.write("elsewhere/later.txt", "later");
            s.server_write("there/from-server.txt", "s");
            until("other changes, both ways", || {
                s.server_read("elsewhere/later.txt").is_some()
                    && s.read("there/from-server.txt").is_some()
            })
            .await;
            settled(&log, Duration::from_millis(400)).await;
            let errors = s.journal.errors().unwrap();
            assert_eq!(errors.len(), 1, "targeted runs elsewhere keep the error");
            assert_eq!(errors[0].path.as_str(), "stuck/locked.txt");
            unlock().unwrap();
            tx.send(Trigger::RetryNow).unwrap();
            until("the failed file, retried", || {
                s.server_read("stuck/locked.txt").as_deref() == Some("secret")
            })
            .await;
        })
        .await;
    let _ = unlock();
    assert!(log.failed.is_empty(), "{:?}", log.failed);
    assert!(
        s.journal.errors().unwrap().is_empty(),
        "cleared once it went through"
    );
}

/// Idle, nothing runs: no scans, no listings beyond the poll's ETag check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_means_no_runs() {
    let site = Site::new();
    let s = &site;
    s.write("a/1", "1");
    s.server_write("b/2", "2");
    let log = s
        .with_runner(move |_tx, log| async move {
            settled(&log, Duration::from_millis(800)).await;
            let before = log.lock().unwrap().started.len();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(
                log.lock().unwrap().started.len(),
                before,
                "a run started while idle"
            );
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
}

/// Many changes at once are one run (or very few), not one per file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_changes_is_debounced() {
    let site = Site::new();
    let s = &site;
    let log = s
        .with_runner(move |_tx, log| async move {
            settled(&log, Duration::from_millis(400)).await;
            let before = log.lock().unwrap().started.len();
            for i in 0..200 {
                s.write(&format!("burst/{}/f{i}", i % 10), "x");
            }
            until("the burst on the server", || {
                (0..200).all(|i| s.server_read(&format!("burst/{}/f{i}", i % 10)).is_some())
            })
            .await;
            settled(&log, Duration::from_millis(600)).await;
            let runs = log.lock().unwrap().started.len() - before;
            assert!(runs <= 4, "{runs} runs for one burst");
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
}

/// A file that keeps changing is uploaded once it has settled, with its
/// final content.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_being_written_is_uploaded_when_it_settles() {
    let site = Site::new();
    let s = &site;
    let log = s
        .with_runner(move |_tx, log| async move {
            settled(&log, Duration::from_millis(400)).await;
            for i in 0..12 {
                s.write("growing.log", &"line\n".repeat(i + 1));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            until("the final version on the server", || {
                s.server_read("growing.log").as_deref() == Some("line\n".repeat(12).as_str())
            })
            .await;
            settled(&log, Duration::from_millis(600)).await;
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
    assert!(
        log.finished.iter().any(|r| !r.unstable.is_empty()),
        "the file was never held back while it changed"
    );
}

/// Without polling (notify_push connected), a server change waits for a
/// trigger, and one trigger is enough.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_triggers_replace_polling() {
    let site = Site::new();
    let s = &site;
    let log = s
        .with_runner(move |tx, log| async move {
            tx.send(Trigger::PushConnected).unwrap();
            settled(&log, Duration::from_millis(400)).await;
            s.server_write("pushed.txt", "p");
            tokio::time::sleep(Duration::from_millis(800)).await;
            assert!(
                s.read("pushed.txt").is_none(),
                "polled although push is connected"
            );
            tx.send(Trigger::Remote).unwrap();
            until("the pushed change here", || s.read("pushed.txt").is_some()).await;
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
}

/// Random edits on both sides while the runner runs, for
/// `BETTERSYNC_SOAK_SECS` seconds (default 20); then everything must
/// converge with no errors. Each side edits its own part of the tree, so
/// there are no real conflicts to leave behind.
///
/// ```text
/// BETTERSYNC_SOAK_SECS=600 cargo test -p engine --test runner -- --ignored soak
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "takes BETTERSYNC_SOAK_SECS seconds"]
async fn soak_with_random_edits_on_both_sides() {
    let secs: u64 = std::env::var("BETTERSYNC_SOAK_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let site = Site::new();
    let s = &site;
    let log = s
        .with_runner(move |_tx, log| async move {
            let end = Instant::now() + Duration::from_secs(secs);
            let mut edits = 0u32;
            while Instant::now() < end {
                let n = fastrand::u32(0..20);
                match fastrand::u8(0..8) {
                    0..=2 => s.write(&format!("l/d{}/f{n}", n % 4), &format!("local {edits}")),
                    3 => {
                        let from = s.root.join(format!("l/d{}/f{n}", n % 4));
                        let to = s.root.join(format!("l/d{}/f{n}", (n + 1) % 4));
                        if from.exists() && !to.exists() {
                            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                            let _ = std::fs::rename(from, to);
                        }
                    }
                    4 => {
                        let _ = std::fs::remove_file(s.root.join(format!("l/d{}/f{n}", n % 4)));
                    }
                    5 | 6 => {
                        s.server_write(&format!("s/d{}/f{n}", n % 4), &format!("server {edits}"))
                    }
                    _ => {
                        let path = p(&format!("s/d{}/f{n}", n % 4));
                        s.remote.with(|srv| {
                            if srv.get(&path).is_some() {
                                srv.remove(&path).unwrap();
                            }
                        });
                    }
                }
                edits += 1;
                tokio::time::sleep(Duration::from_millis(fastrand::u64(5..150))).await;
            }
            settled(&log, Duration::from_millis(1500)).await;
            let l = log.lock().unwrap();
            let conflicts: usize = l.finished.iter().map(|r| r.plan.conflicts.len()).sum();
            assert_eq!(conflicts, 0);
            tracing::info!("{edits} edits, {} runs", l.started.len());
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
    assert_eq!(s.local_tree(), s.remote_tree());
}

/// Run the runner until it returns by itself; `meanwhile` runs alongside.
/// Fails if that takes over 10 s.
async fn run_until_it_ends(s: &Site, meanwhile: impl Future<Output = ()>) -> RunEnd {
    let (tx, rx) = mpsc::unbounded_channel();
    let _watcher = LocalWatcher::start(&s.root, s.rules.clone(), tx).unwrap();
    let folder = Folder {
        root: s.root.clone(),
        journal: &s.journal,
        ignore: &s.rules,
    };
    let runner = FolderRunner::new(folder, &s.remote, s.opts.clone());
    let cancel = CancellationToken::new();
    let both = async { tokio::join!(runner.run(rx, None, &cancel), meanwhile).0 };
    tokio::time::timeout(Duration::from_secs(10), both)
        .await
        .expect("the runner kept going")
}

/// A password revoked while syncing, seen by a run: the runner ends with
/// NeedsLogin instead of retrying with it.
#[tokio::test]
async fn a_revoked_login_ends_the_runner_at_the_next_run() {
    let s = Site::new();
    s.write("a.txt", "a");
    let end = run_until_it_ends(&s, async {
        until("the first upload", || s.server_read("a.txt").is_some()).await;
        s.remote.fail_all(Some(401));
        s.write("b.txt", "b");
    })
    .await;
    assert!(matches!(end, RunEnd::NeedsLogin(_)), "{end:?}");
    assert_eq!(s.server_read("b.txt"), None);
}

/// The same, seen by the server poll while nothing changes locally.
#[tokio::test]
async fn a_revoked_login_ends_the_runner_at_the_next_poll() {
    let s = Site::new();
    s.write("a.txt", "a");
    let end = run_until_it_ends(&s, async {
        until("the first upload", || s.server_read("a.txt").is_some()).await;
        s.remote.fail_all(Some(401));
    })
    .await;
    assert!(matches!(end, RunEnd::NeedsLogin(_)), "{end:?}");
}

/// While the battery is low, runs wait and changes pile up; "sync now"
/// still runs, and everything syncs once power is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn low_power_holds_runs_back_until_it_is_over() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let low = Arc::new(AtomicBool::new(true));
    let mut site = Site::new();
    site.opts.system_every = Duration::from_millis(200);
    site.opts.power = {
        let low = low.clone();
        PowerCheck::new(move || {
            low.load(Ordering::SeqCst)
                .then(|| "the battery is low".to_owned())
        })
    };
    let s = &site;
    s.write("a.txt", "a");
    s.server_write("b.txt", "b");
    let low_in = low.clone();
    let log = s
        .with_runner(move |tx, log| async move {
            // Held from the start: not even the startup sync.
            tokio::time::sleep(Duration::from_millis(800)).await;
            assert!(log.lock().unwrap().started.is_empty());
            assert_eq!(s.server_read("a.txt"), None);
            s.write("c.txt", "c");
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(log.lock().unwrap().started.is_empty());

            // Asked for: runs anyway, and is held again after.
            tx.send(Trigger::Full).unwrap();
            until("the asked-for sync", || {
                s.server_read("c.txt").is_some() && s.read("b.txt").is_some()
            })
            .await;
            settled(&log, Duration::from_millis(400)).await;
            let runs = log.lock().unwrap().started.len();
            s.write("d.txt", "d");
            tokio::time::sleep(Duration::from_millis(800)).await;
            assert_eq!(log.lock().unwrap().started.len(), runs, "held again");

            low_in.store(false, Ordering::SeqCst);
            until("power back, d.txt synced", || {
                s.server_read("d.txt").is_some()
            })
            .await;
            settled(&log, Duration::from_millis(400)).await;
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
    let why = Some("the battery is low".to_owned());
    assert_eq!(log.held.first(), Some(&why));
    assert_eq!(log.held.last(), Some(&None), "resumed: {:?}", log.held);
    assert_eq!(s.local_tree(), s.remote_tree());
}

/// A server that doesn't answer the poll holds up nothing: local changes
/// still sync, and the runner stops when asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hanging_poll_holds_up_nothing() {
    let site = Site::new();
    let s = &site;
    let log = s
        .with_runner(move |_tx, log| async move {
            settled(&log, Duration::from_millis(300)).await;
            // From now on the server never answers a poll.
            s.remote.fail_named("stat", Some(Fault::Crash));
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(s.remote.log().contains(&"stat"), "a poll is waiting");
            s.write("a.txt", "a");
            until("the local change uploaded", || {
                s.server_read("a.txt").is_some()
            })
            .await;
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
}

/// Without a file system watcher, local changes are found by scanning the
/// whole folder now and then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_watcher_the_folder_is_scanned() {
    let mut site = Site::new();
    site.opts.scan_without_watcher = Some(Duration::from_millis(300));
    site.opts.poll_every = Duration::from_secs(3600);
    let s = &site;
    s.write("first.txt", "f");
    // No watcher: only the runner's own timers.
    let (_tx, rx) = mpsc::unbounded_channel();
    let folder = Folder {
        root: s.root.clone(),
        journal: &s.journal,
        ignore: &s.rules,
    };
    let runner = FolderRunner::new(folder, &s.remote, s.opts.clone());
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let end = tokio::join!(runner.run(rx, None, &cancel), async move {
        until("the startup sync", || s.server_read("first.txt").is_some()).await;
        s.write("later.txt", "l");
        until("the change found by a scan", || {
            s.server_read("later.txt").is_some()
        })
        .await;
        stop.cancel();
    })
    .0;
    assert_eq!(end, RunEnd::Cancelled);
}

/// A folder adopted by size and modification time stays so, across
/// restarts too (the journal's mark), until a run gets through the whole
/// folder; one stopped half-way doesn't count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_adoption_mark_stays_until_a_run_gets_through() {
    let mut site = Site::new();
    site.opts.sync.adopt = true;
    site.journal
        .write_blocking(vec![journal::Op::SetMeta {
            key: ADOPT_META.into(),
            value: Some("yes".into()),
        }])
        .unwrap();
    site.server_write("a.txt", "a");
    // A download stops the run (as an unusable answer from the server does).
    site.remote.fail_named("get", Some(Fault::Fail(501)));
    let s = &site;
    s.with_runner(move |_tx, log| async move {
        until("a run stopped", || {
            log.lock()
                .unwrap()
                .finished
                .iter()
                .any(|r| r.outcome.as_ref().is_some_and(|o| o.stopped.is_some()))
        })
        .await;
        assert!(
            s.journal.meta(ADOPT_META).unwrap().is_some(),
            "kept after a stopped run"
        );
        s.remote.fail_named("get", None);
        until("the file downloaded", || s.read("a.txt").is_some()).await;
        until("the mark cleared", || {
            s.journal.meta(ADOPT_META).unwrap().is_none()
        })
        .await;
    })
    .await;
}

/// A path whose error backoff is over, but whose file keeps changing (so
/// each run holds its upload back): runs don't follow each other at once
/// for it, and it's uploaded once it settles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_due_error_on_a_changing_file_does_not_run_back_to_back() {
    let mut site = Site::new();
    site.opts.retry = Duration::from_secs(1);
    let s = &site;
    let log = s
        .with_runner(move |_tx, log| async move {
            settled(&log, Duration::from_millis(400)).await;
            // An upload failed a while ago; its retry is due.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .cast_signed();
            s.journal
                .write_blocking(vec![journal::Op::PutError(journal::PathError {
                    path: p("growing.log"),
                    class: "transient".into(),
                    message: "the server is busy".into(),
                    attempts: 1,
                    last_at: now - 70,
                    retry_at: now - 60,
                })])
                .unwrap();
            let before = log.lock().unwrap().started.len();
            for i in 0..20 {
                s.write("growing.log", &"line\n".repeat(i + 1));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let runs = log.lock().unwrap().started.len() - before;
            // About one per settling check (min_age) and one per
            // max_delay of changes: some 6 in these 2 s. Back to back,
            // it's hundreds.
            assert!(runs <= 15, "{runs} runs in 2 s");
            until("the final version on the server", || {
                s.server_read("growing.log").as_deref() == Some("line\n".repeat(20).as_str())
            })
            .await;
            until("the error cleared", || {
                s.journal.errors().unwrap().is_empty()
            })
            .await;
        })
        .await;
    assert!(log.failed.is_empty(), "{:?}", log.failed);
}

/// Server files deleted for a folder the user keeps here: the safety guard
/// stops each run. Local changes meanwhile aren't forgotten: once the guard
/// goes away without a confirmation, a targeted run uploads them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_changes_stopped_by_a_guard_sync_once_it_goes() {
    let mut site = Site::new();
    site.opts.sync.confirmed = false;
    let s = &site;
    s.server_write("keep.txt", "k");
    for i in 0..12 {
        s.server_write(&format!("sub/gone/f{i}"), "x");
    }
    let log = s
        .with_runner(move |_tx, log| async move {
            until("the first sync", || s.read("sub/gone/f11").is_some()).await;
            settled(&log, Duration::from_millis(400)).await;
            s.remote.with(|srv| srv.remove(&p("sub/gone")).unwrap());
            until("the guard", || log.lock().unwrap().guards.len() == 1).await;

            // Stopped at the guard too: the server deletions still apply.
            s.write("mine/edit.txt", "edited");
            until("the guard again", || log.lock().unwrap().guards.len() == 2).await;
            assert_eq!(s.server_read("mine/edit.txt"), None);

            // The user deletes the folder here too: no more guard, and the
            // run for that also uploads the edit.
            std::fs::remove_dir_all(s.root.join("sub/gone")).unwrap();
            until("the edit uploaded", || {
                s.server_read("mine/edit.txt").as_deref() == Some("edited")
            })
            .await;
            settled(&log, Duration::from_millis(400)).await;
        })
        .await;
    assert_eq!(log.guards.len(), 2, "{:?}", log.guards);
    assert!(
        log.started.iter().skip(1).all(|full| !full),
        "a full run synced it, not the targeted one"
    );
    assert_eq!(s.local_tree(), s.remote_tree());
}

/// The user confirms past a safety guard, and that run fails as a whole
/// (the server is unreachable for a moment): its retry still has the
/// confirmation, instead of stopping at the guard again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmation_outlasts_a_failed_run() {
    let mut site = Site::new();
    site.opts.sync.confirmed = false;
    let s = &site;
    s.server_write("keep.txt", "k");
    for i in 0..12 {
        s.server_write(&format!("f{i}"), "x");
    }
    let log = s
        .with_runner(move |tx, log| async move {
            until("the first sync", || s.read("f11").is_some()).await;
            settled(&log, Duration::from_millis(400)).await;
            s.remote.with(|srv| {
                for i in 0..12 {
                    srv.remove(&p(&format!("f{i}"))).unwrap();
                }
            });
            until("the guard", || !log.lock().unwrap().guards.is_empty()).await;
            let guard = log.lock().unwrap().guards[0].clone();

            s.remote.fail_all(Some(503));
            tx.send(Trigger::Confirm(guard)).unwrap();
            until("the confirmed run failed", || {
                log.lock().unwrap().errors() > 0
            })
            .await;
            s.remote.fail_all(None);
            until("the deletions carried out", || s.read("f0").is_none()).await;
            settled(&log, Duration::from_millis(400)).await;
        })
        .await;
    assert_eq!(log.guards.len(), 1, "stopped at the guard again");
    assert_eq!(s.local_tree(), s.remote_tree());
}

/// "Sync now" while held for power, and that run fails as a whole: its
/// retry runs too, without waiting for power.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sync_asked_for_while_held_is_retried_while_held() {
    let mut site = Site::new();
    site.opts.power = PowerCheck::new(|| Some("the battery is low".to_owned()));
    let s = &site;
    s.server_write("a.txt", "a");
    s.remote.fail_all(Some(503));
    let log = s
        .with_runner(move |tx, log| async move {
            tx.send(Trigger::Full).unwrap();
            until("the asked-for run failed", || {
                log.lock().unwrap().errors() > 0
            })
            .await;
            s.remote.fail_all(None);
            until("the retry synced", || s.read("a.txt").is_some()).await;
        })
        .await;
    assert!(!log.held.is_empty());
}
