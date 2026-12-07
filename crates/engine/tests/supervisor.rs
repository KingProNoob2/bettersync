//! The supervisor behind `EngineHandle`: folders from the config, adding
//! and removing them, pausing, conflicts, logins and the safety guard,
//! against `testkit`'s in-memory server.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use engine::backend::{Backend, ConnectError, Connected};
use engine::conflicts::Resolution;
use engine::exec::{ExecOptions, Trash};
use engine::runner::RunnerOptions;
use engine::supervisor::{
    ActivityKind, EngineEvent, EngineHandle, EngineOptions, EngineStatus, NewFolder, Overall,
    SyncState,
};
use engine::sync::SyncOptions;
use engine::watch::Trigger;
use engine::{Account, Config, FolderConfig};
use nc_api::RetryPolicy;
use testkit::{Fault, Faulty, MemRemote, p};
use tokio::sync::mpsc::UnboundedSender;

/// What the test backend answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Up,
    Unreachable,
    NeedsLogin,
}

/// One in-memory server per account.
#[derive(Clone)]
struct TestBackend {
    servers: Arc<Mutex<HashMap<String, Faulty<MemRemote>>>>,
    mode: Arc<Mutex<Mode>>,
    passwords: Arc<Mutex<HashMap<String, String>>>,
}

impl Backend for TestBackend {
    type Remote = Faulty<MemRemote>;

    async fn connect(
        &self,
        account: &Account,
        _folder: &FolderConfig,
        _first_sync: bool,
        _triggers: UnboundedSender<Trigger>,
    ) -> Result<Connected<Faulty<MemRemote>>, ConnectError> {
        match *self.mode.lock().unwrap() {
            Mode::Up => {}
            Mode::Unreachable => return Err(ConnectError::Unreachable("no network".into())),
            Mode::NeedsLogin => return Err(ConnectError::NeedsLogin("log in again".into())),
        }
        let remote = self
            .servers
            .lock()
            .unwrap()
            .entry(account.id.clone())
            .or_insert_with(|| Faulty::new(MemRemote::default()))
            .clone();
        Ok(Connected {
            remote,
            watch: None,
        })
    }

    async fn store_password(&self, account: &str, password: String) -> Result<(), String> {
        self.passwords
            .lock()
            .unwrap()
            .insert(account.to_owned(), password);
        Ok(())
    }

    async fn forget_password(&self, account: &str) {
        self.passwords.lock().unwrap().remove(account);
    }
}

struct Env {
    tmp: tempfile::TempDir,
    backend: TestBackend,
    opts: EngineOptions,
}

const ACCOUNT: &str = "acct";

impl Env {
    /// A config with one account and these folders (`name` → local
    /// `<tmp>/name`), all on the account's one server.
    fn new(folders: &[&str]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let config_file = tmp.path().join("config.toml");
        let data = tmp.path().join("data");
        let account = Account {
            id: ACCOUNT.into(),
            server: "https://cloud.example/".into(),
            login_name: "alice".into(),
            user_id: "alice".into(),
            display_name: "Alice".into(),
            folders: folders
                .iter()
                .map(|name| FolderConfig {
                    id: (*name).to_owned(),
                    local_path: tmp.path().join(name),
                    remote_path: "/".into(),
                    paused: false,
                })
                .collect(),
        };
        Config {
            accounts: vec![account],
        }
        .save(&config_file)
        .unwrap();
        let mut opts = EngineOptions::new(config_file, data);
        opts.runner = RunnerOptions {
            sync: SyncOptions {
                exec: ExecOptions {
                    retry: RetryPolicy {
                        max_attempts: 2,
                        base_delay: Duration::from_millis(1),
                        max_delay: Duration::from_millis(2),
                    },
                    trash: Trash::Folder(tmp.path().join("trash")),
                    ..ExecOptions::default()
                },
                ..SyncOptions::default()
            },
            debounce: Duration::from_millis(50),
            max_delay: Duration::from_millis(200),
            min_age: Duration::ZERO,
            poll_every: Duration::from_millis(100),
            retry: Duration::from_millis(100),
            max_retry: Duration::from_millis(400),
            power: engine::runner::PowerCheck::never(),
            ..RunnerOptions::default()
        };
        let backend = TestBackend {
            servers: Arc::default(),
            mode: Arc::new(Mutex::new(Mode::Up)),
            passwords: Arc::default(),
        };
        Self { tmp, backend, opts }
    }

    fn server(&self) -> MemRemote {
        self.faulty().inner().clone()
    }

    /// The account's server, with faults.
    fn faulty(&self) -> Faulty<MemRemote> {
        self.backend
            .servers
            .lock()
            .unwrap()
            .entry(ACCOUNT.into())
            .or_insert_with(|| Faulty::new(MemRemote::default()))
            .clone()
    }

    fn start(&self) -> EngineHandle<TestBackend> {
        EngineHandle::start_on(
            tokio::runtime::Handle::current(),
            self.backend.clone(),
            self.opts.clone(),
        )
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    fn set_mode(&self, mode: Mode) {
        *self.backend.mode.lock().unwrap() = mode;
    }
}

fn server_write(server: &MemRemote, rel: &str, content: &str) {
    let path = p(rel);
    server.with(|s| {
        if let Some(parent) = path.parent().filter(|d| !d.is_root())
            && s.get(&parent).is_none()
        {
            s.mkdir(&parent).unwrap();
        }
        s.write(&path, content).unwrap();
    });
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Wait until the status satisfies `pred` (5 s at most).
async fn wait_for(
    engine: &EngineHandle<TestBackend>,
    what: &str,
    pred: impl Fn(&EngineStatus) -> bool,
) -> Arc<EngineStatus> {
    let mut rx = engine.status();
    let wait = async {
        loop {
            let now = rx.borrow_and_update().clone();
            if pred(&now) {
                return now;
            }
            rx.changed().await.unwrap();
        }
    };
    match tokio::time::timeout(Duration::from_secs(5), wait).await {
        Ok(s) => s,
        Err(_) => panic!("timed out waiting for {what}: {:#?}", engine.status_now()),
    }
}

fn idle(id: &str) -> impl Fn(&EngineStatus) -> bool + '_ {
    move |s| {
        s.folder(id)
            .is_some_and(|f| f.state == SyncState::Idle && f.last_synced.is_some())
    }
}

/// Wait until `path` holds `content` (or is gone, for `None`).
async fn wait_file(path: &Path, content: Option<&str>) {
    for _ in 0..100 {
        if read(path).as_deref() == content {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{} is {:?}, not {content:?}", path.display(), read(path));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_folders_start_and_sync() {
    let env = Env::new(&["one", "two"]);
    server_write(&env.server(), "hello.txt", "hi");
    let engine = env.start();
    let s = wait_for(&engine, "both folders synced", |s| {
        idle("one")(s) && idle("two")(s)
    })
    .await;
    assert_eq!(s.overall(), Overall::Synced);
    assert_eq!(read(&env.path("one/hello.txt")).as_deref(), Some("hi"));
    assert_eq!(read(&env.path("two/hello.txt")).as_deref(), Some("hi"));
    assert!(
        s.activity
            .iter()
            .any(|a| a.path == p("hello.txt") && a.what == ActivityKind::Downloaded)
    );
    assert_eq!(s.accounts.len(), 1);

    // A server change arrives through the poll; a local one through the
    // watcher (or sync_now).
    server_write(&env.server(), "later.txt", "new");
    wait_file(&env.path("one/later.txt"), Some("new")).await;
    std::fs::write(env.path("one/mine.txt"), "m").unwrap();
    engine.sync_now(Some("one"));
    for _ in 0..100 {
        if env.server().server().get(&p("mine.txt")).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(env.server().server().get(&p("mine.txt")).is_some());
    engine.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folders_are_added_and_removed() {
    let env = Env::new(&[]);
    server_write(&env.server(), "a.txt", "a");
    let engine = env.start();
    let s = wait_for(&engine, "the account", |s| s.accounts.len() == 1).await;
    assert_eq!(s.overall(), Overall::NoFolders);

    let id = engine
        .add_folder(NewFolder {
            account_id: ACCOUNT.into(),
            local_path: env.path("added"),
            remote_path: "/".into(),
            adopt: false,
            exclude: Vec::new(),
        })
        .await
        .unwrap();
    wait_for(&engine, "the new folder synced", idle(&id)).await;
    assert_eq!(read(&env.path("added/a.txt")).as_deref(), Some("a"));
    let cfg = Config::load(&env.opts.config_file).unwrap();
    assert_eq!(cfg.accounts[0].folders[0].local_path, env.path("added"));
    let journal = env.opts.data_dir.join("journals").join(format!("{id}.db"));
    assert!(journal.exists());

    // Inside or around a synced folder: refused.
    for path in [env.path("added/inner"), env.tmp.path().to_owned()] {
        let err = engine
            .add_folder(NewFolder {
                account_id: ACCOUNT.into(),
                local_path: path,
                remote_path: "/".into(),
                adopt: false,
                exclude: Vec::new(),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("synced already"), "{err}");
    }

    engine.remove_folder(id.clone()).await.unwrap();
    let s = engine.status_now();
    assert!(s.folders.is_empty());
    assert!(!journal.exists(), "the journal is deleted");
    assert_eq!(
        read(&env.path("added/a.txt")).as_deref(),
        Some("a"),
        "the files stay"
    );
    assert!(env.server().server().get(&p("a.txt")).is_some());
    assert!(
        Config::load(&env.opts.config_file).unwrap().accounts[0]
            .folders
            .is_empty()
    );
    engine.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_folders_can_leave_server_folders_out() {
    let env = Env::new(&[]);
    server_write(&env.server(), "keep/a.txt", "a");
    server_write(&env.server(), "skip/b.txt", "b");
    server_write(&env.server(), "skip/deep/c.txt", "c");
    let engine = env.start();
    wait_for(&engine, "the account", |s| s.accounts.len() == 1).await;

    // Browsing before the folder exists lists the server's folders.
    let top = engine
        .browse(ACCOUNT.into(), "/".into(), sync_path::SyncPath::root())
        .await
        .unwrap();
    let names: Vec<&str> = top.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["keep", "skip"]);

    let id = engine
        .add_folder(NewFolder {
            account_id: ACCOUNT.into(),
            local_path: env.path("new"),
            remote_path: "/".into(),
            adopt: false,
            // Nested choices collapse into their outer folder.
            exclude: vec![p("skip"), p("skip/deep")],
        })
        .await
        .unwrap();
    wait_for(&engine, "the new folder synced", idle(&id)).await;
    assert_eq!(read(&env.path("new/keep/a.txt")).as_deref(), Some("a"));
    assert!(!env.path("new/skip").exists(), "left out from the start");
    let states = engine
        .subfolders(id.clone(), sync_path::SyncPath::root())
        .await
        .unwrap();
    let skip = states.iter().find(|f| f.path == p("skip")).unwrap();
    assert_eq!(skip.state, engine::selective::FolderState::Excluded);
    engine.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_folders_wait() {
    let env = Env::new(&["f"]);
    let engine = env.start();
    wait_for(&engine, "synced", idle("f")).await;

    engine.set_paused(None, true).await.unwrap();
    let s = wait_for(&engine, "paused", |s| {
        s.folder("f").is_some_and(|f| f.state == SyncState::Paused)
    })
    .await;
    assert_eq!(s.overall(), Overall::Paused);
    assert!(Config::load(&env.opts.config_file).unwrap().accounts[0].folders[0].paused);
    server_write(&env.server(), "while-paused.txt", "x");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(read(&env.path("f/while-paused.txt")), None);

    // Paused across a restart, too.
    engine.shutdown();
    let engine = env.start();
    wait_for(&engine, "still paused", |s| {
        s.folder("f").is_some_and(|f| f.state == SyncState::Paused)
    })
    .await;

    engine.set_paused(Some("f".into()), false).await.unwrap();
    wait_file(&env.path("f/while-paused.txt"), Some("x")).await;
    assert!(!Config::load(&env.opts.config_file).unwrap().accounts[0].folders[0].paused);
    engine.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicts_are_announced_and_resolved() {
    let env = Env::new(&["f"]);
    server_write(&env.server(), "doc.txt", "base");
    let engine = env.start();
    wait_for(&engine, "synced", idle("f")).await;
    let mut events = engine.events();

    engine.set_paused(None, true).await.unwrap();
    std::fs::write(env.path("f/doc.txt"), "mine!").unwrap();
    server_write(&env.server(), "doc.txt", "theirs");
    engine.set_paused(None, false).await.unwrap();

    let s = wait_for(&engine, "the conflict", |s| {
        s.folder("f").is_some_and(|f| f.conflicts == 1)
    })
    .await;
    assert_eq!(s.overall(), Overall::Conflict);
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event,
        EngineEvent::NewConflicts {
            folder: "f".into(),
            paths: vec![p("doc.txt")]
        }
    );
    let list = engine.conflicts("f".into()).await.unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].staged.as_ref().is_some_and(|s| s.exists()));

    let done = engine
        .resolve("f".into(), p("doc.txt"), Resolution::KeepLocal)
        .await
        .unwrap();
    assert_eq!(done.path, p("doc.txt"));
    wait_for(&engine, "resolved", |s| {
        s.folder("f").is_some_and(|f| f.conflicts == 0)
    })
    .await;
    for _ in 0..100 {
        if env
            .server()
            .server()
            .get(&p("doc.txt"))
            .is_some_and(|n| n.content == "mine!")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        env.server().server().get(&p("doc.txt")).unwrap().content,
        "mine!"
    );
    engine.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logins_and_lost_connections() {
    let env = Env::new(&["f"]);
    env.set_mode(Mode::NeedsLogin);
    let engine = env.start();
    let mut events = engine.events();
    let s = wait_for(&engine, "needs login", |s| {
        s.folder("f")
            .is_some_and(|f| matches!(f.state, SyncState::NeedsLogin(_)))
    })
    .await;
    assert_eq!(s.overall(), Overall::Error);
    assert!(s.accounts[0].needs_login);
    assert_eq!(
        events.recv().await.unwrap(),
        EngineEvent::NeedsLogin {
            account: ACCOUNT.into()
        }
    );

    // Logging in again restarts the account's folders; meanwhile the
    // network is down, which is retried.
    env.set_mode(Mode::Unreachable);
    let mut account = engine.config().accounts[0].clone();
    account.folders.clear(); // the config's folders are kept
    engine
        .add_account(account, "new-password".into())
        .await
        .unwrap();
    assert_eq!(
        env.backend
            .passwords
            .lock()
            .unwrap()
            .get(ACCOUNT)
            .map(String::as_str),
        Some("new-password")
    );
    let s = wait_for(&engine, "retrying", |s| {
        s.folder("f")
            .is_some_and(|f| matches!(f.state, SyncState::Retrying(_)))
    })
    .await;
    assert!(!s.accounts[0].needs_login);
    assert_eq!(s.overall(), Overall::Offline);

    env.set_mode(Mode::Up);
    wait_for(&engine, "synced once the network is back", idle("f")).await;

    // The password is revoked while the folder runs: it asks for a login
    // again instead of retrying with it.
    env.faulty().fail_all(Some(401));
    std::fs::write(env.path("f/after-revoke.txt"), "x").unwrap();
    let s = wait_for(&engine, "needs login after a revoke", |s| {
        s.folder("f")
            .is_some_and(|f| matches!(f.state, SyncState::NeedsLogin(_)))
    })
    .await;
    assert!(s.accounts[0].needs_login);
    assert_eq!(
        events.recv().await.unwrap(),
        EngineEvent::NeedsLogin {
            account: ACCOUNT.into()
        }
    );
    let calls = env.faulty().calls();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(env.faulty().calls(), calls, "still calling the server");
    env.faulty().fail_all(None);
    let mut account = engine.config().accounts[0].clone();
    account.folders.clear();
    engine
        .add_account(account, "newer-password".into())
        .await
        .unwrap();
    wait_for(&engine, "synced after logging in again", idle("f")).await;
    assert!(env.server().server().get(&p("after-revoke.txt")).is_some());

    engine
        .remove_account(ACCOUNT.into(), async {})
        .await
        .unwrap();
    let s = engine.status_now();
    assert!(s.accounts.is_empty() && s.folders.is_empty());
    assert!(env.backend.passwords.lock().unwrap().is_empty());
    engine.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maintenance_mode_and_a_full_server_are_shown() {
    let env = Env::new(&["f"]);
    let engine = env.start();
    wait_for(&engine, "synced", idle("f")).await;

    // The server goes into maintenance mode: shown as such, and retried.
    env.faulty().fail_all_with(Some(Fault::Maintenance));
    std::fs::write(env.path("f/during.txt"), "x").unwrap();
    let s = wait_for(&engine, "retrying in maintenance mode", |s| {
        s.folder("f").is_some_and(
            |f| matches!(&f.state, SyncState::Retrying(m) if m.contains("maintenance mode")),
        )
    })
    .await;
    assert_eq!(s.overall(), Overall::Offline);
    env.faulty().fail_all_with(None);
    wait_for(&engine, "synced after maintenance", idle("f")).await;
    assert!(env.server().server().get(&p("during.txt")).is_some());

    // The server's storage is full: the folder says so.
    env.faulty().fail_named("put", Some(Fault::Fail(507)));
    env.faulty().fail_named("bulk", Some(Fault::Fail(507)));
    std::fs::write(env.path("f/too-much.txt"), "x").unwrap();
    let s = wait_for(&engine, "server full", |s| {
        s.folder("f").is_some_and(|f| f.server_full == 1)
    })
    .await;
    let f = s.folder("f").unwrap();
    assert_eq!((f.errors, f.disk_full), (1, 0));
    engine.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_safety_guard_waits_for_a_confirmation() {
    let env = Env::new(&["f"]);
    for i in 0..12 {
        server_write(&env.server(), &format!("file{i}"), "x");
    }
    let engine = env.start();
    wait_for(&engine, "synced", idle("f")).await;
    let mut events = engine.events();

    // Everything deleted on the server: the run stops before deleting here.
    env.server().with(|s| {
        for i in 0..12 {
            s.remove(&p(&format!("file{i}"))).unwrap();
        }
    });
    let s = wait_for(&engine, "the guard", |s| {
        s.folder("f").is_some_and(|f| f.guard.is_some())
    })
    .await;
    assert_eq!(s.overall(), Overall::Error);
    assert!(matches!(
        events.recv().await.unwrap(),
        EngineEvent::Guard { .. }
    ));
    assert!(read(&env.path("f/file0")).is_some(), "nothing deleted yet");

    engine.confirm("f");
    wait_file(&env.path("f/file0"), None).await;
    wait_for(&engine, "the guard cleared", |s| {
        s.folder("f").is_some_and(|f| f.guard.is_none())
    })
    .await;
    engine.shutdown();
}

/// What can't be synced shows in the folder's status, and goes once it's
/// fixed, also when only a targeted run sees the fix.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn items_that_cant_be_synced_are_listed() {
    let env = Env::new(&["f"]);
    std::fs::create_dir_all(env.path("f/sub")).unwrap();
    std::fs::write(env.path("f/sub/real.txt"), "x").unwrap();
    std::os::unix::fs::symlink("real.txt", env.path("f/sub/link")).unwrap();
    let engine = env.start();
    let s = wait_for(&engine, "the link listed", |s| {
        s.folder("f").is_some_and(|f| f.not_synced_total == 1)
    })
    .await;
    let f = s.folder("f").unwrap();
    assert_eq!(f.not_synced[0].path, "/sub/link");
    assert_eq!(
        f.not_synced[0].side,
        engine::supervisor::NotSyncedSide::Local
    );
    assert!(
        f.not_synced[0].why.contains("symbolic link"),
        "{}",
        f.not_synced[0].why
    );

    std::fs::remove_file(env.path("f/sub/link")).unwrap();
    wait_for(&engine, "the link no longer listed", |s| {
        s.folder("f")
            .is_some_and(|f| f.not_synced_total == 0 && f.not_synced.is_empty())
    })
    .await;
    engine.shutdown();
}

/// What the reconciler can't sync stays listed after a targeted run that
/// didn't look where it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn problems_stay_listed_after_runs_elsewhere() {
    let env = Env::new(&["f"]);
    let blocked = sync_path::ServerNames::new(&[], &[], &[], &[".blocked".to_owned()]);
    env.backend.servers.lock().unwrap().insert(
        ACCOUNT.into(),
        Faulty::new(MemRemote::default().with_name_rules(blocked)),
    );
    std::fs::create_dir_all(env.path("f/a")).unwrap();
    std::fs::create_dir_all(env.path("f/b")).unwrap();
    std::fs::write(env.path("f/a/notes.blocked"), "kept here").unwrap();
    std::fs::write(env.path("f/b/near.txt"), "near").unwrap();
    let engine = env.start();
    wait_for(&engine, "the blocked name listed", |s| {
        s.folder("f").is_some_and(|f| f.not_synced_total == 1)
    })
    .await;

    // A change in b/ only: the next run scans b/, not a/.
    std::fs::write(env.path("f/b/new.txt"), "new").unwrap();
    let server = env.server();
    for _ in 0..100 {
        if server.with(|s| s.get(&p("b/new.txt")).is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(server.with(|s| s.get(&p("b/new.txt")).is_some()));
    let s = wait_for(&engine, "idle after the upload", idle("f")).await;
    let f = s.folder("f").unwrap();
    assert_eq!(f.not_synced_total, 1, "{:?}", f.not_synced);
    assert_eq!(f.not_synced[0].path, "/a/notes.blocked");
    engine.shutdown();
}

/// A folder held back for power says why, and counts as paused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_held_for_power_says_why() {
    let mut env = Env::new(&["f"]);
    env.opts.runner.power =
        engine::runner::PowerCheck::new(|| Some("the battery is low".to_owned()));
    let engine = env.start();
    let s = wait_for(&engine, "the folder held", |s| {
        s.folder("f")
            .is_some_and(|f| f.state == SyncState::Held("the battery is low".into()))
    })
    .await;
    assert_eq!(s.overall(), Overall::Paused);
    engine.shutdown();
}
